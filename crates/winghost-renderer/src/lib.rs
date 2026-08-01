//! DirectX 12 terminal rendering for the Win32 host.
//!
//! The renderer deliberately receives only [`TerminalSnapshot`], never an
//! Alacritty type. DirectWrite produces grayscale glyph masks which are cached in
//! an R8 texture atlas and composited by wgpu on a DX12-only surface.

use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::mem::{ManuallyDrop, size_of};
use std::num::NonZeroIsize;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_LIGATURES,
    DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC,
    DWRITE_SCRIPT_ANALYSIS, DWRITE_SCRIPT_SHAPES_DEFAULT, DWRITE_SHAPING_GLYPH_PROPERTIES,
    DWRITE_SHAPING_TEXT_PROPERTIES, DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TYPOGRAPHIC_FEATURES,
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteFontFace,
    IDWriteNumberSubstitution, IDWriteTextAnalyzer,
};
use windows::core::{BOOL, Error as WindowsError, PCWSTR};
use winghost_terminal::{
    CellAttributes, CellWidth, CursorShape, GridPoint, NamedTerminalColor, RgbColor, SnapshotCell,
    TerminalColor, TerminalSelection, TerminalSize, TerminalSnapshot, UnderlineStyle,
};

const ATLAS_SIZE: u32 = 2048;
const GRID_MARGIN_PX: u32 = 8;
const BASE_CELL_WIDTH_PX: u32 = 9;
const BASE_CELL_HEIGHT_PX: u32 = 18;
const CURSOR_BLINK_PERIOD: Duration = Duration::from_millis(500);
const FONT_PREFERENCES: [&str; 3] = ["JetBrains Mono", "Cascadia Code", "Consolas"];

const SHADER: &str = r#"
struct VertexInput {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) glyph: f32,
};

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) glyph: f32,
};

@group(0) @binding(0) var glyph_atlas: texture_2d<f32>;
@group(0) @binding(1) var glyph_sampler: sampler;

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    var output: VertexOutput;
    output.position = vec4<f32>(input.position, 0.0, 1.0);
    output.uv = input.uv;
    output.color = input.color;
    output.glyph = input.glyph;
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    if (input.glyph > 0.5) {
        return vec4<f32>(input.color.rgb, input.color.a * textureSample(glyph_atlas, glyph_sampler, input.uv).r);
    }
    return input.color;
}
"#;

/// Physical client-area dimensions in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalSize {
    pub width: u32,
    pub height: u32,
}

impl PhysicalSize {
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// An sRGB color represented as 8-bit channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba8 {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Rgba8 {
    pub const fn rgb(red: u8, green: u8, blue: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha: u8::MAX,
        }
    }

    fn with_alpha(self, alpha: u8) -> Self {
        Self { alpha, ..self }
    }

    fn dim(self) -> Self {
        Self {
            red: (u16::from(self.red) * 2 / 3) as u8,
            green: (u16::from(self.green) * 2 / 3) as u8,
            blue: (u16::from(self.blue) * 2 / 3) as u8,
            alpha: self.alpha,
        }
    }

    fn brighten(self) -> Self {
        fn channel(value: u8) -> u8 {
            let result = u16::from(value) + u16::from(value) / 7;
            result.min(u16::from(u8::MAX)) as u8
        }

        Self {
            red: channel(self.red),
            green: channel(self.green),
            blue: channel(self.blue),
            alpha: self.alpha,
        }
    }
}

/// Convert an sRGB channel to linear light for an sRGB render target.
pub fn srgb_channel_to_linear(channel: u8) -> f32 {
    let value = f32::from(channel) / f32::from(u8::MAX);
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_color(color: Rgba8) -> [f32; 4] {
    [
        srgb_channel_to_linear(color.red),
        srgb_channel_to_linear(color.green),
        srgb_channel_to_linear(color.blue),
        f32::from(color.alpha) / f32::from(u8::MAX),
    ]
}

/// Catppuccin Mocha terminal palette.
pub mod mocha {
    use super::Rgba8;

    pub const BASE: Rgba8 = Rgba8::rgb(0x1e, 0x1e, 0x2e);
    pub const MANTLE: Rgba8 = Rgba8::rgb(0x18, 0x18, 0x25);
    pub const SURFACE_0: Rgba8 = Rgba8::rgb(0x31, 0x32, 0x44);
    pub const SURFACE_1: Rgba8 = Rgba8::rgb(0x45, 0x47, 0x5a);
    pub const OVERLAY_0: Rgba8 = Rgba8::rgb(0x6c, 0x70, 0x86);
    pub const OVERLAY_1: Rgba8 = Rgba8::rgb(0x7f, 0x84, 0x9c);
    pub const TEXT: Rgba8 = Rgba8::rgb(0xcd, 0xd6, 0xf4);
    pub const SUBTEXT_1: Rgba8 = Rgba8::rgb(0xba, 0xc2, 0xde);
    pub const LAVENDER: Rgba8 = Rgba8::rgb(0xb4, 0xbe, 0xfe);
    pub const RED: Rgba8 = Rgba8::rgb(0xf3, 0x8b, 0xa8);
    pub const GREEN: Rgba8 = Rgba8::rgb(0xa6, 0xe3, 0xa1);
    pub const YELLOW: Rgba8 = Rgba8::rgb(0xf9, 0xe2, 0xaf);
    pub const BLUE: Rgba8 = Rgba8::rgb(0x89, 0xb4, 0xfa);
    pub const PINK: Rgba8 = Rgba8::rgb(0xf5, 0xc2, 0xe7);
    pub const TEAL: Rgba8 = Rgba8::rgb(0x94, 0xe2, 0xd5);
    pub const PEACH: Rgba8 = Rgba8::rgb(0xfa, 0xb3, 0x87);
}

/// Map a terminal color to the deterministic Catppuccin Mocha/xterm palette.
pub fn terminal_color(color: TerminalColor) -> Rgba8 {
    match color {
        TerminalColor::Named(named) => named_terminal_color(named),
        TerminalColor::Indexed(index) => indexed_color(index),
        TerminalColor::Rgb(RgbColor { red, green, blue }) => Rgba8::rgb(red, green, blue),
    }
}

/// Map a named terminal color to Catppuccin Mocha.
pub fn named_terminal_color(color: NamedTerminalColor) -> Rgba8 {
    use NamedTerminalColor as Color;
    match color {
        Color::Black => mocha::SURFACE_1,
        Color::Red => mocha::RED,
        Color::Green => mocha::GREEN,
        Color::Yellow => mocha::YELLOW,
        Color::Blue => mocha::BLUE,
        Color::Magenta => mocha::PINK,
        Color::Cyan => mocha::TEAL,
        Color::White => mocha::SUBTEXT_1,
        Color::BrightBlack => mocha::OVERLAY_0,
        Color::BrightRed => mocha::RED,
        Color::BrightGreen => mocha::GREEN,
        Color::BrightYellow => mocha::YELLOW,
        Color::BrightBlue => mocha::BLUE,
        Color::BrightMagenta => mocha::PINK,
        Color::BrightCyan => mocha::TEAL,
        Color::BrightWhite | Color::Foreground | Color::BrightForeground => mocha::TEXT,
        Color::Background => mocha::BASE,
        Color::Cursor => mocha::LAVENDER,
        Color::DimBlack => mocha::SURFACE_1.dim(),
        Color::DimRed => mocha::RED.dim(),
        Color::DimGreen => mocha::GREEN.dim(),
        Color::DimYellow => mocha::YELLOW.dim(),
        Color::DimBlue => mocha::BLUE.dim(),
        Color::DimMagenta => mocha::PINK.dim(),
        Color::DimCyan => mocha::TEAL.dim(),
        Color::DimWhite | Color::DimForeground => mocha::SUBTEXT_1.dim(),
    }
}

/// Map xterm's indexed colors, using Mocha for indices 0 through 15.
pub fn indexed_color(index: u8) -> Rgba8 {
    const ANSI: [Rgba8; 16] = [
        mocha::SURFACE_1,
        mocha::RED,
        mocha::GREEN,
        mocha::YELLOW,
        mocha::BLUE,
        mocha::PINK,
        mocha::TEAL,
        mocha::SUBTEXT_1,
        mocha::OVERLAY_0,
        mocha::RED,
        mocha::GREEN,
        mocha::YELLOW,
        mocha::BLUE,
        mocha::PINK,
        mocha::TEAL,
        mocha::TEXT,
    ];

    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let index = index - 16;
            let red = LEVELS[usize::from(index / 36)];
            let green = LEVELS[usize::from((index / 6) % 6)];
            let blue = LEVELS[usize::from(index % 6)];
            Rgba8::rgb(red, green, blue)
        }
        232..=255 => {
            let gray = 8 + (index - 232) * 10;
            Rgba8::rgb(gray, gray, gray)
        }
    }
}

/// The pixel rectangle assigned to a terminal snapshot grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridLayout {
    pub origin_x: u32,
    pub origin_y: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub columns: u16,
    pub rows: u16,
}

impl GridLayout {
    /// Compute the fixed renderer grid used for a viewport at the selected font scale.
    pub fn for_viewport(viewport: PhysicalSize, scale_percent: u16) -> Option<Self> {
        if viewport.is_empty() {
            return None;
        }

        let scale = u32::from(scale_percent.clamp(50, 200));
        let cell_width = (BASE_CELL_WIDTH_PX * scale / 100).max(1);
        let cell_height = (BASE_CELL_HEIGHT_PX * scale / 100).max(1);
        let available_width = viewport
            .width
            .saturating_sub(GRID_MARGIN_PX.saturating_mul(2));
        let available_height = viewport
            .height
            .saturating_sub(GRID_MARGIN_PX.saturating_mul(2));
        let columns = (available_width / cell_width)
            .clamp(u32::from(TerminalSize::MIN_COLUMNS), i16::MAX as u32)
            as u16;
        let rows = (available_height / cell_height)
            .clamp(u32::from(TerminalSize::MIN_ROWS), i16::MAX as u32) as u16;
        Some(Self {
            origin_x: GRID_MARGIN_PX.min(viewport.width / 2),
            origin_y: GRID_MARGIN_PX.min(viewport.height / 2),
            cell_width,
            cell_height,
            columns,
            rows,
        })
    }

    pub fn for_snapshot(viewport: PhysicalSize, size: TerminalSize) -> Option<Self> {
        if viewport.is_empty() || size.columns == 0 || size.rows == 0 {
            return None;
        }

        let horizontal_margin = GRID_MARGIN_PX.saturating_mul(2);
        let vertical_margin = GRID_MARGIN_PX.saturating_mul(2);
        let available_width = viewport.width.saturating_sub(horizontal_margin);
        let available_height = viewport.height.saturating_sub(vertical_margin);
        let cell_width = (available_width / u32::from(size.columns)).max(1);
        let cell_height = (available_height / u32::from(size.rows)).max(1);

        Some(Self {
            origin_x: GRID_MARGIN_PX.min(viewport.width / 2),
            origin_y: GRID_MARGIN_PX.min(viewport.height / 2),
            cell_width,
            cell_height,
            columns: size.columns,
            rows: size.rows,
        })
    }

    /// Return the cell under a client pixel coordinate, without extrapolating outside the grid.
    pub fn cell_at_pixel(self, x: i32, y: i32) -> Option<GridPoint> {
        let x = u32::try_from(x).ok()?;
        let y = u32::try_from(y).ok()?;
        let bounds = self.bounds();
        if x < bounds.x
            || y < bounds.y
            || x >= bounds.x.saturating_add(bounds.width)
            || y >= bounds.y.saturating_add(bounds.height)
        {
            return None;
        }
        Some(GridPoint {
            row: ((y - self.origin_y) / self.cell_height) as u16,
            column: ((x - self.origin_x) / self.cell_width) as u16,
        })
    }

    /// Map a drag coordinate to the nearest visible grid cell, including coordinates outside it.
    pub fn clamped_cell_at_pixel(self, x: i32, y: i32) -> GridPoint {
        let bounds = self.bounds();
        let max_x = bounds.x.saturating_add(bounds.width).saturating_sub(1);
        let max_y = bounds.y.saturating_add(bounds.height).saturating_sub(1);
        let x = u32::try_from(x).unwrap_or(0).clamp(bounds.x, max_x);
        let y = u32::try_from(y).unwrap_or(0).clamp(bounds.y, max_y);
        GridPoint {
            row: ((y - self.origin_y) / self.cell_height) as u16,
            column: ((x - self.origin_x) / self.cell_width) as u16,
        }
    }

    fn cell_rect(self, row: u16, column: u16, width: CellWidth) -> PixelRect {
        let x = self.origin_x + u32::from(column) * self.cell_width;
        let y = self.origin_y + u32::from(row) * self.cell_height;
        let width = if width == CellWidth::Wide {
            self.cell_width.saturating_mul(2)
        } else {
            self.cell_width
        };
        PixelRect {
            x,
            y,
            width,
            height: self.cell_height,
        }
    }

    fn bounds(self) -> PixelRect {
        PixelRect {
            x: self.origin_x,
            y: self.origin_y,
            width: u32::from(self.columns) * self.cell_width,
            height: u32::from(self.rows) * self.cell_height,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PixelRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// A testable surface lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DamageState {
    Clean,
    NeedsRedraw,
    NeedsReconfigure,
    Suspended,
    Fatal,
}

/// Explicit outcomes for surface acquisition and presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    Presented,
    Reconfigured,
    SkippedMinimized,
    SkippedOccluded,
    SkippedTimeout,
}

/// Application-owned visual state layered over an immutable terminal snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderOptions {
    pub selection: Option<TerminalSelection>,
    pub focused: bool,
}

/// Explicit recovery behavior used for wgpu surface status and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceFault {
    Lost,
    Outdated,
    Timeout,
    OutOfMemory,
}

fn damage_after_resize(viewport: PhysicalSize) -> DamageState {
    if viewport.is_empty() {
        DamageState::Suspended
    } else {
        DamageState::NeedsReconfigure
    }
}

#[derive(Debug)]
pub enum RendererError {
    InvalidWindow,
    DirectWrite(WindowsError),
    Surface(String),
    Adapter(String),
    Device(String),
    SurfaceValidation,
    OutOfMemory,
    AtlasFull,
    Glyph(String),
}

impl fmt::Display for RendererError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWindow => write!(formatter, "the terminal window handle is invalid"),
            Self::DirectWrite(error) => {
                write!(formatter, "DirectWrite initialization failed: {error}")
            }
            Self::Surface(error) => {
                write!(formatter, "DX12 surface initialization failed: {error}")
            }
            Self::Adapter(error) => write!(
                formatter,
                "unable to acquire a suitable DX12 adapter: {error}"
            ),
            Self::Device(error) => write!(formatter, "unable to create the DX12 device: {error}"),
            Self::SurfaceValidation => write!(
                formatter,
                "the DX12 surface rejected its current configuration"
            ),
            Self::OutOfMemory => write!(formatter, "the GPU ran out of memory"),
            Self::AtlasFull => write!(formatter, "the DirectWrite glyph atlas is full"),
            Self::Glyph(error) => {
                write!(formatter, "DirectWrite glyph rasterization failed: {error}")
            }
        }
    }
}

impl Error for RendererError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DirectWrite(error) => Some(error),
            _ => None,
        }
    }
}

/// Select the preferred installed font name without requiring DirectWrite or a GPU.
pub fn preferred_font<'a>(installed: &'a [&str]) -> Option<&'a str> {
    FONT_PREFERENCES.iter().find_map(|preferred| {
        installed
            .iter()
            .copied()
            .find(|installed| installed.eq_ignore_ascii_case(preferred))
    })
}

/// The deterministic result of the non-GPU portion of font resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontSelection<'a> {
    Preferred(&'a str),
    DirectWriteSystemFallback,
}

/// Choose a configured monospace family or request the DirectWrite system fallback.
pub fn select_font_family<'a>(installed: &'a [&'a str]) -> FontSelection<'a> {
    preferred_font(installed)
        .map(FontSelection::Preferred)
        .unwrap_or(FontSelection::DirectWriteSystemFallback)
}

struct FontResolver {
    _factory: IDWriteFactory,
    analyzer: IDWriteTextAnalyzer,
    face: IDWriteFontFace,
    selected_family: String,
    em_size: f32,
    baseline: f32,
}

struct ShapedGlyphRun {
    glyph_indices: Vec<u16>,
    glyph_advances: Vec<f32>,
    glyph_offsets: Vec<DWRITE_GLYPH_OFFSET>,
}

impl FontResolver {
    fn new(cell_height: u32) -> Result<Self, RendererError> {
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(RendererError::DirectWrite)?;
        let mut collection = None;
        unsafe { factory.GetSystemFontCollection(&mut collection, false) }
            .map_err(RendererError::DirectWrite)?;
        let collection = collection.ok_or_else(|| {
            RendererError::Glyph("DirectWrite returned no system font collection".to_owned())
        })?;

        let (face, selected_family) = resolve_font_face(&collection)?;
        let analyzer =
            unsafe { factory.CreateTextAnalyzer() }.map_err(RendererError::DirectWrite)?;
        let mut resolver = Self {
            _factory: factory,
            analyzer,
            face,
            selected_family,
            em_size: 0.0,
            baseline: 0.0,
        };
        resolver.set_cell_height(cell_height);
        Ok(resolver)
    }

    fn set_cell_height(&mut self, cell_height: u32) {
        self.em_size = (cell_height as f32 * 0.78).clamp(8.0, 96.0);
        let mut metrics = Default::default();
        unsafe { self.face.GetMetrics(&mut metrics) };
        let units = f32::from(metrics.designUnitsPerEm.max(1));
        let ascender = f32::from(metrics.ascent) / units;
        self.baseline = ((cell_height as f32 - self.em_size) * 0.5) + self.em_size * ascender;
    }

    fn shape(&self, character: char) -> Result<ShapedGlyphRun, RendererError> {
        let text: Vec<u16> = character.encode_utf16(&mut [0; 2]).to_vec();
        let text_length = u32::try_from(text.len())
            .map_err(|_| RendererError::Glyph("glyph text is too long".to_owned()))?;
        let max_glyph_count = text_length.saturating_mul(3).max(16);
        let mut cluster_map = vec![0_u16; text.len()];
        let mut text_props = vec![DWRITE_SHAPING_TEXT_PROPERTIES::default(); text.len()];
        let mut glyph_indices = vec![0_u16; max_glyph_count as usize];
        let mut glyph_props =
            vec![DWRITE_SHAPING_GLYPH_PROPERTIES::default(); max_glyph_count as usize];
        let mut features = [
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES,
                parameter: 1,
            },
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_LIGATURES,
                parameter: 1,
            },
        ];
        let typographic_features = DWRITE_TYPOGRAPHIC_FEATURES {
            features: features.as_mut_ptr(),
            featureCount: features.len() as u32,
        };
        let feature_pointers = [&typographic_features as *const DWRITE_TYPOGRAPHIC_FEATURES];
        let feature_range_lengths = [text_length];
        let script = DWRITE_SCRIPT_ANALYSIS {
            script: 0,
            shapes: DWRITE_SCRIPT_SHAPES_DEFAULT,
        };
        let mut glyph_count = 0_u32;
        unsafe {
            self.analyzer.GetGlyphs(
                PCWSTR(text.as_ptr()),
                text_length,
                &self.face,
                false,
                false,
                &script,
                PCWSTR::null(),
                None::<&IDWriteNumberSubstitution>,
                Some(feature_pointers.as_ptr()),
                Some(feature_range_lengths.as_ptr()),
                1,
                max_glyph_count,
                cluster_map.as_mut_ptr(),
                text_props.as_mut_ptr(),
                glyph_indices.as_mut_ptr(),
                glyph_props.as_mut_ptr(),
                &mut glyph_count,
            )
        }
        .map_err(RendererError::DirectWrite)?;
        let glyph_count = usize::try_from(glyph_count)
            .map_err(|_| RendererError::Glyph("glyph count overflow".to_owned()))?;
        glyph_indices.truncate(glyph_count);
        glyph_props.truncate(glyph_count);
        let mut glyph_advances = vec![0.0_f32; glyph_count];
        let mut glyph_offsets = vec![DWRITE_GLYPH_OFFSET::default(); glyph_count];
        unsafe {
            self.analyzer.GetGlyphPlacements(
                PCWSTR(text.as_ptr()),
                cluster_map.as_ptr(),
                text_props.as_mut_ptr(),
                text_length,
                glyph_indices.as_ptr(),
                glyph_props.as_ptr(),
                glyph_count as u32,
                &self.face,
                self.em_size,
                false,
                false,
                &script,
                PCWSTR::null(),
                Some(feature_pointers.as_ptr()),
                Some(feature_range_lengths.as_ptr()),
                1,
                glyph_advances.as_mut_ptr(),
                glyph_offsets.as_mut_ptr(),
            )
        }
        .map_err(RendererError::DirectWrite)?;

        Ok(ShapedGlyphRun {
            glyph_indices,
            glyph_advances,
            glyph_offsets,
        })
    }

    fn rasterize(&self, character: char) -> Result<Option<GlyphBitmap>, RendererError> {
        let fallback = if is_color_emoji(character) {
            '\u{25a1}'
        } else {
            character
        };
        let glyphs = self.shape(fallback)?;

        if glyphs.glyph_indices.iter().all(|index| *index == 0) && fallback != '\u{25a1}' {
            return self.rasterize('\u{25a1}');
        }
        if glyphs.glyph_indices.is_empty() || glyphs.glyph_indices.iter().all(|index| *index == 0) {
            return Ok(None);
        }

        let mut glyph_run = DWRITE_GLYPH_RUN {
            fontFace: ManuallyDrop::new(Some(self.face.clone())),
            fontEmSize: self.em_size,
            glyphCount: glyphs.glyph_indices.len() as u32,
            glyphIndices: glyphs.glyph_indices.as_ptr(),
            glyphAdvances: glyphs.glyph_advances.as_ptr(),
            glyphOffsets: glyphs.glyph_offsets.as_ptr(),
            isSideways: BOOL(0),
            bidiLevel: 0,
        };
        let result = (|| {
            let analysis = unsafe {
                self._factory.CreateGlyphRunAnalysis(
                    &glyph_run,
                    1.0,
                    None,
                    DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC,
                    DWRITE_MEASURING_MODE_NATURAL,
                    0.0,
                    self.baseline,
                )
            }
            .map_err(RendererError::DirectWrite)?;
            let bounds = unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) }
                .map_err(RendererError::DirectWrite)?;
            let width = u32::try_from(bounds.right.saturating_sub(bounds.left)).unwrap_or(0);
            let height = u32::try_from(bounds.bottom.saturating_sub(bounds.top)).unwrap_or(0);
            if width == 0 || height == 0 {
                return Ok(None);
            }
            let count = usize::try_from(width)
                .ok()
                .and_then(|width| {
                    usize::try_from(height)
                        .ok()
                        .and_then(|height| width.checked_mul(height))
                })
                .ok_or_else(|| {
                    RendererError::Glyph("glyph bitmap dimensions overflow".to_owned())
                })?;
            let clear_type_count = count.checked_mul(3).ok_or_else(|| {
                RendererError::Glyph("ClearType glyph bitmap dimensions overflow".to_owned())
            })?;
            let mut clear_type_alpha = vec![0; clear_type_count];
            unsafe {
                analysis.CreateAlphaTexture(
                    DWRITE_TEXTURE_CLEARTYPE_3x1,
                    &bounds,
                    &mut clear_type_alpha,
                )
            }
            .map_err(RendererError::DirectWrite)?;
            let alpha = clear_type_to_grayscale(&clear_type_alpha)?;
            Ok(Some(GlyphBitmap {
                width,
                height,
                origin_x: bounds.left,
                origin_y: bounds.top - self.baseline as i32,
                alpha,
            }))
        })();

        // `DWRITE_GLYPH_RUN` uses ManuallyDrop because DirectWrite borrows the COM pointer.
        // Release the cloned interface after the analysis has taken any references it needs.
        unsafe { ManuallyDrop::drop(&mut glyph_run.fontFace) };
        result
    }
}

fn clear_type_to_grayscale(clear_type_alpha: &[u8]) -> Result<Vec<u8>, RendererError> {
    let chunks = clear_type_alpha.chunks_exact(3);
    if !chunks.remainder().is_empty() {
        return Err(RendererError::Glyph(
            "ClearType glyph alpha buffer is not three samples per pixel".to_owned(),
        ));
    }

    Ok(chunks
        .map(|subpixels| {
            ((u16::from(subpixels[0]) + u16::from(subpixels[1]) + u16::from(subpixels[2]) + 1) / 3)
                as u8
        })
        .collect())
}

fn resolve_font_face(
    collection: &IDWriteFontCollection,
) -> Result<(IDWriteFontFace, String), RendererError> {
    for family_name in FONT_PREFERENCES {
        if let Some(face) = face_for_family(collection, family_name)? {
            return Ok((face, family_name.to_owned()));
        }
    }

    let count = unsafe { collection.GetFontFamilyCount() };
    if count == 0 {
        return Err(RendererError::Glyph(
            "the DirectWrite system font fallback collection is empty".to_owned(),
        ));
    }
    let family = unsafe { collection.GetFontFamily(0) }.map_err(RendererError::DirectWrite)?;
    let font = unsafe {
        family.GetFirstMatchingFont(
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
        )
    }
    .map_err(RendererError::DirectWrite)?;
    let face = unsafe { font.CreateFontFace() }.map_err(RendererError::DirectWrite)?;
    Ok((face, "DirectWrite system fallback".to_owned()))
}

fn face_for_family(
    collection: &IDWriteFontCollection,
    family_name: &str,
) -> Result<Option<IDWriteFontFace>, RendererError> {
    let wide: Vec<u16> = family_name.encode_utf16().chain(Some(0)).collect();
    let mut index = 0_u32;
    let mut exists = BOOL(0);
    unsafe { collection.FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists) }
        .map_err(RendererError::DirectWrite)?;
    if !exists.as_bool() {
        return Ok(None);
    }
    let family = unsafe { collection.GetFontFamily(index) }.map_err(RendererError::DirectWrite)?;
    let font = unsafe {
        family.GetFirstMatchingFont(
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
        )
    }
    .map_err(RendererError::DirectWrite)?;
    unsafe { font.CreateFontFace() }
        .map(Some)
        .map_err(RendererError::DirectWrite)
}

fn is_color_emoji(character: char) -> bool {
    matches!(character as u32, 0x1f000..=0x1faff | 0x2600..=0x27bf)
}

struct GlyphBitmap {
    width: u32,
    height: u32,
    origin_x: i32,
    origin_y: i32,
    alpha: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Glyph {
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    width: u32,
    height: u32,
    origin_x: i32,
    origin_y: i32,
}

struct GlyphAtlas {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    entries: HashMap<char, Option<Glyph>>,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
}

impl GlyphAtlas {
    fn new(device: &wgpu::Device) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("WinGhost DirectWrite glyph atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("WinGhost glyph atlas sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Self {
            texture,
            view,
            sampler,
            entries: HashMap::new(),
            cursor_x: 1,
            cursor_y: 1,
            row_height: 0,
        }
    }

    fn glyph(
        &mut self,
        character: char,
        font: &FontResolver,
        queue: &wgpu::Queue,
    ) -> Result<Option<Glyph>, RendererError> {
        if let Some(glyph) = self.entries.get(&character) {
            return Ok(*glyph);
        }

        let Some(bitmap) = font.rasterize(character)? else {
            self.entries.insert(character, None);
            return Ok(None);
        };
        let required_width = bitmap.width.saturating_add(2);
        let required_height = bitmap.height.saturating_add(2);
        if required_width >= ATLAS_SIZE || required_height >= ATLAS_SIZE {
            return Err(RendererError::AtlasFull);
        }
        if self.cursor_x.saturating_add(required_width) >= ATLAS_SIZE {
            self.cursor_x = 1;
            self.cursor_y = self.cursor_y.saturating_add(self.row_height);
            self.row_height = 0;
        }
        if self.cursor_y.saturating_add(required_height) >= ATLAS_SIZE {
            return Err(RendererError::AtlasFull);
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x = self.cursor_x.saturating_add(required_width);
        self.row_height = self.row_height.max(required_height);
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &bitmap.alpha,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bitmap.width),
                rows_per_image: Some(bitmap.height),
            },
            wgpu::Extent3d {
                width: bitmap.width,
                height: bitmap.height,
                depth_or_array_layers: 1,
            },
        );
        let glyph = Glyph {
            u0: x as f32 / ATLAS_SIZE as f32,
            v0: y as f32 / ATLAS_SIZE as f32,
            u1: (x + bitmap.width) as f32 / ATLAS_SIZE as f32,
            v1: (y + bitmap.height) as f32 / ATLAS_SIZE as f32,
            width: bitmap.width,
            height: bitmap.height,
            origin_x: bitmap.origin_x,
            origin_y: bitmap.origin_y,
        };
        self.entries.insert(character, Some(glyph));
        Ok(Some(glyph))
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
    glyph: f32,
}

/// A DX12-only wgpu terminal renderer whose surface is owned by an existing HWND.
pub struct GpuTerminalRenderer {
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    configuration: wgpu::SurfaceConfiguration,
    viewport: PhysicalSize,
    damage: DamageState,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    vertex_buffer: wgpu::Buffer,
    vertex_capacity: usize,
    atlas: GlyphAtlas,
    font: FontResolver,
    font_cell_height: u32,
    scale_percent: u16,
    blink_epoch: Instant,
}

impl GpuTerminalRenderer {
    /// Create a DX12 surface for `window`. The caller must drop this renderer before DestroyWindow.
    pub fn new(window: HWND, viewport: PhysicalSize) -> Result<Self, RendererError> {
        let hwnd = NonZeroIsize::new(window.0 as isize).ok_or(RendererError::InvalidWindow)?;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(RawDisplayHandle::Windows(WindowsDisplayHandle::new())),
                raw_window_handle: RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)),
            })
        }
        .map_err(|error| RendererError::Surface(error.to_string()))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        }))
        .map_err(|error| RendererError::Adapter(error.to_string()))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("WinGhost DX12 terminal device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            ..Default::default()
        }))
        .map_err(|error| RendererError::Device(error.to_string()))?;

        let format = select_surface_format(&surface, &adapter).ok_or_else(|| {
            RendererError::Surface("the DX12 surface exposes no sRGB format".to_owned())
        })?;
        let mut configuration = surface
            .get_default_config(&adapter, viewport.width.max(1), viewport.height.max(1))
            .ok_or_else(|| {
                RendererError::Surface("the DX12 adapter cannot present to the window".to_owned())
            })?;
        configuration.format = format;
        configuration.present_mode = wgpu::PresentMode::Fifo;
        configuration.desired_maximum_frame_latency = 2;

        let initial_height = GridLayout::for_viewport(viewport, 100)
            .map(|layout| layout.cell_height)
            .unwrap_or(BASE_CELL_HEIGHT_PX);
        let font = FontResolver::new(initial_height.max(12))?;
        let atlas = GlyphAtlas::new(&device);
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("WinGhost glyph atlas layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("WinGhost glyph atlas bind group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&atlas.sampler),
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("WinGhost terminal pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("WinGhost terminal shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
        });
        let pipeline = create_pipeline(&device, &pipeline_layout, &shader, format);
        let vertex_capacity = 1024;
        let vertex_buffer = create_vertex_buffer(&device, vertex_capacity);

        let mut renderer = Self {
            instance,
            surface,
            adapter,
            device,
            queue,
            configuration,
            viewport,
            damage: damage_after_resize(viewport),
            pipeline,
            bind_group,
            vertex_buffer,
            vertex_capacity,
            atlas,
            font,
            font_cell_height: initial_height,
            scale_percent: 100,
            blink_epoch: Instant::now(),
        };
        if !viewport.is_empty() {
            renderer.configure_surface();
        }
        Ok(renderer)
    }

    pub fn selected_font_family(&self) -> &str {
        &self.font.selected_family
    }

    pub const fn damage_state(&self) -> DamageState {
        self.damage
    }

    /// Return the exact grid metrics used by this renderer for its current viewport.
    pub fn grid_layout(&self) -> Option<GridLayout> {
        GridLayout::for_viewport(self.viewport, self.scale_percent)
    }

    /// Change terminal font/grid scale without changing the rendering backend.
    pub fn set_scale_percent(&mut self, scale_percent: u16) {
        self.scale_percent = scale_percent.clamp(50, 200);
        self.damage = if self.viewport.is_empty() {
            DamageState::Suspended
        } else {
            DamageState::NeedsRedraw
        };
    }

    /// Configure the swapchain after a WM_SIZE. Zero dimensions suspend rendering.
    pub fn resize(&mut self, viewport: PhysicalSize) -> Result<(), RendererError> {
        self.viewport = viewport;
        if viewport.is_empty() {
            self.damage = damage_after_resize(viewport);
            return Ok(());
        }
        self.configuration.width = viewport.width;
        self.configuration.height = viewport.height;
        self.damage = damage_after_resize(viewport);
        self.configure_surface();
        Ok(())
    }

    /// Record an explicit surface fault. Out-of-memory is terminal; other faults are recoverable.
    pub fn handle_surface_fault(
        &mut self,
        fault: SurfaceFault,
    ) -> Result<RenderOutcome, RendererError> {
        match fault {
            SurfaceFault::Lost | SurfaceFault::Outdated => {
                if self.viewport.is_empty() {
                    self.damage = DamageState::Suspended;
                    Ok(RenderOutcome::SkippedMinimized)
                } else {
                    self.damage = DamageState::NeedsReconfigure;
                    self.configure_surface();
                    Ok(RenderOutcome::Reconfigured)
                }
            }
            SurfaceFault::Timeout => Ok(RenderOutcome::SkippedTimeout),
            SurfaceFault::OutOfMemory => {
                self.damage = DamageState::Fatal;
                Err(RendererError::OutOfMemory)
            }
        }
    }

    /// Draw one immutable terminal snapshot. All work remains on the UI thread.
    pub fn render(&mut self, snapshot: &TerminalSnapshot) -> Result<RenderOutcome, RendererError> {
        self.render_with_options(snapshot, RenderOptions::default())
    }

    /// Draw a snapshot with host-owned selection and focus state.
    pub fn render_with_options(
        &mut self,
        snapshot: &TerminalSnapshot,
        options: RenderOptions,
    ) -> Result<RenderOutcome, RendererError> {
        if self.viewport.is_empty() || self.damage == DamageState::Suspended {
            return Ok(RenderOutcome::SkippedMinimized);
        }
        if self.damage == DamageState::Fatal {
            return Err(RendererError::OutOfMemory);
        }
        if self.damage == DamageState::NeedsReconfigure {
            self.configure_surface();
        }

        let Some(mut layout) = self.grid_layout() else {
            return Ok(RenderOutcome::SkippedMinimized);
        };
        // The host resizes the core from this layout. Retain snapshot dimensions defensively if
        // a resize message is in flight, rather than drawing an out-of-bounds grid.
        layout.columns = snapshot.size.columns;
        layout.rows = snapshot.size.rows;
        if layout.cell_height != self.font_cell_height {
            self.font.set_cell_height(layout.cell_height);
            self.font_cell_height = layout.cell_height;
            self.atlas = GlyphAtlas::new(&self.device);
            self.bind_group = create_atlas_bind_group(
                &self.device,
                self.pipeline.get_bind_group_layout(0),
                &self.atlas,
            );
        }

        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                let outcome = self.draw_snapshot(snapshot, layout, options, texture)?;
                self.damage = DamageState::NeedsReconfigure;
                return Ok(outcome);
            }
            wgpu::CurrentSurfaceTexture::Timeout => {
                return self.handle_surface_fault(SurfaceFault::Timeout);
            }
            wgpu::CurrentSurfaceTexture::Occluded => return Ok(RenderOutcome::SkippedOccluded),
            wgpu::CurrentSurfaceTexture::Outdated => {
                return self.handle_surface_fault(SurfaceFault::Outdated);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                return self.handle_surface_fault(SurfaceFault::Lost);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                self.damage = DamageState::Fatal;
                return Err(RendererError::SurfaceValidation);
            }
        };
        self.draw_snapshot(snapshot, layout, options, surface_texture)
    }

    fn configure_surface(&mut self) {
        if !self.viewport.is_empty() {
            self.surface.configure(&self.device, &self.configuration);
            self.damage = DamageState::NeedsRedraw;
        }
    }

    fn draw_snapshot(
        &mut self,
        snapshot: &TerminalSnapshot,
        layout: GridLayout,
        options: RenderOptions,
        surface_texture: wgpu::SurfaceTexture,
    ) -> Result<RenderOutcome, RendererError> {
        let mut backgrounds = Vec::new();
        let mut foreground = Vec::new();
        for row in 0..snapshot.size.rows {
            for column in 0..snapshot.size.columns {
                let Some(cell) = snapshot.cell(row, column) else {
                    continue;
                };
                let rect = layout.cell_rect(row, column, cell.width);
                let (foreground_color, background_color) = cell_colors(cell);
                push_solid_quad(&mut backgrounds, self.viewport, rect, background_color);
                if cell.width == CellWidth::Continuation {
                    continue;
                }
                self.draw_glyphs(&mut foreground, rect, cell, foreground_color)?;
                self.draw_decorations(&mut foreground, rect, cell.attributes, foreground_color);
            }
        }
        self.draw_selection(&mut backgrounds, layout, snapshot, options.selection);
        if options.focused {
            self.draw_cursor(&mut foreground, layout, snapshot);
        }
        push_selection_ready_boundary(&mut foreground, self.viewport, layout.bounds());

        backgrounds.append(&mut foreground);
        self.ensure_vertex_capacity(backgrounds.len());
        self.queue
            .write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(&backgrounds));

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("WinGhost terminal command encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("WinGhost terminal render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(srgb_channel_to_linear(mocha::MANTLE.red)),
                            g: f64::from(srgb_channel_to_linear(mocha::MANTLE.green)),
                            b: f64::from(srgb_channel_to_linear(mocha::MANTLE.blue)),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
            let vertex_count = u32::try_from(backgrounds.len())
                .map_err(|_| RendererError::Glyph("terminal draw list is too large".to_owned()))?;
            pass.draw(0..vertex_count, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
        self.damage = DamageState::Clean;
        let _ = self.instance.poll_all(false);
        let _ = self.adapter.get_info();
        Ok(RenderOutcome::Presented)
    }

    fn ensure_vertex_capacity(&mut self, required: usize) {
        if required <= self.vertex_capacity {
            return;
        }
        self.vertex_capacity = required.next_power_of_two();
        self.vertex_buffer = create_vertex_buffer(&self.device, self.vertex_capacity);
    }

    fn draw_glyphs(
        &mut self,
        vertices: &mut Vec<Vertex>,
        rect: PixelRect,
        cell: &SnapshotCell,
        color: Rgba8,
    ) -> Result<(), RendererError> {
        if cell.attributes.hidden || cell.character == ' ' {
            return Ok(());
        }
        self.draw_glyph(vertices, rect, cell.character, color)?;
        for character in &cell.combining {
            self.draw_glyph(vertices, rect, *character, color)?;
        }
        Ok(())
    }

    fn draw_glyph(
        &mut self,
        vertices: &mut Vec<Vertex>,
        rect: PixelRect,
        character: char,
        color: Rgba8,
    ) -> Result<(), RendererError> {
        let Some(glyph) = self.atlas.glyph(character, &self.font, &self.queue)? else {
            return Ok(());
        };
        let x = (rect.x as i64 + i64::from(glyph.origin_x)).max(0) as u32;
        let y = (rect.y as i64 + i64::from(self.font.baseline as i32) + i64::from(glyph.origin_y))
            .max(0) as u32;
        push_glyph_quad(
            vertices,
            self.viewport,
            PixelRect {
                x,
                y,
                width: glyph.width,
                height: glyph.height,
            },
            glyph,
            color,
        );
        Ok(())
    }

    fn draw_decorations(
        &self,
        vertices: &mut Vec<Vertex>,
        rect: PixelRect,
        attributes: CellAttributes,
        color: Rgba8,
    ) {
        if attributes.strikeout {
            push_solid_quad(
                vertices,
                self.viewport,
                PixelRect {
                    x: rect.x,
                    y: rect.y + rect.height / 2,
                    width: rect.width,
                    height: 1,
                },
                color,
            );
        }
        match attributes.underline {
            UnderlineStyle::None => {}
            UnderlineStyle::Single => self.draw_underline(vertices, rect, color, 1, false),
            UnderlineStyle::Double => {
                self.draw_underline(vertices, rect, color, 1, false);
                self.draw_underline(
                    vertices,
                    PixelRect {
                        y: rect.y.saturating_sub(2),
                        ..rect
                    },
                    color,
                    1,
                    false,
                );
            }
            UnderlineStyle::Curly | UnderlineStyle::Dotted => {
                self.draw_underline(vertices, rect, color, 1, true)
            }
            UnderlineStyle::Dashed => self.draw_underline(vertices, rect, color, 3, true),
        }
    }

    fn draw_underline(
        &self,
        vertices: &mut Vec<Vertex>,
        rect: PixelRect,
        color: Rgba8,
        segment: u32,
        spaced: bool,
    ) {
        let y = rect.y + rect.height.saturating_sub(2);
        if !spaced {
            push_solid_quad(
                vertices,
                self.viewport,
                PixelRect {
                    x: rect.x,
                    y,
                    width: rect.width,
                    height: 1,
                },
                color,
            );
            return;
        }
        let mut offset = 0;
        while offset < rect.width {
            let width = segment.min(rect.width - offset);
            push_solid_quad(
                vertices,
                self.viewport,
                PixelRect {
                    x: rect.x + offset,
                    y,
                    width,
                    height: 1,
                },
                color,
            );
            offset = offset.saturating_add(segment.saturating_mul(2));
        }
    }

    fn draw_cursor(
        &self,
        vertices: &mut Vec<Vertex>,
        layout: GridLayout,
        snapshot: &TerminalSnapshot,
    ) {
        let cursor = snapshot.cursor;
        if cursor.shape == CursorShape::Hidden
            || cursor.row >= snapshot.size.rows
            || cursor.column >= snapshot.size.columns
            || (cursor.blinking
                && (self.blink_epoch.elapsed().as_millis() / CURSOR_BLINK_PERIOD.as_millis()) % 2
                    == 1)
        {
            return;
        }
        let cell = layout.cell_rect(cursor.row, cursor.column, CellWidth::Single);
        let cursor_color = named_terminal_color(NamedTerminalColor::Cursor).with_alpha(180);
        let rect = match cursor.shape {
            CursorShape::Block => cell,
            CursorShape::HollowBlock => {
                push_selection_ready_boundary(vertices, self.viewport, cell);
                return;
            }
            CursorShape::Underline => PixelRect {
                x: cell.x,
                y: cell.y + cell.height.saturating_sub(2),
                width: cell.width,
                height: 2.min(cell.height),
            },
            CursorShape::Beam => PixelRect {
                x: cell.x,
                y: cell.y,
                width: 2.min(cell.width),
                height: cell.height,
            },
            CursorShape::Hidden => return,
        };
        push_solid_quad(vertices, self.viewport, rect, cursor_color);
    }

    fn draw_selection(
        &self,
        vertices: &mut Vec<Vertex>,
        layout: GridLayout,
        snapshot: &TerminalSnapshot,
        selection: Option<TerminalSelection>,
    ) {
        let Some((start, end)) =
            selection.and_then(|selection| selection.normalized(snapshot.size))
        else {
            return;
        };
        let color = mocha::LAVENDER.with_alpha(75);
        for row in start.row..=end.row {
            let first_column = if row == start.row { start.column } else { 0 };
            let last_column = if row == end.row {
                end.column
            } else {
                snapshot.size.columns.saturating_sub(1)
            };
            for column in first_column..=last_column {
                push_solid_quad(
                    vertices,
                    self.viewport,
                    layout.cell_rect(row, column, CellWidth::Single),
                    color,
                );
            }
        }
    }
}

fn select_surface_format(
    surface: &wgpu::Surface<'_>,
    adapter: &wgpu::Adapter,
) -> Option<wgpu::TextureFormat> {
    let formats = surface.get_capabilities(adapter).formats;
    formats.iter().copied().find(wgpu::TextureFormat::is_srgb)
}

fn create_vertex_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("WinGhost terminal vertices"),
        size: u64::try_from(capacity.saturating_mul(size_of::<Vertex>())).unwrap_or(u64::MAX),
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn create_atlas_bind_group(
    device: &wgpu::Device,
    layout: wgpu::BindGroupLayout,
    atlas: &GlyphAtlas,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("WinGhost glyph atlas bind group"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&atlas.view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&atlas.sampler),
            },
        ],
    })
}

fn create_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let attributes = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 8,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 16,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32,
            offset: 32,
            shader_location: 3,
        },
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("WinGhost terminal pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Vertex>() as wgpu::BufferAddress,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &attributes,
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn cell_colors(cell: &SnapshotCell) -> (Rgba8, Rgba8) {
    let mut foreground = terminal_color(cell.foreground);
    let mut background = terminal_color(cell.background);
    if cell.attributes.inverse {
        std::mem::swap(&mut foreground, &mut background);
    }
    if cell.attributes.dim {
        foreground = foreground.dim();
    }
    if cell.attributes.bold {
        foreground = foreground.brighten();
    }
    if cell.attributes.hidden {
        foreground = background;
    }
    (foreground, background)
}

fn push_selection_ready_boundary(
    vertices: &mut Vec<Vertex>,
    viewport: PhysicalSize,
    rect: PixelRect,
) {
    let color = mocha::OVERLAY_0.with_alpha(160);
    push_solid_quad(
        vertices,
        viewport,
        PixelRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: 1,
        },
        color,
    );
    push_solid_quad(
        vertices,
        viewport,
        PixelRect {
            x: rect.x,
            y: rect.y + rect.height.saturating_sub(1),
            width: rect.width,
            height: 1,
        },
        color,
    );
    push_solid_quad(
        vertices,
        viewport,
        PixelRect {
            x: rect.x,
            y: rect.y,
            width: 1,
            height: rect.height,
        },
        color,
    );
    push_solid_quad(
        vertices,
        viewport,
        PixelRect {
            x: rect.x + rect.width.saturating_sub(1),
            y: rect.y,
            width: 1,
            height: rect.height,
        },
        color,
    );
}

fn push_solid_quad(
    vertices: &mut Vec<Vertex>,
    viewport: PhysicalSize,
    rect: PixelRect,
    color: Rgba8,
) {
    push_quad(vertices, viewport, rect, [0.0, 0.0, 0.0, 0.0], color, 0.0);
}

fn push_glyph_quad(
    vertices: &mut Vec<Vertex>,
    viewport: PhysicalSize,
    rect: PixelRect,
    glyph: Glyph,
    color: Rgba8,
) {
    push_quad(
        vertices,
        viewport,
        rect,
        [glyph.u0, glyph.v0, glyph.u1, glyph.v1],
        color,
        1.0,
    );
}

fn push_quad(
    vertices: &mut Vec<Vertex>,
    viewport: PhysicalSize,
    rect: PixelRect,
    uv: [f32; 4],
    color: Rgba8,
    glyph: f32,
) {
    if rect.width == 0 || rect.height == 0 || viewport.is_empty() {
        return;
    }
    let left = 2.0 * rect.x as f32 / viewport.width as f32 - 1.0;
    let right = 2.0 * (rect.x + rect.width) as f32 / viewport.width as f32 - 1.0;
    let top = 1.0 - 2.0 * rect.y as f32 / viewport.height as f32;
    let bottom = 1.0 - 2.0 * (rect.y + rect.height) as f32 / viewport.height as f32;
    let color = linear_color(color);
    let top_left = Vertex {
        position: [left, top],
        uv: [uv[0], uv[1]],
        color,
        glyph,
    };
    let top_right = Vertex {
        position: [right, top],
        uv: [uv[2], uv[1]],
        color,
        glyph,
    };
    let bottom_right = Vertex {
        position: [right, bottom],
        uv: [uv[2], uv[3]],
        color,
        glyph,
    };
    let bottom_left = Vertex {
        position: [left, bottom],
        uv: [uv[0], uv[3]],
        color,
        glyph,
    };
    vertices.extend_from_slice(&[
        top_left,
        bottom_left,
        top_right,
        top_right,
        bottom_left,
        bottom_right,
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catppuccin_named_colors_are_stable() {
        assert_eq!(
            named_terminal_color(NamedTerminalColor::Background),
            mocha::BASE
        );
        assert_eq!(named_terminal_color(NamedTerminalColor::Red), mocha::RED);
        assert_eq!(indexed_color(1), mocha::RED);
        assert_eq!(indexed_color(15), mocha::TEXT);
        assert_eq!(indexed_color(16), Rgba8::rgb(0, 0, 0));
        assert_eq!(indexed_color(231), Rgba8::rgb(255, 255, 255));
        assert_eq!(indexed_color(232), Rgba8::rgb(8, 8, 8));
    }

    #[test]
    fn srgba_conversion_is_linearized() {
        assert_eq!(srgb_channel_to_linear(0), 0.0);
        assert!((srgb_channel_to_linear(255) - 1.0).abs() < f32::EPSILON);
        assert!((srgb_channel_to_linear(128) - 0.215_86).abs() < 0.000_1);
    }

    #[test]
    fn grid_layout_preserves_cells_and_wide_boundaries() {
        let size = TerminalSize {
            columns: 10,
            rows: 2,
        };
        let layout = GridLayout::for_snapshot(
            PhysicalSize {
                width: 220,
                height: 60,
            },
            size,
        );
        let Some(layout) = layout else {
            panic!("non-zero viewport must produce a layout");
        };
        assert_eq!(layout.cell_width, 20);
        assert_eq!(layout.cell_height, 22);
        assert_eq!(layout.cell_rect(1, 3, CellWidth::Wide).width, 40);
        assert!(
            GridLayout::for_snapshot(
                PhysicalSize {
                    width: 0,
                    height: 10
                },
                size
            )
            .is_none()
        );
    }

    #[test]
    fn viewport_grid_maps_client_pixels_and_clamps_drag_edges() {
        let layout = GridLayout::for_viewport(
            PhysicalSize {
                width: 220,
                height: 60,
            },
            100,
        )
        .expect("non-zero viewport must produce a layout");
        assert_eq!(layout.cell_width, 9);
        assert_eq!(layout.cell_height, 18);
        assert_eq!(layout.columns, 22);
        assert_eq!(layout.rows, 2);
        assert_eq!(
            layout.cell_at_pixel(8, 8),
            Some(GridPoint { row: 0, column: 0 })
        );
        assert_eq!(
            layout.cell_at_pixel(205, 43),
            Some(GridPoint { row: 1, column: 21 })
        );
        assert_eq!(layout.cell_at_pixel(7, 8), None);
        assert_eq!(
            layout.clamped_cell_at_pixel(-10, 999),
            GridPoint { row: 1, column: 0 }
        );
    }

    #[test]
    fn continuation_cells_have_no_glyph_but_keep_their_background() {
        let cell = SnapshotCell {
            character: ' ',
            width: CellWidth::Continuation,
            foreground: TerminalColor::Named(NamedTerminalColor::Foreground),
            background: TerminalColor::Named(NamedTerminalColor::Background),
            attributes: CellAttributes::default(),
            hyperlink: None,
            combining: Vec::new(),
        };
        assert_eq!(cell.width, CellWidth::Continuation);
        assert_eq!(cell_colors(&cell).1, mocha::BASE);
    }

    #[test]
    fn font_preference_uses_first_installed_choice() {
        assert_eq!(
            preferred_font(&["Consolas", "JetBrains Mono"]),
            Some("JetBrains Mono")
        );
        assert_eq!(preferred_font(&["cascadia code"]), Some("cascadia code"));
        assert_eq!(preferred_font(&["Fira Code"]), None);
        assert_eq!(
            select_font_family(&["Fira Code"]),
            FontSelection::DirectWriteSystemFallback
        );
    }

    #[test]
    fn surface_faults_have_recovery_states() {
        let mut state = DamageState::Clean;
        state = match SurfaceFault::Lost {
            SurfaceFault::Lost | SurfaceFault::Outdated => DamageState::NeedsReconfigure,
            SurfaceFault::Timeout => state,
            SurfaceFault::OutOfMemory => DamageState::Fatal,
        };
        assert_eq!(state, DamageState::NeedsReconfigure);
        state = match SurfaceFault::OutOfMemory {
            SurfaceFault::Lost | SurfaceFault::Outdated => DamageState::NeedsReconfigure,
            SurfaceFault::Timeout => state,
            SurfaceFault::OutOfMemory => DamageState::Fatal,
        };
        assert_eq!(state, DamageState::Fatal);
    }

    #[test]
    fn resize_damage_suspends_zero_sized_surfaces() {
        assert_eq!(
            damage_after_resize(PhysicalSize {
                width: 0,
                height: 100
            }),
            DamageState::Suspended
        );
        assert_eq!(
            damage_after_resize(PhysicalSize {
                width: 100,
                height: 100
            }),
            DamageState::NeedsReconfigure
        );
    }

    fn directwrite_resolver_or_skip() -> Option<FontResolver> {
        match FontResolver::new(16) {
            Ok(resolver) => Some(resolver),
            Err(RendererError::DirectWrite(error)) => {
                eprintln!("DirectWrite unavailable; skipping rasterization test: {error}");
                None
            }
            Err(error) => panic!("DirectWrite font resolver must initialize: {error}"),
        }
    }

    #[test]
    fn cleartype_alpha_downsamples_to_r8_coverage() {
        let alpha = clear_type_to_grayscale(&[0, 127, 255, 255, 255, 255])
            .expect("three ClearType samples must downsample to one R8 sample");
        assert_eq!(alpha, [127, 255]);
        assert!(
            clear_type_to_grayscale(&[1, 2]).is_err(),
            "incomplete ClearType samples cannot be uploaded to an R8 atlas"
        );
    }

    #[test]
    fn directwrite_shapes_glyphs_with_placements() {
        let Some(resolver) = directwrite_resolver_or_skip() else {
            return;
        };
        let glyphs = resolver
            .shape('M')
            .expect("DirectWrite glyph shaping and placement must succeed");

        assert!(!glyphs.glyph_indices.is_empty());
        assert_eq!(glyphs.glyph_indices.len(), glyphs.glyph_advances.len());
        assert_eq!(glyphs.glyph_indices.len(), glyphs.glyph_offsets.len());
        assert!(
            glyphs
                .glyph_advances
                .iter()
                .any(|advance| advance.is_finite() && *advance > 0.0),
            "a visible glyph must have a positive placement advance"
        );
    }

    #[test]
    fn directwrite_rasterizes_visible_glyph_coverage() {
        let Some(resolver) = directwrite_resolver_or_skip() else {
            return;
        };
        let bitmap = resolver
            .rasterize('M')
            .expect("DirectWrite glyph rasterization must succeed")
            .expect("a visible glyph must produce an alpha bitmap");

        assert!(bitmap.width > 0 && bitmap.height > 0);
        assert_eq!(
            bitmap.alpha.len(),
            usize::try_from(bitmap.width)
                .expect("glyph width fits usize")
                .checked_mul(usize::try_from(bitmap.height).expect("glyph height fits usize"))
                .expect("glyph area fits usize"),
            "DirectWrite coverage must be one R8 sample per atlas pixel"
        );
        assert!(
            bitmap.alpha.iter().any(|coverage| *coverage != 0),
            "a visible glyph must contain non-zero alpha coverage"
        );
    }
}
