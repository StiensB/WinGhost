use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::{OsStr, OsString, c_void};
use std::fmt;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{ReadFile, SearchPathW, WriteFile};
use windows::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{Error as WindowsError, PCWSTR, PWSTR};
use winghost_terminal::{TerminalError, TerminalSize};

#[derive(Debug)]
pub enum PlatformError {
    Windows {
        operation: &'static str,
        source: WindowsError,
    },
    Io {
        operation: &'static str,
        source: std::io::Error,
    },
    InvalidCommand(&'static str),
    InvalidEnvironment(&'static str),
    Terminal(TerminalError),
    UnsupportedSize(TerminalSize),
    SessionClosed,
    EventChannelClosed,
    WorkerPanicked(&'static str),
}

impl PlatformError {
    fn windows(operation: &'static str, source: WindowsError) -> Self {
        Self::Windows { operation, source }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows { operation, source } => write!(formatter, "{operation}: {source}"),
            Self::Io { operation, source } => write!(formatter, "{operation}: {source}"),
            Self::InvalidCommand(message) => {
                write!(formatter, "invalid terminal command: {message}")
            }
            Self::InvalidEnvironment(message) => {
                write!(formatter, "invalid terminal environment: {message}")
            }
            Self::Terminal(source) => {
                write!(formatter, "unable to initialize terminal core: {source}")
            }
            Self::UnsupportedSize(size) => write!(
                formatter,
                "ConPTY supports at most {} columns and {} rows (got {} by {})",
                i16::MAX,
                i16::MAX,
                size.columns,
                size.rows
            ),
            Self::SessionClosed => write!(formatter, "terminal session has already shut down"),
            Self::EventChannelClosed => {
                write!(formatter, "terminal event channel closed unexpectedly")
            }
            Self::WorkerPanicked(worker) => write!(formatter, "terminal {worker} worker panicked"),
        }
    }
}

impl Error for PlatformError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Windows { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::Terminal(source) => Some(source),
            _ => None,
        }
    }
}

pub fn enable_per_monitor_v2_dpi_awareness() -> Result<(), PlatformError> {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.map_err(
        |source| PlatformError::windows("Unable to enable Per-Monitor-V2 DPI awareness", source),
    )
}

pub fn request_window_material(window: HWND) {
    let dark_mode = 1_i32;
    set_dwm_attribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark_mode);
    set_dwm_attribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND);
    set_dwm_attribute(window, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_MAINWINDOW);
}

fn set_dwm_attribute<T>(
    window: HWND,
    attribute: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE,
    value: &T,
) {
    unsafe {
        let _ = DwmSetWindowAttribute(
            window,
            attribute,
            value as *const T as *const c_void,
            size_of::<T>() as u32,
        );
    }
}

/// Explicit command policy for a ConPTY child.
///
/// The default resolves `pwsh.exe` through the Windows executable search path and falls back to
/// `powershell.exe`.  Custom commands are supplied directly; no settings UI is involved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellCommand {
    program: PathBuf,
    arguments: Vec<OsString>,
    working_directory: Option<PathBuf>,
    environment: Vec<(OsString, OsString)>,
    set_term_if_absent: bool,
}

impl ShellCommand {
    pub fn custom(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            arguments: Vec::new(),
            working_directory: None,
            environment: Vec::new(),
            set_term_if_absent: true,
        }
    }

    pub fn argument(mut self, argument: impl Into<OsString>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn arguments<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    pub fn working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    pub fn environment(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    /// Preserve the parent/custom `TERM` value, rather than adding `xterm-256color`.
    pub fn preserve_term(mut self) -> Self {
        self.set_term_if_absent = false;
        self
    }

    pub fn program(&self) -> &Path {
        &self.program
    }
}

impl Default for ShellCommand {
    fn default() -> Self {
        default_shell_command()
    }
}

pub fn default_shell_command() -> ShellCommand {
    select_default_shell(search_path)
}

fn select_default_shell<F>(mut resolve: F) -> ShellCommand
where
    F: FnMut(&OsStr) -> Option<PathBuf>,
{
    let pwsh = OsStr::new("pwsh.exe");
    let powershell = OsStr::new("powershell.exe");
    let program = resolve(pwsh)
        .or_else(|| resolve(powershell))
        .unwrap_or_else(|| PathBuf::from(powershell));
    ShellCommand::custom(program).argument("-NoLogo")
}

fn search_path(candidate: &OsStr) -> Option<PathBuf> {
    let candidate = wide_null(candidate).ok()?;
    let filename = PCWSTR(candidate.as_ptr());
    let required = unsafe { SearchPathW(PCWSTR::null(), filename, PCWSTR::null(), None, None) };
    if required == 0 {
        return None;
    }

    let mut path = vec![0_u16; required as usize + 1];
    let written = unsafe {
        SearchPathW(
            PCWSTR::null(),
            filename,
            PCWSTR::null(),
            Some(&mut path),
            None,
        )
    };
    if written == 0 || written as usize >= path.len() {
        return None;
    }

    path.truncate(written as usize);
    Some(PathBuf::from(OsString::from_wide(&path)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Output(Vec<u8>),
    ProcessExited {
        exit_code: u32,
    },
    WorkerFailed {
        worker: &'static str,
        message: String,
    },
}

enum WriterCommand {
    Bytes(Vec<u8>),
    Shutdown,
}

struct PseudoConsole(HPCON);

impl PseudoConsole {
    fn resize(&self, size: TerminalSize) -> Result<(), PlatformError> {
        let coordinate = conpty_coordinate(size)?;
        unsafe { ResizePseudoConsole(self.0, coordinate) }
            .map_err(|source| PlatformError::windows("Unable to resize ConPTY", source))
    }

    fn close(mut self) {
        if !self.0.is_invalid() {
            unsafe {
                ClosePseudoConsole(self.0);
            }
            self.0 = HPCON(0);
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                ClosePseudoConsole(self.0);
            }
        }
    }
}

struct AttributeList {
    _storage: Vec<usize>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    initialized: bool,
}

impl AttributeList {
    fn new() -> Result<Self, PlatformError> {
        let mut bytes = 0_usize;
        let initial = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut bytes) };
        if bytes == 0 {
            return match initial {
                Ok(()) => Err(PlatformError::InvalidCommand(
                    "Windows returned an empty process attribute list",
                )),
                Err(source) => Err(PlatformError::windows(
                    "Unable to determine process attribute list size",
                    source,
                )),
            };
        }

        let words = bytes.div_ceil(size_of::<usize>());
        let mut storage = vec![0_usize; words];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut bytes) }.map_err(
            |source| PlatformError::windows("Unable to initialize process attributes", source),
        )?;

        Ok(Self {
            _storage: storage,
            list,
            initialized: true,
        })
    }

    fn attach_pseudo_console(&mut self, console: &PseudoConsole) -> Result<(), PlatformError> {
        unsafe {
            UpdateProcThreadAttribute(
                self.list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(console.0.0 as *const c_void),
                size_of::<HPCON>(),
                None,
                None,
            )
        }
        .map_err(|source| {
            PlatformError::windows("Unable to attach ConPTY process attribute", source)
        })
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                DeleteProcThreadAttributeList(self.list);
            }
        }
    }
}

/// Direct Windows ConPTY session with independent blocking reader and writer workers.
pub struct ConPtySession {
    pseudo_console: Option<PseudoConsole>,
    process: Option<OwnedHandle>,
    writer_tx: Option<Sender<WriterCommand>>,
    events: Receiver<SessionEvent>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    exit_thread: Option<JoinHandle<()>>,
    shut_down: bool,
}

impl ConPtySession {
    pub fn spawn(command: ShellCommand, size: TerminalSize) -> Result<Self, PlatformError> {
        let coordinate = conpty_coordinate(size)?;
        let (pty_input, host_input) = create_pipe_pair("terminal input pipe")?;
        let (host_output, pty_output) = create_pipe_pair("terminal output pipe")?;

        clear_inherit_flag(raw_handle(&host_input), "terminal input host handle")?;
        clear_inherit_flag(raw_handle(&host_output), "terminal output host handle")?;

        let pseudo_console = unsafe {
            CreatePseudoConsole(
                coordinate,
                raw_handle(&pty_input),
                raw_handle(&pty_output),
                0,
            )
        }
        .map(PseudoConsole)
        .map_err(|source| PlatformError::windows("Unable to create ConPTY", source))?;

        let process = create_child_process(&command, &pseudo_console)?;
        // ConPTY has duplicated these ends. Closing the host copies after CreateProcess allows
        // the reader and writer workers to observe a broken channel during shutdown.
        drop(pty_input);
        drop(pty_output);
        let exit_process = duplicate_process_handle(&process)?;
        let (events_tx, events) = mpsc::channel();
        let (writer_tx, writer_rx) = mpsc::channel();

        let reader_thread = match spawn_reader(host_output, events_tx.clone()) {
            Ok(thread) => thread,
            Err(error) => {
                terminate_and_close(process, pseudo_console);
                return Err(error);
            }
        };

        let writer_thread = match spawn_writer(host_input, writer_rx, events_tx.clone()) {
            Ok(thread) => thread,
            Err(error) => {
                terminate_process(&process);
                pseudo_console.close();
                let _ = reader_thread.join();
                return Err(error);
            }
        };

        let exit_thread = match spawn_exit_watcher(exit_process, events_tx) {
            Ok(thread) => thread,
            Err(error) => {
                terminate_process(&process);
                pseudo_console.close();
                let _ = writer_thread.join();
                let _ = reader_thread.join();
                return Err(error);
            }
        };

        Ok(Self {
            pseudo_console: Some(pseudo_console),
            process: Some(process),
            writer_tx: Some(writer_tx),
            events,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            exit_thread: Some(exit_thread),
            shut_down: false,
        })
    }

    /// Queue bytes for the dedicated writer worker.  This never blocks the UI thread.
    pub fn write(&self, bytes: &[u8]) -> Result<(), PlatformError> {
        if bytes.is_empty() {
            return Ok(());
        }

        let sender = self
            .writer_tx
            .as_ref()
            .ok_or(PlatformError::SessionClosed)?;
        sender
            .send(WriterCommand::Bytes(bytes.to_vec()))
            .map_err(|_| PlatformError::SessionClosed)
    }

    /// Poll output/process events from worker threads without mutating application state.
    pub fn poll_event(&self) -> Result<Option<SessionEvent>, PlatformError> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(PlatformError::EventChannelClosed),
        }
    }

    /// The application must resize its terminal core first, then call this method.
    pub fn resize(&self, size: TerminalSize) -> Result<(), PlatformError> {
        if self.shut_down {
            return Err(PlatformError::SessionClosed);
        }

        self.pseudo_console
            .as_ref()
            .ok_or(PlatformError::SessionClosed)?
            .resize(size)
    }

    /// Stop the child and unblock all workers before closing ConPTY.
    pub fn shutdown(&mut self) -> Result<(), PlatformError> {
        if self.shut_down {
            return Ok(());
        }
        self.shut_down = true;

        let mut first_error = None;
        if let Some(writer_tx) = self.writer_tx.take()
            && writer_tx.send(WriterCommand::Shutdown).is_err()
        {
            first_error = Some(PlatformError::SessionClosed);
        }

        if let Some(process) = self.process.as_ref() {
            let wait = unsafe { WaitForSingleObject(raw_handle(process), 0) };
            if wait == WAIT_TIMEOUT {
                if let Err(error) = unsafe { TerminateProcess(raw_handle(process), 0) } {
                    first_error.get_or_insert_with(|| {
                        PlatformError::windows("Unable to terminate terminal process", error)
                    });
                }
            } else if wait != WAIT_OBJECT_0 {
                first_error.get_or_insert_with(|| {
                    PlatformError::windows(
                        "Unable to query terminal process state",
                        WindowsError::from_thread(),
                    )
                });
            }

            let completed = unsafe { WaitForSingleObject(raw_handle(process), INFINITE) };
            if completed != WAIT_OBJECT_0 {
                first_error.get_or_insert_with(|| {
                    PlatformError::windows(
                        "Unable to wait for terminal process shutdown",
                        WindowsError::from_thread(),
                    )
                });
            }
        }

        // Closing the writer first closes the host input pipe. The process has already exited, so
        // a blocked WriteFile is released before we ask ConPTY to close its output side.
        join_worker(&mut self.writer_thread, "writer", &mut first_error);

        // The reader remains active while ClosePseudoConsole drains its output pipe.
        if let Some(console) = self.pseudo_console.take() {
            console.close();
        }

        join_worker(&mut self.reader_thread, "reader", &mut first_error);
        join_worker(&mut self.exit_thread, "exit watcher", &mut first_error);
        self.process.take();

        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for ConPtySession {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("terminal session cleanup failed: {error}");
        }
    }
}

fn create_pipe_pair(operation: &'static str) -> Result<(OwnedHandle, OwnedHandle), PlatformError> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: true.into(),
        ..Default::default()
    };
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0) }
        .map_err(|source| PlatformError::windows(operation, source))?;

    let read = owned_handle(read, operation)?;
    let write = owned_handle(write, operation)?;
    Ok((read, write))
}

fn owned_handle(handle: HANDLE, operation: &'static str) -> Result<OwnedHandle, PlatformError> {
    if handle.is_invalid() {
        return Err(PlatformError::windows(
            operation,
            WindowsError::from_thread(),
        ));
    }

    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn raw_handle(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle().cast())
}

fn clear_inherit_flag(handle: HANDLE, operation: &'static str) -> Result<(), PlatformError> {
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, Default::default()) }
        .map_err(|source| PlatformError::windows(operation, source))
}

fn conpty_coordinate(size: TerminalSize) -> Result<COORD, PlatformError> {
    if size.columns > i16::MAX as u16 || size.rows > i16::MAX as u16 {
        return Err(PlatformError::UnsupportedSize(size));
    }

    Ok(COORD {
        X: size.columns as i16,
        Y: size.rows as i16,
    })
}

fn create_child_process(
    command: &ShellCommand,
    console: &PseudoConsole,
) -> Result<OwnedHandle, PlatformError> {
    if command.program.as_os_str().is_empty() {
        return Err(PlatformError::InvalidCommand("program cannot be empty"));
    }

    let program = resolve_command_program(&command.program);
    let application_name = wide_null(program.as_os_str())?;
    let mut command_line = command_line(&program, &command.arguments)?;
    let environment = child_environment(command)?;
    let current_directory = match command.working_directory.as_ref() {
        Some(path) => Some(wide_null(path.as_os_str())?),
        None => None,
    };
    let mut attributes = AttributeList::new()?;
    attributes.attach_pseudo_console(console)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Prevent inherited parent console handles from bypassing the attached pseudoconsole.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.lpAttributeList = attributes.list;

    let mut process_info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(application_name.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            Some(environment.as_ptr().cast()),
            current_directory
                .as_ref()
                .map_or(PCWSTR::null(), |directory| PCWSTR(directory.as_ptr())),
            &startup.StartupInfo,
            &mut process_info,
        )
    }
    .map_err(|source| PlatformError::windows("Unable to start terminal child process", source))?;
    let process = owned_handle(
        process_info.hProcess,
        "Unable to retain terminal process handle",
    )?;
    let thread = owned_handle(
        process_info.hThread,
        "Unable to close terminal thread handle",
    )?;
    drop(thread);
    Ok(process)
}

fn duplicate_process_handle(process: &OwnedHandle) -> Result<OwnedHandle, PlatformError> {
    let mut duplicate = HANDLE::default();
    let current = unsafe { GetCurrentProcess() };
    unsafe {
        DuplicateHandle(
            current,
            raw_handle(process),
            current,
            &mut duplicate,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(|source| {
        PlatformError::windows("Unable to duplicate terminal process handle", source)
    })?;
    owned_handle(
        duplicate,
        "Unable to retain terminal process watcher handle",
    )
}

fn spawn_reader(
    output: OwnedHandle,
    events: Sender<SessionEvent>,
) -> Result<JoinHandle<()>, PlatformError> {
    thread::Builder::new()
        .name("winghost-conpty-reader".to_owned())
        .spawn(move || reader_worker(output, events))
        .map_err(|source| PlatformError::Io {
            operation: "Unable to start terminal reader worker",
            source,
        })
}

fn spawn_writer(
    input: OwnedHandle,
    commands: Receiver<WriterCommand>,
    events: Sender<SessionEvent>,
) -> Result<JoinHandle<()>, PlatformError> {
    thread::Builder::new()
        .name("winghost-conpty-writer".to_owned())
        .spawn(move || writer_worker(input, commands, events))
        .map_err(|source| PlatformError::Io {
            operation: "Unable to start terminal writer worker",
            source,
        })
}

fn spawn_exit_watcher(
    process: OwnedHandle,
    events: Sender<SessionEvent>,
) -> Result<JoinHandle<()>, PlatformError> {
    thread::Builder::new()
        .name("winghost-conpty-exit".to_owned())
        .spawn(move || exit_worker(process, events))
        .map_err(|source| PlatformError::Io {
            operation: "Unable to start terminal exit worker",
            source,
        })
}

fn reader_worker(output: OwnedHandle, events: Sender<SessionEvent>) {
    let mut buffer = [0_u8; 4096];
    loop {
        let mut read = 0_u32;
        match unsafe {
            ReadFile(
                raw_handle(&output),
                Some(&mut buffer),
                Some(&mut read),
                None,
            )
        } {
            Ok(()) if read == 0 => return,
            Ok(()) => {
                let bytes = buffer[..read as usize].to_vec();
                if events.send(SessionEvent::Output(bytes)).is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = events.send(SessionEvent::WorkerFailed {
                    worker: "reader",
                    message: error.to_string(),
                });
                return;
            }
        }
    }
}

fn writer_worker(
    input: OwnedHandle,
    commands: Receiver<WriterCommand>,
    events: Sender<SessionEvent>,
) {
    while let Ok(command) = commands.recv() {
        match command {
            WriterCommand::Bytes(bytes) => {
                if let Err(error) = write_all(&input, &bytes) {
                    let _ = events.send(SessionEvent::WorkerFailed {
                        worker: "writer",
                        message: error.to_string(),
                    });
                    return;
                }
            }
            WriterCommand::Shutdown => return,
        }
    }
}

fn write_all(input: &OwnedHandle, mut bytes: &[u8]) -> Result<(), WindowsError> {
    while !bytes.is_empty() {
        let mut written = 0_u32;
        unsafe { WriteFile(raw_handle(input), Some(bytes), Some(&mut written), None) }?;
        if written == 0 {
            return Err(WindowsError::from_thread());
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

fn exit_worker(process: OwnedHandle, events: Sender<SessionEvent>) {
    let wait = unsafe { WaitForSingleObject(raw_handle(&process), INFINITE) };
    if wait != WAIT_OBJECT_0 {
        let _ = events.send(SessionEvent::WorkerFailed {
            worker: "exit watcher",
            message: WindowsError::from_thread().to_string(),
        });
        return;
    }

    let mut exit_code = 0_u32;
    match unsafe { GetExitCodeProcess(raw_handle(&process), &mut exit_code) } {
        Ok(()) => {
            let _ = events.send(SessionEvent::ProcessExited { exit_code });
        }
        Err(error) => {
            let _ = events.send(SessionEvent::WorkerFailed {
                worker: "exit watcher",
                message: error.to_string(),
            });
        }
    }
}

fn terminate_and_close(process: OwnedHandle, console: PseudoConsole) {
    terminate_process(&process);
    console.close();
}

fn terminate_process(process: &OwnedHandle) {
    let _ = unsafe { TerminateProcess(raw_handle(process), 0) };
    let _ = unsafe { WaitForSingleObject(raw_handle(process), INFINITE) };
}

fn join_worker(
    worker: &mut Option<JoinHandle<()>>,
    name: &'static str,
    first_error: &mut Option<PlatformError>,
) {
    if let Some(worker) = worker.take()
        && worker.join().is_err()
    {
        first_error.get_or_insert(PlatformError::WorkerPanicked(name));
    }
}

fn resolve_command_program(program: &Path) -> PathBuf {
    if program.components().count() == 1 {
        search_path(program.as_os_str()).unwrap_or_else(|| program.to_path_buf())
    } else {
        program.to_path_buf()
    }
}

fn command_line(program: &Path, command_arguments: &[OsString]) -> Result<Vec<u16>, PlatformError> {
    let mut arguments = Vec::with_capacity(command_arguments.len() + 1);
    arguments.push(program.as_os_str());
    arguments.extend(command_arguments.iter().map(OsString::as_os_str));

    let line = arguments
        .into_iter()
        .map(quote_windows_argument)
        .collect::<Result<Vec<_>, _>>()?
        .join(" ");
    wide_null(OsStr::new(&line))
}

fn quote_windows_argument(argument: &OsStr) -> Result<String, PlatformError> {
    let argument = argument.to_str().ok_or(PlatformError::InvalidCommand(
        "arguments must be valid Unicode on Windows",
    ))?;
    if argument.contains('\0') {
        return Err(PlatformError::InvalidCommand(
            "arguments cannot contain NUL",
        ));
    }
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return Ok(argument.to_owned());
    }

    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut slashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => slashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                quoted.push('"');
                slashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', slashes));
                quoted.push(character);
                slashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    Ok(quoted)
}

fn child_environment(command: &ShellCommand) -> Result<Vec<u16>, PlatformError> {
    let mut entries = BTreeMap::<String, (OsString, OsString)>::new();
    for (name, value) in std::env::vars_os() {
        // Rust exposes Windows' hidden drive-current-directory entries (which begin with `=`)
        // with an empty name. They cannot be faithfully reconstructed from `vars_os`; omitting
        // them is safer than emitting an invalid environment block.
        if name.is_empty() {
            continue;
        }
        entries.insert(environment_key(&name)?, (name, value));
    }
    for (name, value) in &command.environment {
        entries.insert(environment_key(name)?, (name.clone(), value.clone()));
    }
    if command.set_term_if_absent && !entries.contains_key("TERM") {
        entries.insert(
            "TERM".to_owned(),
            (OsString::from("TERM"), OsString::from("xterm-256color")),
        );
    }

    let mut block = Vec::new();
    for (_, (name, value)) in entries {
        append_wide_without_nul(&mut block, &name)?;
        block.push(b'=' as u16);
        append_wide_without_nul(&mut block, &value)?;
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn environment_key(name: &OsStr) -> Result<String, PlatformError> {
    let name = name.to_str().ok_or(PlatformError::InvalidEnvironment(
        "variable names must be valid Unicode on Windows",
    ))?;
    let is_windows_drive_entry =
        name.starts_with('=') && name.len() > 1 && !name[1..].contains('=');
    if name.is_empty() || (!is_windows_drive_entry && name.contains('=')) || name.contains('\0') {
        return Err(PlatformError::InvalidEnvironment(
            "variable names must be non-empty and cannot contain '=' or NUL (except Windows drive entries)",
        ));
    }
    Ok(name.to_uppercase())
}

fn append_wide_without_nul(block: &mut Vec<u16>, value: &OsStr) -> Result<(), PlatformError> {
    let encoded: Vec<u16> = value.encode_wide().collect();
    if encoded.contains(&0) {
        return Err(PlatformError::InvalidEnvironment(
            "values and paths cannot contain NUL",
        ));
    }
    block.extend(encoded);
    Ok(())
}

fn wide_null(value: &OsStr) -> Result<Vec<u16>, PlatformError> {
    let mut wide = Vec::new();
    append_wide_without_nul(&mut wide, value)?;
    wide.push(0);
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shell_prefers_resolved_pwsh() {
        let command = select_default_shell(|candidate| {
            (candidate == OsStr::new("pwsh.exe")).then(|| PathBuf::from(r"C:\Tools\pwsh.exe"))
        });

        assert_eq!(command.program(), Path::new(r"C:\Tools\pwsh.exe"));
    }

    #[test]
    fn default_shell_falls_back_to_windows_powershell() {
        let command = select_default_shell(|_| None);

        assert_eq!(command.program(), Path::new("powershell.exe"));
    }

    #[test]
    fn command_and_environment_are_built_without_starting_a_child() {
        let command = ShellCommand::custom(r"C:\Program Files\shell.exe")
            .argument("quoted value")
            .argument(r#"trailing\"#)
            .environment("TERM", "custom-term");

        let line = command_line(command.program(), &command.arguments)
            .unwrap_or_else(|error| panic!("{error}"));
        let line = String::from_utf16_lossy(&line[..line.len() - 1]);
        assert_eq!(
            line,
            r#""C:\Program Files\shell.exe" "quoted value" trailing\"#
        );

        let environment = child_environment(&command).unwrap_or_else(|error| panic!("{error}"));
        let environment = String::from_utf16_lossy(&environment);
        assert!(environment.contains("TERM=custom-term\0"));
        assert!(!environment.contains("TERM=xterm-256color\0"));
    }
}
