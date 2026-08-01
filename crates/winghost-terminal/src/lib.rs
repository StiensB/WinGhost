//! Application-owned terminal state built on the pinned Alacritty terminal engine.
//!
//! `TerminalCore` is deliberately driven by its owner (currently the UI thread).  PTY reader
//! threads send bytes to the owner; they never mutate this model.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{ClipboardType, Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape as AlacrittyCursorShape, NamedColor, Processor, Rgb,
};

/// A terminal grid size in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
}

impl TerminalSize {
    pub const MIN_COLUMNS: u16 = 2;
    pub const MIN_ROWS: u16 = 1;

    pub fn new(columns: u16, rows: u16) -> Result<Self, TerminalError> {
        let size = Self { columns, rows };
        size.validate()?;
        Ok(size)
    }

    fn validate(self) -> Result<(), TerminalError> {
        if self.columns < Self::MIN_COLUMNS || self.rows < Self::MIN_ROWS {
            return Err(TerminalError::InvalidSize(self));
        }

        Ok(())
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.columns)
    }
}

/// An owned, renderer-neutral copy of the visible terminal state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub size: TerminalSize,
    /// Cells are row-major and always contain `size.rows * size.columns` elements.
    pub cells: Vec<SnapshotCell>,
    pub cursor: CursorState,
    pub title: Option<String>,
    pub alternate_screen: bool,
}

impl TerminalSnapshot {
    pub fn cell(&self, row: u16, column: u16) -> Option<&SnapshotCell> {
        if row >= self.size.rows || column >= self.size.columns {
            return None;
        }

        let index = usize::from(row) * usize::from(self.size.columns) + usize::from(column);
        self.cells.get(index)
    }

    /// Copy a rectangular, inclusive selection without changing terminal content.
    ///
    /// Each selected screen row becomes one line. Continuation cells are deliberately skipped,
    /// since their leading wide cell already owns the glyph and combining characters.
    pub fn selection_text(&self, selection: TerminalSelection) -> String {
        let Some((start, end)) = selection.normalized(self.size) else {
            return String::new();
        };

        let mut text = String::new();
        for row in start.row..=end.row {
            let mut first_column = if row == start.row { start.column } else { 0 };
            let last_column = if row == end.row {
                end.column
            } else {
                self.size.columns.saturating_sub(1)
            };
            if self
                .cell(row, first_column)
                .is_some_and(|cell| cell.width == CellWidth::Continuation)
            {
                first_column = first_column.saturating_sub(1);
            }
            let mut row_text = String::new();
            for column in first_column..=last_column {
                let Some(cell) = self.cell(row, column) else {
                    continue;
                };
                if cell.width == CellWidth::Continuation {
                    continue;
                }
                row_text.push(cell.character);
                row_text.extend(cell.combining.iter().copied());
            }
            text.push_str(row_text.trim_end_matches(' '));
            if row != end.row {
                text.push('\n');
            }
        }
        text
    }
}

/// A visible cell coordinate, zero-indexed from the terminal viewport's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridPoint {
    pub row: u16,
    pub column: u16,
}

/// An application-owned inclusive selection. Terminal content is never mutated for selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSelection {
    pub anchor: GridPoint,
    pub focus: GridPoint,
}

impl TerminalSelection {
    pub const fn new(anchor: GridPoint, focus: GridPoint) -> Self {
        Self { anchor, focus }
    }

    pub const fn is_empty(self) -> bool {
        self.anchor.row == self.focus.row && self.anchor.column == self.focus.column
    }

    pub fn normalized(self, size: TerminalSize) -> Option<(GridPoint, GridPoint)> {
        if self.anchor.row >= size.rows
            || self.focus.row >= size.rows
            || self.anchor.column >= size.columns
            || self.focus.column >= size.columns
        {
            return None;
        }
        if self.anchor <= self.focus {
            Some((self.anchor, self.focus))
        } else {
            Some((self.focus, self.anchor))
        }
    }
}

/// A visible character cell.  A continuation cell has no independently renderable glyph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotCell {
    pub character: char,
    pub width: CellWidth,
    pub foreground: TerminalColor,
    pub background: TerminalColor,
    pub attributes: CellAttributes,
    pub hyperlink: Option<String>,
    pub combining: Vec<char>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellWidth {
    Single,
    Wide,
    Continuation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalColor {
    Named(NamedTerminalColor),
    Indexed(u8),
    Rgb(RgbColor),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedTerminalColor {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
    Foreground,
    Background,
    Cursor,
    DimBlack,
    DimRed,
    DimGreen,
    DimYellow,
    DimBlue,
    DimMagenta,
    DimCyan,
    DimWhite,
    BrightForeground,
    DimForeground,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgbColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellAttributes {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub inverse: bool,
    pub hidden: bool,
    pub strikeout: bool,
    pub underline: UnderlineStyle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorState {
    pub row: u16,
    pub column: u16,
    pub shape: CursorShape,
    pub blinking: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardSelection {
    Clipboard,
    PrimarySelection,
}

/// Events which need an explicit decision by the application host.
///
/// In particular, clipboard writes and hyperlink opens are never performed by `TerminalCore`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvent {
    TitleChanged(Option<String>),
    ClipboardWriteRequest {
        selection: ClipboardSelection,
        text: String,
    },
    ClipboardReadRequest {
        request_id: u64,
        selection: ClipboardSelection,
    },
    ColorRequest {
        request_id: u64,
        index: usize,
    },
    Bell,
    ExitRequested,
    CursorBlinkingChanged,
    MouseCursorDirty,
    HyperlinkOpenRequest {
        uri: String,
    },
    ProtocolError {
        operation: &'static str,
    },
}

/// Keyboard modifier state relevant to terminal protocol encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalModifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}

impl TerminalModifiers {
    fn xterm_parameter(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.control)
    }
}

/// Virtual keys whose terminal encoding cannot be obtained from WM_CHAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalKey {
    ArrowUp,
    ArrowDown,
    ArrowRight,
    ArrowLeft,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    Function(u8),
    Escape,
    Tab,
    Enter,
    Backspace,
    KeypadDigit(u8),
    KeypadDecimal,
    KeypadEnter,
    KeypadAdd,
    KeypadSubtract,
    KeypadMultiply,
    KeypadDivide,
}

/// Mouse buttons reported by xterm's SGR mouse protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMouseButton {
    Left,
    Middle,
    Right,
}

/// A terminal mouse event, expressed in viewport cell coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMouseEvent {
    Press(TerminalMouseButton),
    Release(TerminalMouseButton),
    Move { held: Option<TerminalMouseButton> },
    WheelUp,
    WheelDown,
}

/// Modes that affect host input encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalInputModes {
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub mouse_reporting: bool,
    pub mouse_motion: bool,
    pub mouse_drag: bool,
    pub sgr_mouse: bool,
}

#[derive(Debug)]
pub enum TerminalError {
    InvalidSize(TerminalSize),
    ResponseNotFound(u64),
    ResponseStateUnavailable,
    OutboundChannelDisconnected,
}

impl fmt::Display for TerminalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize(size) => write!(
                formatter,
                "terminal size must be at least {} columns by {} row (got {} by {})",
                TerminalSize::MIN_COLUMNS,
                TerminalSize::MIN_ROWS,
                size.columns,
                size.rows
            ),
            Self::ResponseNotFound(request_id) => {
                write!(
                    formatter,
                    "terminal host response request {request_id} is no longer pending"
                )
            }
            Self::ResponseStateUnavailable => {
                write!(formatter, "terminal host response state is unavailable")
            }
            Self::OutboundChannelDisconnected => {
                write!(formatter, "terminal PTY response channel is disconnected")
            }
        }
    }
}

impl std::error::Error for TerminalError {}

type StringFormatter = Arc<dyn Fn(&str) -> String + Send + Sync + 'static>;
type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Send + Sync + 'static>;

#[derive(Default)]
struct PendingResponses {
    next_id: u64,
    clipboard: HashMap<u64, StringFormatter>,
    color: HashMap<u64, ColorFormatter>,
}

impl PendingResponses {
    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }
}

enum CoreEvent {
    Host(HostEvent),
    Title(Option<String>),
}

#[derive(Clone)]
struct CoreListener {
    events: Sender<CoreEvent>,
    outbound: Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingResponses>>,
    dirty: Arc<AtomicBool>,
    window_size: Arc<Mutex<WindowSize>>,
}

impl CoreListener {
    fn emit(&self, event: CoreEvent) {
        let _ = self.events.send(event);
    }

    fn write_pty(&self, text: String) {
        let _ = self.outbound.send(text.into_bytes());
    }

    fn allocate_clipboard_request(
        &self,
        formatter: StringFormatter,
        selection: ClipboardSelection,
    ) {
        let request_id = match self.pending.lock() {
            Ok(mut pending) => {
                let id = pending.next_id();
                pending.clipboard.insert(id, formatter);
                id
            }
            Err(_) => {
                self.emit(CoreEvent::Host(HostEvent::ProtocolError {
                    operation: "record clipboard read request",
                }));
                return;
            }
        };

        self.emit(CoreEvent::Host(HostEvent::ClipboardReadRequest {
            request_id,
            selection,
        }));
    }

    fn allocate_color_request(&self, index: usize, formatter: ColorFormatter) {
        let request_id = match self.pending.lock() {
            Ok(mut pending) => {
                let id = pending.next_id();
                pending.color.insert(id, formatter);
                id
            }
            Err(_) => {
                self.emit(CoreEvent::Host(HostEvent::ProtocolError {
                    operation: "record color request",
                }));
                return;
            }
        };

        self.emit(CoreEvent::Host(HostEvent::ColorRequest {
            request_id,
            index,
        }));
    }
}

impl EventListener for CoreListener {
    fn send_event(&self, event: Event) {
        self.dirty.store(true, Ordering::Release);

        match event {
            Event::MouseCursorDirty => self.emit(CoreEvent::Host(HostEvent::MouseCursorDirty)),
            Event::Title(title) => self.emit(CoreEvent::Title(Some(title))),
            Event::ResetTitle => self.emit(CoreEvent::Title(None)),
            Event::ClipboardStore(selection, text) => {
                self.emit(CoreEvent::Host(HostEvent::ClipboardWriteRequest {
                    selection: clipboard_selection(selection),
                    text,
                }));
            }
            Event::ClipboardLoad(selection, formatter) => {
                self.allocate_clipboard_request(formatter, clipboard_selection(selection));
            }
            Event::ColorRequest(index, formatter) => self.allocate_color_request(index, formatter),
            Event::PtyWrite(text) => self.write_pty(text),
            Event::TextAreaSizeRequest(formatter) => match self.window_size.lock() {
                Ok(size) => self.write_pty(formatter(*size)),
                Err(_) => self.emit(CoreEvent::Host(HostEvent::ProtocolError {
                    operation: "read terminal text area size",
                })),
            },
            Event::CursorBlinkingChange => {
                self.emit(CoreEvent::Host(HostEvent::CursorBlinkingChanged));
            }
            Event::Wakeup => {}
            Event::Bell => self.emit(CoreEvent::Host(HostEvent::Bell)),
            Event::Exit => self.emit(CoreEvent::Host(HostEvent::ExitRequested)),
            Event::ChildExit(_) => self.emit(CoreEvent::Host(HostEvent::ProtocolError {
                operation: "unexpected child exit event",
            })),
        }
    }
}

/// The terminal parser and grid model.  This type is owned and driven by the application thread.
pub struct TerminalCore {
    size: TerminalSize,
    parser: Processor,
    term: Term<CoreListener>,
    dirty: Arc<AtomicBool>,
    core_events: Receiver<CoreEvent>,
    host_events: Receiver<HostEvent>,
    host_events_tx: Sender<HostEvent>,
    outbound_rx: Receiver<Vec<u8>>,
    outbound_tx: Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingResponses>>,
    window_size: Arc<Mutex<WindowSize>>,
    title: Option<String>,
}

impl TerminalCore {
    pub fn new(size: TerminalSize) -> Result<Self, TerminalError> {
        size.validate()?;

        let (core_events_tx, core_events) = mpsc::channel();
        let (host_events_tx, host_events) = mpsc::channel();
        let (outbound_tx, outbound_rx) = mpsc::channel();
        let dirty = Arc::new(AtomicBool::new(true));
        let pending = Arc::new(Mutex::new(PendingResponses::default()));
        let window_size = Arc::new(Mutex::new(WindowSize {
            num_lines: size.rows,
            num_cols: size.columns,
            cell_width: 0,
            cell_height: 0,
        }));
        let listener = CoreListener {
            events: core_events_tx,
            outbound: outbound_tx.clone(),
            pending: pending.clone(),
            dirty: dirty.clone(),
            window_size: window_size.clone(),
        };

        let config = Config {
            // Clipboard operations are not performed by the core; both directions are surfaced as
            // host events so the application can apply its security policy.
            osc52: Osc52::CopyPaste,
            ..Config::default()
        };

        Ok(Self {
            size,
            parser: Processor::new(),
            term: Term::new(config, &size, listener),
            dirty,
            core_events,
            host_events,
            host_events_tx,
            outbound_rx,
            outbound_tx,
            pending,
            window_size,
            title: None,
        })
    }

    /// Feed bytes exactly as they arrive from a PTY.  VT and UTF-8 sequences may be fragmented.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        self.parser.advance(&mut self.term, bytes);
        self.dirty.store(true, Ordering::Release);
        self.dispatch_core_events();
    }

    /// Update the emulated grid before the matching ConPTY resize is requested.
    pub fn resize(&mut self, size: TerminalSize) -> Result<(), TerminalError> {
        self.resize_with_cell_size(size, 0, 0)
    }

    /// Update the grid and the physical cell metrics advertised to the terminal.
    pub fn resize_with_cell_size(
        &mut self,
        size: TerminalSize,
        cell_width: u16,
        cell_height: u16,
    ) -> Result<(), TerminalError> {
        size.validate()?;
        {
            let mut window_size = self
                .window_size
                .lock()
                .map_err(|_| TerminalError::ResponseStateUnavailable)?;
            window_size.num_lines = size.rows;
            window_size.num_cols = size.columns;
            window_size.cell_width = cell_width;
            window_size.cell_height = cell_height;
        }
        self.size = size;
        self.term.resize(size);
        self.dirty.store(true, Ordering::Release);
        self.dispatch_core_events();
        Ok(())
    }

    /// Return the active protocol modes used to encode local input.
    pub fn input_modes(&self) -> TerminalInputModes {
        let mode = self.term.mode();
        TerminalInputModes {
            application_cursor: mode.contains(TermMode::APP_CURSOR),
            application_keypad: mode.contains(TermMode::APP_KEYPAD),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            mouse_reporting: mode.intersects(TermMode::MOUSE_MODE),
            mouse_motion: mode.contains(TermMode::MOUSE_MOTION),
            mouse_drag: mode.contains(TermMode::MOUSE_DRAG),
            sgr_mouse: mode.contains(TermMode::SGR_MOUSE),
        }
    }

    /// Encode a non-text virtual key using the terminal's current input modes.
    pub fn encode_key(&self, key: TerminalKey, modifiers: TerminalModifiers) -> Option<Vec<u8>> {
        encode_key(self.input_modes(), key, modifiers)
    }

    /// Encode committed text. The host must not call this for IME preedit text.
    pub fn encode_text(&self, text: &str, modifiers: TerminalModifiers) -> Vec<u8> {
        encode_text(text, modifiers)
    }

    /// Normalize a user-initiated clipboard paste and apply bracketed-paste mode when active.
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        encode_paste(text, self.input_modes())
    }

    /// Encode an xterm SGR mouse event if the terminal is currently reporting the event type.
    pub fn encode_mouse(
        &self,
        point: GridPoint,
        event: TerminalMouseEvent,
        modifiers: TerminalModifiers,
    ) -> Option<Vec<u8>> {
        encode_sgr_mouse(self.input_modes(), point, event, modifiers)
    }

    /// Encode a focus transition when the terminal requested xterm focus reporting.
    pub fn encode_focus(&self, focused: bool) -> Option<Vec<u8>> {
        self.term.mode().contains(TermMode::FOCUS_IN_OUT).then(|| {
            if focused {
                b"\x1b[I".to_vec()
            } else {
                b"\x1b[O".to_vec()
            }
        })
    }

    /// Scroll the visible viewport through locally retained terminal history.
    pub fn scroll_viewport(&mut self, lines: i32) {
        if lines == 0 {
            return;
        }
        self.term.scroll_display(Scroll::Delta(lines));
        self.dirty.store(true, Ordering::Release);
        self.dispatch_core_events();
    }

    /// Returns whether the core has changed since the last call that consumed the dirty flag.
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Consume the renderer wakeup signal.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Copy the active viewport into an immutable renderer-neutral value.
    pub fn snapshot(&self) -> TerminalSnapshot {
        let content = self.term.renderable_content();
        let cells = content
            .display_iter
            .map(|indexed| snapshot_cell(indexed.cell))
            .collect();
        let cursor = CursorState {
            row: u16::try_from(content.cursor.point.line.0).unwrap_or(0),
            column: u16::try_from(content.cursor.point.column.0).unwrap_or(0),
            shape: cursor_shape(content.cursor.shape),
            blinking: self.term.cursor_style().blinking,
        };

        TerminalSnapshot {
            size: self.size,
            cells,
            cursor,
            title: self.title.clone(),
            alternate_screen: self.term.mode().contains(TermMode::ALT_SCREEN),
        }
    }

    /// Poll an application-owned event.  Clipboard and hyperlink events require an explicit host
    /// decision; this core never accesses the clipboard or opens URLs.
    pub fn poll_host_event(&self) -> Option<HostEvent> {
        self.host_events.try_recv().ok()
    }

    /// Poll an outbound byte response generated by the terminal engine (for example DSR).
    pub fn poll_outbound(&self) -> Option<Vec<u8>> {
        self.outbound_rx.try_recv().ok()
    }

    /// Complete an OSC 52 clipboard read after the host approves it.
    pub fn respond_to_clipboard_read(
        &self,
        request_id: u64,
        text: Option<&str>,
    ) -> Result<(), TerminalError> {
        let formatter = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| TerminalError::ResponseStateUnavailable)?;
            pending
                .clipboard
                .remove(&request_id)
                .ok_or(TerminalError::ResponseNotFound(request_id))?
        };

        if let Some(text) = text {
            self.outbound_tx
                .send(formatter(text).into_bytes())
                .map_err(|_| TerminalError::OutboundChannelDisconnected)?;
        }

        Ok(())
    }

    /// Complete an OSC color query after the host selects the color to disclose.
    pub fn respond_to_color_request(
        &self,
        request_id: u64,
        color: Option<RgbColor>,
    ) -> Result<(), TerminalError> {
        let formatter = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| TerminalError::ResponseStateUnavailable)?;
            pending
                .color
                .remove(&request_id)
                .ok_or(TerminalError::ResponseNotFound(request_id))?
        };

        if let Some(color) = color {
            self.outbound_tx
                .send(
                    formatter(Rgb {
                        r: color.red,
                        g: color.green,
                        b: color.blue,
                    })
                    .into_bytes(),
                )
                .map_err(|_| TerminalError::OutboundChannelDisconnected)?;
        }

        Ok(())
    }

    /// Ask the host to open a link from a snapshot cell.  The host chooses whether and how to
    /// launch it.
    pub fn request_hyperlink_open(&self, row: u16, column: u16) -> bool {
        let Some(uri) = self
            .snapshot()
            .cell(row, column)
            .and_then(|cell| cell.hyperlink.clone())
        else {
            return false;
        };

        self.host_events_tx
            .send(HostEvent::HyperlinkOpenRequest { uri })
            .is_ok()
    }

    fn dispatch_core_events(&mut self) {
        loop {
            match self.core_events.try_recv() {
                Ok(CoreEvent::Title(title)) => {
                    self.title = title.clone();
                    let _ = self.host_events_tx.send(HostEvent::TitleChanged(title));
                }
                Ok(CoreEvent::Host(event)) => {
                    let _ = self.host_events_tx.send(event);
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
        }
    }
}

/// Encode a terminal special key for a captured terminal mode snapshot.
pub fn encode_key(
    modes: TerminalInputModes,
    key: TerminalKey,
    modifiers: TerminalModifiers,
) -> Option<Vec<u8>> {
    let modifiers = modifiers.xterm_parameter();
    let modified = modifiers != 1;
    let bytes = match key {
        TerminalKey::ArrowUp => cursor_key(modes.application_cursor, 'A', modifiers),
        TerminalKey::ArrowDown => cursor_key(modes.application_cursor, 'B', modifiers),
        TerminalKey::ArrowRight => cursor_key(modes.application_cursor, 'C', modifiers),
        TerminalKey::ArrowLeft => cursor_key(modes.application_cursor, 'D', modifiers),
        TerminalKey::Home => home_end_key(modes.application_cursor, 'H', modifiers),
        TerminalKey::End => home_end_key(modes.application_cursor, 'F', modifiers),
        TerminalKey::Insert => tilde_key(2, modifiers),
        TerminalKey::Delete => tilde_key(3, modifiers),
        TerminalKey::PageUp => tilde_key(5, modifiers),
        TerminalKey::PageDown => tilde_key(6, modifiers),
        TerminalKey::Function(number) => function_key(number, modifiers)?,
        TerminalKey::Escape => {
            let mut bytes = Vec::with_capacity(2);
            if modifiers & 2 != 0 {
                bytes.push(0x1b);
            }
            bytes.push(0x1b);
            bytes
        }
        TerminalKey::Tab if !modified => b"\t".to_vec(),
        TerminalKey::Tab if modifiers == 2 => b"\x1b[Z".to_vec(),
        TerminalKey::Tab => format!("\x1b[1;{modifiers}I").into_bytes(),
        TerminalKey::Enter => prefixed_control(b'\r', modifiers),
        TerminalKey::Backspace => prefixed_control(0x7f, modifiers),
        TerminalKey::KeypadDigit(number) if modes.application_keypad && number <= 9 => {
            let keypad = b"pqrstuvwxy";
            prefixed_ss3(keypad[usize::from(number)], modifiers)
        }
        TerminalKey::KeypadDecimal if modes.application_keypad => prefixed_ss3(b'n', modifiers),
        TerminalKey::KeypadEnter if modes.application_keypad => prefixed_ss3(b'M', modifiers),
        TerminalKey::KeypadAdd if modes.application_keypad => prefixed_ss3(b'k', modifiers),
        TerminalKey::KeypadSubtract if modes.application_keypad => prefixed_ss3(b'm', modifiers),
        TerminalKey::KeypadMultiply if modes.application_keypad => prefixed_ss3(b'j', modifiers),
        TerminalKey::KeypadDivide if modes.application_keypad => prefixed_ss3(b'o', modifiers),
        _ => return None,
    };
    Some(bytes)
}

/// Encode committed Unicode text. Alt receives the conventional ESC prefix.
pub fn encode_text(text: &str, modifiers: TerminalModifiers) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + usize::from(modifiers.alt));
    if modifiers.alt {
        bytes.push(0x1b);
    }
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// Normalize Windows clipboard line endings for terminal paste.
pub fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Apply xterm bracketed-paste framing only when the terminal opted in.
pub fn encode_paste(text: &str, modes: TerminalInputModes) -> Vec<u8> {
    let text = normalize_paste(text);
    if modes.bracketed_paste {
        let mut bytes = Vec::with_capacity(text.len() + 12);
        bytes.extend_from_slice(b"\x1b[200~");
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        bytes
    } else {
        text.into_bytes()
    }
}

/// Encode xterm SGR mouse reporting. Points are zero-indexed and become one-indexed on the wire.
pub fn encode_sgr_mouse(
    modes: TerminalInputModes,
    point: GridPoint,
    event: TerminalMouseEvent,
    modifiers: TerminalModifiers,
) -> Option<Vec<u8>> {
    if !modes.mouse_reporting {
        return None;
    }

    let modifier_bits = (u8::from(modifiers.shift) * 4)
        + (u8::from(modifiers.alt) * 8)
        + (u8::from(modifiers.control) * 16);
    let (button, final_byte) = match event {
        TerminalMouseEvent::Press(button) => (mouse_button_code(button), b'M'),
        TerminalMouseEvent::Release(_) => (3, b'm'),
        TerminalMouseEvent::Move { held } => {
            if !modes.mouse_motion && !(modes.mouse_drag && held.is_some()) {
                return None;
            }
            (32 + held.map_or(3, mouse_button_code), b'M')
        }
        TerminalMouseEvent::WheelUp => (64, b'M'),
        TerminalMouseEvent::WheelDown => (65, b'M'),
    };
    let button = button + modifier_bits;
    let column = u32::from(point.column) + 1;
    let row = u32::from(point.row) + 1;
    Some(format!("\x1b[<{button};{column};{row}{}", char::from(final_byte)).into_bytes())
}

fn cursor_key(application_cursor: bool, final_byte: char, modifiers: u8) -> Vec<u8> {
    if modifiers == 1 && application_cursor {
        format!("\x1bO{final_byte}").into_bytes()
    } else if modifiers == 1 {
        format!("\x1b[{final_byte}").into_bytes()
    } else {
        format!("\x1b[1;{modifiers}{final_byte}").into_bytes()
    }
}

fn home_end_key(application_cursor: bool, final_byte: char, modifiers: u8) -> Vec<u8> {
    if modifiers == 1 && application_cursor {
        format!("\x1bO{final_byte}").into_bytes()
    } else if modifiers == 1 {
        format!("\x1b[{final_byte}").into_bytes()
    } else {
        format!("\x1b[1;{modifiers}{final_byte}").into_bytes()
    }
}

fn tilde_key(number: u8, modifiers: u8) -> Vec<u8> {
    if modifiers == 1 {
        format!("\x1b[{number}~").into_bytes()
    } else {
        format!("\x1b[{number};{modifiers}~").into_bytes()
    }
}

fn function_key(number: u8, modifiers: u8) -> Option<Vec<u8>> {
    match number {
        1..=4 if modifiers == 1 => {
            Some(format!("\x1bO{}", char::from(b'P' + number - 1)).into_bytes())
        }
        1..=4 => Some(format!("\x1b[1;{modifiers}{}", char::from(b'P' + number - 1)).into_bytes()),
        5..=12 => {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][usize::from(number - 5)];
            Some(tilde_key(code, modifiers))
        }
        _ => None,
    }
}

fn prefixed_control(byte: u8, modifiers: u8) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2);
    if modifiers & 2 != 0 {
        bytes.push(0x1b);
    }
    bytes.push(byte);
    bytes
}

fn prefixed_ss3(final_byte: u8, modifiers: u8) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(3);
    if modifiers & 2 != 0 {
        bytes.push(0x1b);
    }
    bytes.extend_from_slice(&[0x1b, b'O', final_byte]);
    bytes
}

const fn mouse_button_code(button: TerminalMouseButton) -> u8 {
    match button {
        TerminalMouseButton::Left => 0,
        TerminalMouseButton::Middle => 1,
        TerminalMouseButton::Right => 2,
    }
}

fn clipboard_selection(selection: ClipboardType) -> ClipboardSelection {
    match selection {
        ClipboardType::Clipboard => ClipboardSelection::Clipboard,
        ClipboardType::Selection => ClipboardSelection::PrimarySelection,
    }
}

fn snapshot_cell(cell: &Cell) -> SnapshotCell {
    let flags = cell.flags;
    let width = if flags.contains(Flags::WIDE_CHAR_SPACER)
        || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
    {
        CellWidth::Continuation
    } else if flags.contains(Flags::WIDE_CHAR) {
        CellWidth::Wide
    } else {
        CellWidth::Single
    };

    let underline = if flags.contains(Flags::DOUBLE_UNDERLINE) {
        UnderlineStyle::Double
    } else if flags.contains(Flags::UNDERCURL) {
        UnderlineStyle::Curly
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        UnderlineStyle::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        UnderlineStyle::Dashed
    } else if flags.contains(Flags::UNDERLINE) {
        UnderlineStyle::Single
    } else {
        UnderlineStyle::None
    };

    SnapshotCell {
        character: cell.c,
        width,
        foreground: terminal_color(cell.fg),
        background: terminal_color(cell.bg),
        attributes: CellAttributes {
            bold: flags.contains(Flags::BOLD),
            dim: flags.contains(Flags::DIM),
            italic: flags.contains(Flags::ITALIC),
            inverse: flags.contains(Flags::INVERSE),
            hidden: flags.contains(Flags::HIDDEN),
            strikeout: flags.contains(Flags::STRIKEOUT),
            underline,
        },
        hyperlink: cell.hyperlink().map(|link| link.uri().to_owned()),
        combining: cell.zerowidth().unwrap_or_default().to_vec(),
    }
}

fn terminal_color(color: Color) -> TerminalColor {
    match color {
        Color::Named(color) => TerminalColor::Named(named_terminal_color(color)),
        Color::Indexed(index) => TerminalColor::Indexed(index),
        Color::Spec(color) => TerminalColor::Rgb(RgbColor {
            red: color.r,
            green: color.g,
            blue: color.b,
        }),
    }
}

fn named_terminal_color(color: NamedColor) -> NamedTerminalColor {
    match color {
        NamedColor::Black => NamedTerminalColor::Black,
        NamedColor::Red => NamedTerminalColor::Red,
        NamedColor::Green => NamedTerminalColor::Green,
        NamedColor::Yellow => NamedTerminalColor::Yellow,
        NamedColor::Blue => NamedTerminalColor::Blue,
        NamedColor::Magenta => NamedTerminalColor::Magenta,
        NamedColor::Cyan => NamedTerminalColor::Cyan,
        NamedColor::White => NamedTerminalColor::White,
        NamedColor::BrightBlack => NamedTerminalColor::BrightBlack,
        NamedColor::BrightRed => NamedTerminalColor::BrightRed,
        NamedColor::BrightGreen => NamedTerminalColor::BrightGreen,
        NamedColor::BrightYellow => NamedTerminalColor::BrightYellow,
        NamedColor::BrightBlue => NamedTerminalColor::BrightBlue,
        NamedColor::BrightMagenta => NamedTerminalColor::BrightMagenta,
        NamedColor::BrightCyan => NamedTerminalColor::BrightCyan,
        NamedColor::BrightWhite => NamedTerminalColor::BrightWhite,
        NamedColor::Foreground => NamedTerminalColor::Foreground,
        NamedColor::Background => NamedTerminalColor::Background,
        NamedColor::Cursor => NamedTerminalColor::Cursor,
        NamedColor::DimBlack => NamedTerminalColor::DimBlack,
        NamedColor::DimRed => NamedTerminalColor::DimRed,
        NamedColor::DimGreen => NamedTerminalColor::DimGreen,
        NamedColor::DimYellow => NamedTerminalColor::DimYellow,
        NamedColor::DimBlue => NamedTerminalColor::DimBlue,
        NamedColor::DimMagenta => NamedTerminalColor::DimMagenta,
        NamedColor::DimCyan => NamedTerminalColor::DimCyan,
        NamedColor::DimWhite => NamedTerminalColor::DimWhite,
        NamedColor::BrightForeground => NamedTerminalColor::BrightForeground,
        NamedColor::DimForeground => NamedTerminalColor::DimForeground,
    }
}

fn cursor_shape(shape: AlacrittyCursorShape) -> CursorShape {
    match shape {
        AlacrittyCursorShape::Block => CursorShape::Block,
        AlacrittyCursorShape::Underline => CursorShape::Underline,
        AlacrittyCursorShape::Beam => CursorShape::Beam,
        AlacrittyCursorShape::HollowBlock => CursorShape::HollowBlock,
        AlacrittyCursorShape::Hidden => CursorShape::Hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core() -> TerminalCore {
        let size = TerminalSize::new(12, 3).unwrap_or_else(|error| panic!("{error}"));
        TerminalCore::new(size).unwrap_or_else(|error| panic!("{error}"))
    }

    #[test]
    fn parses_fragmented_utf8_and_escape_sequences() {
        let mut core = core();
        core.feed(b"hel\x1b[3");
        core.feed(b"1mlo \xc3");
        core.feed(b"\xa9");

        let snapshot = core.snapshot();
        assert_eq!(snapshot.cell(0, 0).map(|cell| cell.character), Some('h'));
        assert_eq!(snapshot.cell(0, 3).map(|cell| cell.character), Some('l'));
        assert_eq!(
            snapshot.cell(0, 3).map(|cell| cell.foreground),
            Some(TerminalColor::Named(NamedTerminalColor::Red))
        );
        assert_eq!(snapshot.cell(0, 6).map(|cell| cell.character), Some('é'));
    }

    #[test]
    fn alternate_screen_and_cursor_are_reflected_in_snapshot() {
        let mut core = core();
        core.feed(b"primary\x1b[?1049h\x1b[2;3Halt");

        let alternate = core.snapshot();
        assert!(alternate.alternate_screen);
        assert_eq!(alternate.cell(1, 2).map(|cell| cell.character), Some('a'));
        assert_eq!(alternate.cursor.row, 1);
        assert_eq!(alternate.cursor.column, 5);

        core.feed(b"\x1b[?1049l");
        let primary = core.snapshot();
        assert!(!primary.alternate_screen);
        assert_eq!(primary.cell(0, 0).map(|cell| cell.character), Some('p'));
    }

    #[test]
    fn snapshot_preserves_wide_cell_continuations() {
        let mut core = core();
        core.feed("界".as_bytes());

        let snapshot = core.snapshot();
        assert_eq!(
            snapshot.cell(0, 0).map(|cell| cell.width),
            Some(CellWidth::Wide)
        );
        assert_eq!(
            snapshot.cell(0, 1).map(|cell| cell.width),
            Some(CellWidth::Continuation)
        );
    }

    #[test]
    fn title_and_device_status_are_delivered_to_the_host() {
        let mut core = core();
        core.feed(b"\x1b]2;session title\x07\x1b[5n");

        assert_eq!(core.snapshot().title.as_deref(), Some("session title"));
        assert_eq!(
            core.poll_host_event(),
            Some(HostEvent::TitleChanged(Some("session title".to_owned())))
        );
        assert_eq!(core.poll_outbound(), Some(b"\x1b[0n".to_vec()));
    }

    #[test]
    fn clipboard_store_is_an_explicit_host_request() {
        let mut core = core();
        core.feed(b"\x1b]52;c;aGVsbG8=\x07");

        assert_eq!(
            core.poll_host_event(),
            Some(HostEvent::ClipboardWriteRequest {
                selection: ClipboardSelection::Clipboard,
                text: "hello".to_owned(),
            })
        );
    }

    #[test]
    fn special_keys_follow_application_and_modifier_modes() {
        let application = TerminalInputModes {
            application_cursor: true,
            ..Default::default()
        };
        assert_eq!(
            encode_key(
                application,
                TerminalKey::ArrowUp,
                TerminalModifiers::default()
            ),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(
                application,
                TerminalKey::ArrowLeft,
                TerminalModifiers {
                    control: true,
                    ..Default::default()
                }
            ),
            Some(b"\x1b[1;5D".to_vec())
        );
        assert_eq!(
            encode_key(
                TerminalInputModes::default(),
                TerminalKey::Function(5),
                TerminalModifiers {
                    alt: true,
                    ..Default::default()
                }
            ),
            Some(b"\x1b[15;3~".to_vec())
        );
        assert_eq!(
            encode_key(
                TerminalInputModes::default(),
                TerminalKey::Tab,
                TerminalModifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            Some(b"\x1b[Z".to_vec())
        );
    }

    #[test]
    fn parser_modes_drive_host_input_encoding() {
        let mut core = core();
        core.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h");

        let modes = core.input_modes();
        assert!(modes.application_cursor);
        assert!(modes.bracketed_paste);
        assert!(modes.mouse_reporting);
        assert!(modes.sgr_mouse);
        assert_eq!(
            core.encode_key(TerminalKey::ArrowRight, TerminalModifiers::default()),
            Some(b"\x1bOC".to_vec())
        );
        assert_eq!(core.encode_paste("a\r\nb"), b"\x1b[200~a\nb\x1b[201~");
    }

    #[test]
    fn paste_normalizes_windows_lines_and_honors_bracketed_mode() {
        assert_eq!(normalize_paste("one\r\ntwo\rthree"), "one\ntwo\rthree");
        assert_eq!(
            encode_paste(
                "one\r\ntwo",
                TerminalInputModes {
                    bracketed_paste: true,
                    ..Default::default()
                }
            ),
            b"\x1b[200~one\ntwo\x1b[201~".to_vec()
        );
    }

    #[test]
    fn selection_extraction_keeps_rows_and_omits_wide_continuations() {
        let mut core = core();
        core.feed("a界\r\nbc".as_bytes());
        let snapshot = core.snapshot();
        let selection = TerminalSelection::new(
            GridPoint { row: 0, column: 0 },
            GridPoint { row: 1, column: 1 },
        );
        assert_eq!(snapshot.selection_text(selection), "a界\nbc");
    }

    #[test]
    fn sgr_mouse_uses_one_based_coordinates_and_modifier_bits() {
        let modes = TerminalInputModes {
            mouse_reporting: true,
            mouse_drag: true,
            sgr_mouse: true,
            ..Default::default()
        };
        assert_eq!(
            encode_sgr_mouse(
                modes,
                GridPoint { row: 2, column: 4 },
                TerminalMouseEvent::Move {
                    held: Some(TerminalMouseButton::Left)
                },
                TerminalModifiers {
                    control: true,
                    ..Default::default()
                }
            ),
            Some(b"\x1b[<48;5;3M".to_vec())
        );
        assert_eq!(
            encode_sgr_mouse(
                modes,
                GridPoint { row: 0, column: 0 },
                TerminalMouseEvent::Release(TerminalMouseButton::Left),
                TerminalModifiers::default()
            ),
            Some(b"\x1b[<3;1;1m".to_vec())
        );
    }
}
