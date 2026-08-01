#![windows_subsystem = "windows"]

use std::error::Error;
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, PAINTSTRUCT, ScreenToClient,
    SetTextColor, TextOutW, UpdateWindow,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::Ime::{
    GCS_RESULTSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY, VK_ADD, VK_BACK, VK_C, VK_CONTROL,
    VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F, VK_F1, VK_F12, VK_HOME,
    VK_INSERT, VK_LEFT, VK_MENU, VK_MULTIPLY, VK_NEXT, VK_NUMPAD0, VK_NUMPAD9, VK_OEM_MINUS,
    VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SUBTRACT, VK_TAB, VK_UP, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, HTCLIENT, IDC_ARROW, IDC_IBEAM, KillTimer,
    LoadCursorW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PostQuitMessage, RegisterClassExW,
    SW_SHOWDEFAULT, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_CAPTURECHANGED, WM_CHAR, WM_DESTROY, WM_ERASEBKGND, WM_IME_COMPOSITION,
    WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS,
    WM_SIZE, WM_SYSCHAR, WM_SYSKEYDOWN, WM_TIMER, WM_UNICHAR, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{Error as WindowsError, PCWSTR, w};
use winghost_config::Config;
use winghost_platform::{
    ConPtySession, PlatformError, SessionEvent, ShellCommand, enable_per_monitor_v2_dpi_awareness,
    request_window_material,
};
use winghost_renderer::{GpuTerminalRenderer, GridLayout, PhysicalSize, RenderOptions};
use winghost_terminal::{
    GridPoint, HostEvent, TerminalCore, TerminalKey, TerminalModifiers, TerminalMouseButton,
    TerminalMouseEvent, TerminalSelection, TerminalSize,
};
use winghost_ui::UiRoot;

const WINDOW_CLASS: PCWSTR = w!("WinGhostWindow");
const WINDOW_TITLE: PCWSTR = w!("WinGhost — Terminal");
const CATPPUCCIN_MOCHA_BASE: COLORREF = COLORREF(0x002E_1E1E);
const CATPPUCCIN_MOCHA_TEXT: COLORREF = COLORREF(0x00CD_D6F4);
const TERMINAL_POLL_TIMER: usize = 1;
const TERMINAL_POLL_INTERVAL_MS: u32 = 16;
const CURSOR_REDRAW_INTERVAL: Duration = Duration::from_millis(500);
const UNICODE_NOCHAR: usize = 0xffff;

struct WindowState {
    terminal: TerminalCore,
    session: Option<ConPtySession>,
    renderer: Option<GpuTerminalRenderer>,
    status: String,
    gpu_error: Option<String>,
    last_frame: Instant,
    selection: Option<TerminalSelection>,
    selecting: bool,
    reported_mouse_button: Option<TerminalMouseButton>,
    focused: bool,
    suppressed_chars: Vec<u16>,
    ime_result_units: Vec<u16>,
    pending_high_surrogate: Option<u16>,
    scale_percent: u16,
}

fn main() {
    if let Err(error) = run() {
        show_error(&error.to_string());
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    enable_per_monitor_v2_dpi_awareness()?;

    let config = Config::load()?;
    let _ui = UiRoot::from_config(&config);

    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    register_window_class(instance)?;
    let window = create_window(instance)?;
    request_window_material(window);
    initialize_terminal(window)?;

    unsafe {
        let _ = ShowWindow(window, SW_SHOWDEFAULT);
        UpdateWindow(window).ok()?;
    }

    Ok(run_message_loop()?)
}

fn register_window_class(instance: HINSTANCE) -> Result<(), WindowsError> {
    let window_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_procedure),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }?,
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };

    if unsafe { RegisterClassExW(&window_class) } == 0 {
        return Err(WindowsError::from_thread());
    }

    Ok(())
}

fn create_window(instance: HINSTANCE) -> Result<HWND, WindowsError> {
    unsafe {
        CreateWindowExW(
            Default::default(),
            WINDOW_CLASS,
            WINDOW_TITLE,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1120,
            720,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn initialize_terminal(window: HWND) -> Result<(), PlatformError> {
    let viewport = client_size_for_window(window);
    let size = terminal_size_for_viewport(viewport, 100);
    let terminal = TerminalCore::new(size).map_err(PlatformError::Terminal)?;
    let (renderer, gpu_error) = match GpuTerminalRenderer::new(window, viewport) {
        Ok(renderer) => (Some(renderer), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let (session, status) = match ConPtySession::spawn(ShellCommand::default(), size) {
        Ok(session) => {
            if unsafe {
                SetTimer(
                    Some(window),
                    TERMINAL_POLL_TIMER,
                    TERMINAL_POLL_INTERVAL_MS,
                    None,
                )
            } == 0
            {
                let mut session = session;
                let cleanup_error = session.shutdown().err();
                let timer_error = WindowsError::from_thread();
                let detail = cleanup_error
                    .map(|error| format!(" Cleanup also failed: {error}"))
                    .unwrap_or_default();
                (
                    None,
                    format!(
                        "Terminal could not start: unable to schedule UI polling: {timer_error}.{detail}"
                    ),
                )
            } else {
                (Some(session), "Terminal session is running.".to_owned())
            }
        }
        Err(error) => (
            None,
            format!(
                "Terminal could not start: {error}. The window remains available for diagnostics."
            ),
        ),
    };

    let state = Box::new(WindowState {
        terminal,
        session,
        renderer,
        status,
        gpu_error,
        last_frame: Instant::now(),
        selection: None,
        selecting: false,
        reported_mouse_button: None,
        focused: false,
        suppressed_chars: Vec::new(),
        ime_result_units: Vec::new(),
        pending_high_surrogate: None,
        scale_percent: 100,
    });
    unsafe {
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(state) as isize);
    }
    Ok(())
}

fn run_message_loop() -> Result<(), WindowsError> {
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 == -1 {
            return Err(WindowsError::from_thread());
        }
        if result.0 == 0 {
            return Ok(());
        }

        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            paint_window(window);
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(state) = unsafe { window_state(window) } {
                resize_window(window, state);
                request_redraw(window);
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            if let Some(state) = unsafe { window_state(window) } {
                state.focused = true;
                if let Some(bytes) = state.terminal.encode_focus(true) {
                    send_input(state, &bytes);
                }
                request_redraw(window);
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            if let Some(state) = unsafe { window_state(window) } {
                state.focused = false;
                state.selecting = false;
                if let Some(bytes) = state.terminal.encode_focus(false) {
                    send_input(state, &bytes);
                }
                let _ = unsafe { ReleaseCapture() };
                request_redraw(window);
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if let Some(state) = unsafe { window_state(window) }
                && handle_key_down(window, state, wparam.0 as u16)
            {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_CHAR | WM_SYSCHAR => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_utf16_input(
                    window,
                    state,
                    wparam.0 as u16,
                    TerminalModifiers {
                        alt: message == WM_SYSCHAR,
                        ..Default::default()
                    },
                );
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_UNICHAR => {
            if wparam.0 == UNICODE_NOCHAR {
                return LRESULT(1);
            }
            if let Some(state) = unsafe { window_state(window) } {
                if let Some(character) = char::from_u32(wparam.0 as u32) {
                    commit_text(
                        window,
                        state,
                        &character.to_string(),
                        TerminalModifiers::default(),
                    );
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_IME_COMPOSITION => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_ime_composition(window, state, lparam);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_mouse_button(
                    window,
                    state,
                    mouse_button_for_message(message),
                    true,
                    lparam,
                );
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_mouse_button(
                    window,
                    state,
                    mouse_button_for_message(message),
                    false,
                    lparam,
                );
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_mouse_move(window, state, lparam);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_MOUSEWHEEL => {
            if let Some(state) = unsafe { window_state(window) } {
                handle_mouse_wheel(window, state, wparam);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_CAPTURECHANGED => {
            if let Some(state) = unsafe { window_state(window) } {
                state.selecting = false;
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if lparam.0 as u32 & 0xffff == HTCLIENT
                && let Some(state) = unsafe { window_state(window) }
                && cursor_is_over_grid(window, state)
                && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_IBEAM) }
            {
                unsafe {
                    SetCursor(Some(cursor));
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_TIMER if wparam.0 == TERMINAL_POLL_TIMER => {
            if let Some(state) = unsafe { window_state(window) } {
                let model_changed = poll_terminal(window, state);
                let cursor_due = state.focused
                    && state.last_frame.elapsed() >= CURSOR_REDRAW_INTERVAL
                    && state.terminal.snapshot().cursor.blinking;
                if model_changed || cursor_due {
                    request_redraw(window);
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DESTROY => {
            destroy_window_state(window);
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

unsafe fn window_state(window: HWND) -> Option<&'static mut WindowState> {
    let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut WindowState;
    unsafe { pointer.as_mut() }
}

fn poll_terminal(window: HWND, state: &mut WindowState) -> bool {
    loop {
        let event = match state.session.as_ref() {
            Some(session) => session.poll_event(),
            None => return false,
        };

        match event {
            Ok(Some(SessionEvent::Output(bytes))) => state.terminal.feed(&bytes),
            Ok(Some(SessionEvent::ProcessExited { exit_code })) => {
                state.status = format!("Terminal process exited with code {exit_code}.");
            }
            Ok(Some(SessionEvent::WorkerFailed { worker, message })) => {
                state.status = format!("Terminal {worker} worker failed: {message}");
            }
            Ok(None) => break,
            Err(error) => {
                state.status = format!("Terminal event delivery failed: {error}");
                break;
            }
        }
    }

    while let Some(bytes) = state.terminal.poll_outbound() {
        send_input(state, &bytes);
    }

    while let Some(event) = state.terminal.poll_host_event() {
        match event {
            HostEvent::TitleChanged(Some(title)) => {
                set_terminal_title(window, &title);
                state.status = format!("Terminal title: {title}.");
            }
            HostEvent::TitleChanged(None) => {
                set_terminal_title(window, "WinGhost — Terminal");
            }
            HostEvent::ClipboardWriteRequest { .. } | HostEvent::ClipboardReadRequest { .. } => {
                set_status(
                    window,
                    state,
                    "Terminal clipboard request denied; only an explicit local copy or paste is allowed.",
                );
            }
            HostEvent::ColorRequest { .. } => {
                set_status(
                    window,
                    state,
                    "Terminal color query received and awaits an explicit host response.",
                );
            }
            HostEvent::HyperlinkOpenRequest { uri } => {
                set_status(
                    window,
                    state,
                    format!("Terminal hyperlink received but not opened: {uri}"),
                );
            }
            HostEvent::ProtocolError { operation } => {
                set_status(
                    window,
                    state,
                    format!("Terminal protocol handling failed while attempting to {operation}."),
                );
            }
            HostEvent::Bell
            | HostEvent::ExitRequested
            | HostEvent::CursorBlinkingChanged
            | HostEvent::MouseCursorDirty => {}
        }
    }

    state.terminal.take_dirty()
}

fn handle_key_down(window: HWND, state: &mut WindowState, virtual_key: u16) -> bool {
    // A subsequent physical key starts a new text transaction; it cannot be a delayed WM_CHAR
    // echo of the preceding IME result.
    state.ime_result_units.clear();
    let modifiers = keyboard_modifiers();
    if modifiers.control && modifiers.shift {
        match virtual_key {
            key if key == VK_C.0 => {
                if copy_selection(window, state) {
                    suppress_chars(state, &[0x03]);
                    return true;
                }
            }
            key if key == VK_V.0 => {
                paste_clipboard(window, state);
                suppress_chars(state, &[0x16]);
                return true;
            }
            key if key == VK_F.0 => {
                state.status = "Find is not implemented yet.".to_owned();
                suppress_chars(state, &[0x06]);
                return true;
            }
            _ => {}
        }
    }

    if modifiers.control {
        if is_plus_key(virtual_key) {
            set_scale(window, state, state.scale_percent.saturating_add(10));
            suppress_chars(state, &[u16::from(b'+'), u16::from(b'='), 0x1d]);
            return true;
        }
        if is_minus_key(virtual_key) {
            set_scale(window, state, state.scale_percent.saturating_sub(10));
            suppress_chars(state, &[u16::from(b'-'), 0x1f]);
            return true;
        }
        if virtual_key == u16::from(b'0') || virtual_key == VK_NUMPAD0.0 {
            set_scale(window, state, 100);
            suppress_chars(state, &[u16::from(b'0')]);
            return true;
        }
        if virtual_key == VK_C.0 {
            send_input(state, &[0x03]);
            clear_selection(state);
            suppress_chars(state, &[0x03]);
            return true;
        }
    }

    let Some(key) = terminal_key(virtual_key) else {
        return false;
    };
    if modifiers.shift
        && !modifiers.control
        && !modifiers.alt
        && extend_selection_with_arrow(state, key)
    {
        request_redraw(window);
        return true;
    }

    let Some(bytes) = state.terminal.encode_key(key, modifiers) else {
        return false;
    };
    send_input(state, &bytes);
    if let Some(unit) = expected_char_message(key) {
        suppress_chars(state, &[unit]);
    }
    clear_selection(state);
    true
}

fn handle_utf16_input(
    window: HWND,
    state: &mut WindowState,
    unit: u16,
    modifiers: TerminalModifiers,
) {
    if !state.suppressed_chars.is_empty() {
        let suppressed = state.suppressed_chars.contains(&unit);
        state.suppressed_chars.clear();
        if suppressed {
            return;
        }
    }
    if state.ime_result_units.first().copied() == Some(unit) {
        state.ime_result_units.remove(0);
        return;
    }
    state.ime_result_units.clear();

    if let Some(high) = state.pending_high_surrogate.take() {
        if (0xdc00..=0xdfff).contains(&unit) {
            let scalar = 0x1_0000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
            if let Some(character) = char::from_u32(scalar) {
                commit_text(window, state, &character.to_string(), modifiers);
            }
            return;
        }
        commit_text(window, state, "\u{fffd}", modifiers);
    }
    if (0xd800..=0xdbff).contains(&unit) {
        state.pending_high_surrogate = Some(unit);
    } else if (0xdc00..=0xdfff).contains(&unit) {
        commit_text(window, state, "\u{fffd}", modifiers);
    } else if let Some(character) = char::from_u32(u32::from(unit)) {
        commit_text(window, state, &character.to_string(), modifiers);
    }
}

fn handle_ime_composition(window: HWND, state: &mut WindowState, lparam: LPARAM) {
    if (lparam.0 as u32 & GCS_RESULTSTR.0) == 0 {
        return;
    }
    let context = unsafe { ImmGetContext(window) };
    if context.0.is_null() {
        state.status = "Unable to access the IME composition context.".to_owned();
        return;
    }
    let byte_count = unsafe { ImmGetCompositionStringW(context, GCS_RESULTSTR, None, 0) };
    if byte_count > 0 && byte_count % 2 == 0 {
        let mut units = vec![0_u16; byte_count as usize / 2];
        let written = unsafe {
            ImmGetCompositionStringW(
                context,
                GCS_RESULTSTR,
                Some(units.as_mut_ptr().cast()),
                byte_count as u32,
            )
        };
        if written >= 0 {
            let written = (written as usize / 2).min(units.len());
            units.truncate(written);
            let text = String::from_utf16_lossy(&units);
            if !text.is_empty() {
                state.ime_result_units = units;
                commit_text(window, state, &text, TerminalModifiers::default());
            }
        } else {
            state.status = "Unable to read committed IME text.".to_owned();
        }
    } else if byte_count < 0 {
        state.status = "Unable to read the IME composition result.".to_owned();
    }
    let _ = unsafe { ImmReleaseContext(window, context) };
}

fn handle_mouse_button(
    window: HWND,
    state: &mut WindowState,
    button: TerminalMouseButton,
    pressed: bool,
    lparam: LPARAM,
) {
    let Some(point) = grid_point_from_lparam(window, state, lparam, false) else {
        return;
    };
    if state.terminal.input_modes().mouse_reporting {
        let event = if pressed {
            TerminalMouseEvent::Press(button)
        } else {
            TerminalMouseEvent::Release(button)
        };
        if let Some(bytes) = state
            .terminal
            .encode_mouse(point, event, keyboard_modifiers())
        {
            send_input(state, &bytes);
        }
        state.reported_mouse_button = pressed.then_some(button);
        clear_selection(state);
        return;
    }

    if button == TerminalMouseButton::Left && pressed {
        state.selection = Some(TerminalSelection::new(point, point));
        state.selecting = true;
        unsafe {
            SetCapture(window);
        }
        request_redraw(window);
    } else if button == TerminalMouseButton::Left && !pressed {
        state.selecting = false;
        let _ = unsafe { ReleaseCapture() };
        request_redraw(window);
    }
}

fn handle_mouse_move(window: HWND, state: &mut WindowState, lparam: LPARAM) {
    let point = grid_point_from_lparam(window, state, lparam, state.selecting);
    if state.terminal.input_modes().mouse_reporting {
        if let Some(point) = point
            && let Some(bytes) = state.terminal.encode_mouse(
                point,
                TerminalMouseEvent::Move {
                    held: state.reported_mouse_button,
                },
                keyboard_modifiers(),
            )
        {
            send_input(state, &bytes);
        }
        return;
    }
    if state.selecting
        && let (Some(selection), Some(point)) = (state.selection.as_mut(), point)
    {
        selection.focus = point;
        request_redraw(window);
    }
}

fn handle_mouse_wheel(window: HWND, state: &mut WindowState, wparam: WPARAM) {
    let delta = ((wparam.0 >> 16) as u16 as i16) as i32;
    if delta == 0 {
        return;
    }
    let point = cursor_grid_point(window, state, false);
    if state.terminal.input_modes().mouse_reporting {
        if let Some(point) = point {
            let event = if delta > 0 {
                TerminalMouseEvent::WheelUp
            } else {
                TerminalMouseEvent::WheelDown
            };
            if let Some(bytes) = state
                .terminal
                .encode_mouse(point, event, keyboard_modifiers())
            {
                send_input(state, &bytes);
            }
        }
    } else {
        state.terminal.scroll_viewport(delta.signum() * 3);
        request_redraw(window);
    }
}

fn copy_selection(window: HWND, state: &mut WindowState) -> bool {
    let Some(selection) = state.selection.filter(|selection| !selection.is_empty()) else {
        return false;
    };
    let text = state.terminal.snapshot().selection_text(selection);
    if text.is_empty() {
        set_status(window, state, "Selection contains no copyable text.");
        return true;
    }
    match write_clipboard_text(window, &text) {
        Ok(()) => state.status = "Selection copied to the clipboard.".to_owned(),
        Err(error) => set_status(
            window,
            state,
            format!("Unable to copy terminal selection: {error}"),
        ),
    }
    true
}

fn paste_clipboard(window: HWND, state: &mut WindowState) {
    match read_clipboard_text(window) {
        Ok(text) => {
            let bytes = state.terminal.encode_paste(&text);
            send_input(state, &bytes);
            clear_selection(state);
        }
        Err(error) => set_status(
            window,
            state,
            format!("Unable to paste clipboard text: {error}"),
        ),
    }
}

fn send_input(state: &mut WindowState, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let result = state
        .session
        .as_ref()
        .ok_or(PlatformError::SessionClosed)
        .and_then(|session| session.write(bytes));
    if let Err(error) = result {
        state.status = format!("Unable to send terminal input to ConPTY: {error}");
    }
}

fn resize_window(window: HWND, state: &mut WindowState) {
    let viewport = client_size_for_window(window);
    if viewport.is_empty() {
        if let Some(renderer) = state.renderer.as_mut()
            && let Err(error) = renderer.resize(viewport)
        {
            state.gpu_error = Some(error.to_string());
            state.renderer = None;
        }
        return;
    }

    let layout = match state.renderer.as_mut() {
        Some(renderer) => match renderer.resize(viewport) {
            Ok(()) => renderer.grid_layout(),
            Err(error) => {
                state.gpu_error = Some(error.to_string());
                state.status = format!("GPU terminal renderer failed during resize: {error}");
                state.renderer = None;
                GridLayout::for_viewport(viewport, state.scale_percent)
            }
        },
        None => GridLayout::for_viewport(viewport, state.scale_percent),
    };
    let Some(layout) = layout else {
        return;
    };
    let size = TerminalSize {
        columns: layout.columns,
        rows: layout.rows,
    };
    let cell_width = u16::try_from(layout.cell_width).unwrap_or(u16::MAX);
    let cell_height = u16::try_from(layout.cell_height).unwrap_or(u16::MAX);
    if let Err(error) = state
        .terminal
        .resize_with_cell_size(size, cell_width, cell_height)
    {
        state.status = format!("Unable to resize terminal core: {error}");
        return;
    }
    if state
        .selection
        .is_some_and(|selection| selection.normalized(size).is_none())
    {
        state.selection = None;
    }
    if let Some(session) = state.session.as_ref()
        && let Err(error) = session.resize(size)
    {
        state.status = format!("Unable to resize ConPTY after resizing terminal core: {error}");
    }
}

fn set_scale(window: HWND, state: &mut WindowState, scale_percent: u16) {
    state.scale_percent = scale_percent.clamp(50, 200);
    if let Some(renderer) = state.renderer.as_mut() {
        renderer.set_scale_percent(state.scale_percent);
    }
    resize_window(window, state);
    state.status = format!("Terminal zoom: {}%.", state.scale_percent);
    request_redraw(window);
}

fn terminal_size_for_viewport(viewport: PhysicalSize, scale_percent: u16) -> TerminalSize {
    GridLayout::for_viewport(viewport, scale_percent)
        .map(|layout| TerminalSize {
            columns: layout.columns,
            rows: layout.rows,
        })
        .unwrap_or(TerminalSize {
            columns: 120,
            rows: 36,
        })
}

fn client_size_for_window(window: HWND) -> PhysicalSize {
    let mut rectangle = RECT::default();
    if unsafe { GetClientRect(window, &mut rectangle) }.is_err() {
        return PhysicalSize {
            width: 0,
            height: 0,
        };
    }

    PhysicalSize {
        width: u32::try_from((rectangle.right - rectangle.left).max(0)).unwrap_or(0),
        height: u32::try_from((rectangle.bottom - rectangle.top).max(0)).unwrap_or(0),
    }
}

fn grid_point_from_lparam(
    window: HWND,
    state: &WindowState,
    lparam: LPARAM,
    clamp: bool,
) -> Option<GridPoint> {
    let (x, y) = point_from_lparam(lparam);
    grid_point_for_client_point(window, state, x, y, clamp)
}

fn cursor_grid_point(window: HWND, state: &WindowState, clamp: bool) -> Option<GridPoint> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    if unsafe { ScreenToClient(window, &mut point) }.as_bool() {
        grid_point_for_client_point(window, state, point.x, point.y, clamp)
    } else {
        None
    }
}

fn grid_point_for_client_point(
    window: HWND,
    state: &WindowState,
    x: i32,
    y: i32,
    clamp: bool,
) -> Option<GridPoint> {
    let layout = state
        .renderer
        .as_ref()
        .and_then(GpuTerminalRenderer::grid_layout)
        .or_else(|| {
            GridLayout::for_viewport(client_size_for_window(window), state.scale_percent)
        })?;
    if clamp {
        Some(layout.clamped_cell_at_pixel(x, y))
    } else {
        layout.cell_at_pixel(x, y)
    }
}

fn cursor_is_over_grid(window: HWND, state: &WindowState) -> bool {
    cursor_grid_point(window, state, false).is_some()
}

fn point_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let value = lparam.0 as u32;
    (
        (value as u16 as i16).into(),
        ((value >> 16) as u16 as i16).into(),
    )
}

fn keyboard_modifiers() -> TerminalModifiers {
    TerminalModifiers {
        shift: key_down(VK_SHIFT),
        alt: key_down(VK_MENU),
        control: key_down(VK_CONTROL),
    }
}

fn key_down(key: VIRTUAL_KEY) -> bool {
    (unsafe { GetKeyState(i32::from(key.0)) }) < 0
}

fn terminal_key(virtual_key: u16) -> Option<TerminalKey> {
    let key = match virtual_key {
        key if key == VK_UP.0 => TerminalKey::ArrowUp,
        key if key == VK_DOWN.0 => TerminalKey::ArrowDown,
        key if key == VK_RIGHT.0 => TerminalKey::ArrowRight,
        key if key == VK_LEFT.0 => TerminalKey::ArrowLeft,
        key if key == VK_HOME.0 => TerminalKey::Home,
        key if key == VK_END.0 => TerminalKey::End,
        key if key == VK_INSERT.0 => TerminalKey::Insert,
        key if key == VK_DELETE.0 => TerminalKey::Delete,
        key if key == VK_PRIOR.0 => TerminalKey::PageUp,
        key if key == VK_NEXT.0 => TerminalKey::PageDown,
        key if key == VK_ESCAPE.0 => TerminalKey::Escape,
        key if key == VK_TAB.0 => TerminalKey::Tab,
        key if key == VK_RETURN.0 => TerminalKey::Enter,
        key if key == VK_BACK.0 => TerminalKey::Backspace,
        key if (VK_F1.0..=VK_F12.0).contains(&key) => {
            TerminalKey::Function((key - VK_F1.0 + 1) as u8)
        }
        key if (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&key) => {
            TerminalKey::KeypadDigit((key - VK_NUMPAD0.0) as u8)
        }
        key if key == VK_DECIMAL.0 => TerminalKey::KeypadDecimal,
        key if key == VK_ADD.0 => TerminalKey::KeypadAdd,
        key if key == VK_SUBTRACT.0 => TerminalKey::KeypadSubtract,
        key if key == VK_MULTIPLY.0 => TerminalKey::KeypadMultiply,
        key if key == VK_DIVIDE.0 => TerminalKey::KeypadDivide,
        _ => return None,
    };
    Some(key)
}

fn mouse_button_for_message(message: u32) -> TerminalMouseButton {
    match message {
        WM_MBUTTONDOWN | WM_MBUTTONUP => TerminalMouseButton::Middle,
        WM_RBUTTONDOWN | WM_RBUTTONUP => TerminalMouseButton::Right,
        _ => TerminalMouseButton::Left,
    }
}

fn extend_selection_with_arrow(state: &mut WindowState, key: TerminalKey) -> bool {
    let (row_delta, column_delta) = match key {
        TerminalKey::ArrowUp => (-1, 0),
        TerminalKey::ArrowDown => (1, 0),
        TerminalKey::ArrowLeft => (0, -1),
        TerminalKey::ArrowRight => (0, 1),
        _ => return false,
    };
    let snapshot = state.terminal.snapshot();
    let selection = state.selection.get_or_insert_with(|| {
        let point = GridPoint {
            row: snapshot
                .cursor
                .row
                .min(snapshot.size.rows.saturating_sub(1)),
            column: snapshot
                .cursor
                .column
                .min(snapshot.size.columns.saturating_sub(1)),
        };
        TerminalSelection::new(point, point)
    });
    selection.focus.row = (i32::from(selection.focus.row) + row_delta)
        .clamp(0, i32::from(snapshot.size.rows.saturating_sub(1))) as u16;
    selection.focus.column = (i32::from(selection.focus.column) + column_delta)
        .clamp(0, i32::from(snapshot.size.columns.saturating_sub(1)))
        as u16;
    true
}

fn clear_selection(state: &mut WindowState) {
    state.selection = None;
    state.selecting = false;
}

fn suppress_chars(state: &mut WindowState, characters: &[u16]) {
    state.suppressed_chars.clear();
    state.suppressed_chars.extend_from_slice(characters);
}

fn expected_char_message(key: TerminalKey) -> Option<u16> {
    match key {
        TerminalKey::Escape => Some(0x1b),
        TerminalKey::Tab => Some(u16::from(b'\t')),
        TerminalKey::Enter | TerminalKey::KeypadEnter => Some(u16::from(b'\r')),
        TerminalKey::Backspace => Some(0x08),
        TerminalKey::KeypadDigit(number) => Some(u16::from(b'0') + u16::from(number)),
        TerminalKey::KeypadDecimal => Some(u16::from(b'.')),
        TerminalKey::KeypadAdd => Some(u16::from(b'+')),
        TerminalKey::KeypadSubtract => Some(u16::from(b'-')),
        TerminalKey::KeypadMultiply => Some(u16::from(b'*')),
        TerminalKey::KeypadDivide => Some(u16::from(b'/')),
        _ => None,
    }
}

fn is_plus_key(virtual_key: u16) -> bool {
    virtual_key == VK_OEM_PLUS.0 || virtual_key == VK_ADD.0
}

fn is_minus_key(virtual_key: u16) -> bool {
    virtual_key == VK_OEM_MINUS.0 || virtual_key == VK_SUBTRACT.0
}

fn commit_text(window: HWND, state: &mut WindowState, text: &str, modifiers: TerminalModifiers) {
    let bytes = state.terminal.encode_text(text, modifiers);
    send_input(state, &bytes);
    clear_selection(state);
    request_redraw(window);
}

fn set_terminal_title(window: HWND, title: &str) {
    set_window_caption(window, title);
}

fn set_status(window: HWND, state: &mut WindowState, status: impl Into<String>) {
    state.status = status.into();
    set_window_caption(window, &format!("WinGhost — {}", state.status));
}

fn set_window_caption(window: HWND, title: &str) {
    let mut text: Vec<u16> = title
        .chars()
        .filter(|character| *character != '\0')
        .take(1024)
        .collect::<String>()
        .encode_utf16()
        .collect();
    text.push(0);
    let _ = unsafe { SetWindowTextW(window, PCWSTR(text.as_ptr())) };
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn read_clipboard_text(window: HWND) -> Result<String, WindowsError> {
    unsafe {
        OpenClipboard(Some(window))?;
    }
    let _clipboard = ClipboardGuard;
    unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0))? };
    let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0))? };
    let global = HGLOBAL(handle.0);
    let pointer = unsafe { GlobalLock(global) }.cast::<u16>();
    if pointer.is_null() {
        return Err(WindowsError::from_thread());
    }
    let max_units = unsafe { GlobalSize(global) } / size_of::<u16>();
    let units = unsafe { std::slice::from_raw_parts(pointer, max_units) };
    let length = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..length]);
    let _ = unsafe { GlobalUnlock(global) };
    Ok(text)
}

fn write_clipboard_text(window: HWND, text: &str) -> Result<(), WindowsError> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * size_of::<u16>();
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes)? };
    let pointer = unsafe { GlobalLock(memory) }.cast::<u16>();
    if pointer.is_null() {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(WindowsError::from_thread());
    }
    unsafe {
        ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
    }
    let _ = unsafe { GlobalUnlock(memory) };

    if let Err(error) = unsafe { OpenClipboard(Some(window)) } {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(error);
    }
    let _clipboard = ClipboardGuard;
    if let Err(error) = unsafe { EmptyClipboard() } {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(error);
    }
    match unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0))) } {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = unsafe { GlobalFree(Some(memory)) };
            Err(error)
        }
    }
}

fn destroy_window_state(window: HWND) {
    unsafe {
        let _ = KillTimer(Some(window), TERMINAL_POLL_TIMER);
        let pointer = SetWindowLongPtrW(window, GWLP_USERDATA, 0) as *mut WindowState;
        if !pointer.is_null() {
            let mut state = Box::from_raw(pointer);
            drop(state.renderer.take());
            if let Some(mut session) = state.session.take()
                && let Err(error) = session.shutdown()
            {
                eprintln!("terminal session shutdown failed: {error}");
            }
        }
    }
}

fn request_redraw(window: HWND) {
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(window), None, false);
    }
}

fn paint_window(window: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let device_context = unsafe { BeginPaint(window, &mut paint) };
    let error = match unsafe { window_state(window) } {
        Some(state) => match state.renderer.as_mut() {
            Some(renderer) => {
                let snapshot = state.terminal.snapshot();
                let options = RenderOptions {
                    selection: state.selection.filter(|selection| !selection.is_empty()),
                    focused: state.focused,
                };
                match renderer.render_with_options(&snapshot, options) {
                    Ok(_) => {
                        state.last_frame = Instant::now();
                        None
                    }
                    Err(error) => {
                        let error = error.to_string();
                        state.status = format!("GPU terminal renderer failed: {error}");
                        state.gpu_error = Some(error.clone());
                        state.renderer = None;
                        Some(error)
                    }
                }
            }
            None => Some(
                state
                    .gpu_error
                    .clone()
                    .unwrap_or_else(|| state.status.clone()),
            ),
        },
        None => Some("Preparing the terminal renderer…".to_owned()),
    };

    if let Some(error) = error {
        paint_gpu_error(device_context, &paint.rcPaint, &error);
    }

    unsafe {
        let _ = EndPaint(window, &paint);
    }
}

fn paint_gpu_error(
    device_context: windows::Win32::Graphics::Gdi::HDC,
    rectangle: &RECT,
    message: &str,
) {
    let brush = unsafe { CreateSolidBrush(CATPPUCCIN_MOCHA_BASE) };

    if !brush.0.is_null() {
        unsafe {
            FillRect(device_context, rectangle, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    let text: Vec<u16> = format!("GPU terminal renderer unavailable:\r\n{message}")
        .encode_utf16()
        .collect();
    unsafe {
        let _ = SetTextColor(device_context, CATPPUCCIN_MOCHA_TEXT);
        let _ = TextOutW(device_context, 24, 24, &text);
    }
}

fn show_error(message: &str) {
    let text: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("WinGhost startup error"),
            MB_OK | MB_ICONERROR,
        );
    }
}
