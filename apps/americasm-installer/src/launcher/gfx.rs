//! Direct2D + DirectWrite drawing layer for the AmericasM launcher.
//!
//! Everything is laid out in device-independent pixels (DIPs). The render target carries the
//! window DPI, so text and shapes are rasterized at the monitor's native resolution on every
//! scale factor. The font (`FONT_*` below) is loaded from memory, so the launcher looks
//! identical on every PC.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_BRUSH_PROPERTIES,
    D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_CAP_STYLE_ROUND,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_WRAP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_LINE_JOIN_ROUND,
    D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE,
    D2D1CreateFactory, ID2D1Bitmap, ID2D1BitmapBrush, ID2D1DeviceContext, ID2D1Factory,
    ID2D1HwndRenderTarget, ID2D1Layer, ID2D1PathGeometry, ID2D1RenderTarget, ID2D1SolidColorBrush,
    ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_HIT_TEST_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_CONTAINER_TYPE_WOFF2, DWRITE_UNICODE_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFactory5,
    IDWriteFontCollection, IDWriteFontFallback, IDWriteTextFormat, IDWriteTextFormat1,
    IDWriteTextLayout, IDWriteTextLayout1,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeMedianCut, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BOOL, HSTRING, Interface, PCWSTR, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

// The launcher's font, all in one place: the three weight files and their family name.
const FONT_REGULAR: &[u8] = include_bytes!("../../assets/launcher/Outfit-Regular.ttf");
const FONT_MEDIUM: &[u8] = include_bytes!("../../assets/launcher/Outfit-Medium.ttf");
const FONT_SEMIBOLD: &[u8] = include_bytes!("../../assets/launcher/Outfit-SemiBold.ttf");
const FONT_FAMILY: PCWSTR = w!("Outfit");
/// Country flags (a color font) for the server list's language flags. The flag emoji's regional
/// indicator letters fall back to it; every other character keeps the system's fallback.
const FONT_FLAGS: &[u8] = include_bytes!("../../assets/launcher/twemoji-country-flags.woff2");
/// The regional indicator letters a flag emoji is written with.
const FLAG_LETTERS: DWRITE_UNICODE_RANGE = DWRITE_UNICODE_RANGE {
    first: 0x1F1E6,
    last: 0x1F1FF,
};

/// Straight-alpha sRGB color.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct C {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub const fn hex(v: u32) -> C {
    C {
        r: ((v >> 16) & 0xFF) as f32 / 255.0,
        g: ((v >> 8) & 0xFF) as f32 / 255.0,
        b: (v & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
}

impl C {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: 1.0,
        }
    }

    /// Same color with alpha multiplied by `a`.
    pub fn a(self, a: f32) -> Self {
        Self {
            a: self.a * a.clamp(0.0, 1.0),
            ..self
        }
    }

    pub fn mix(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }

    /// Converts a Win32 `COLORREF` (`0x00BBGGRR`).
    pub fn from_colorref(v: u32) -> Self {
        Self {
            r: (v & 0xFF) as f32 / 255.0,
            g: ((v >> 8) & 0xFF) as f32 / 255.0,
            b: ((v >> 16) & 0xFF) as f32 / 255.0,
            a: 1.0,
        }
    }

    fn d2d(self, alpha: f32) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a * alpha,
        }
    }
}

/// Axis-aligned rectangle in DIPs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl R {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn cx(&self) -> f32 {
        self.x + self.w / 2.0
    }
    pub fn cy(&self) -> f32 {
        self.y + self.h / 2.0
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    pub fn inset(&self, dx: f32, dy: f32) -> Self {
        Self::new(
            self.x + dx,
            self.y + dy,
            (self.w - dx * 2.0).max(0.0),
            (self.h - dy * 2.0).max(0.0),
        )
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Weight {
    Regular,
    Medium,
    Semi,
}

impl Weight {
    fn dwrite(self) -> DWRITE_FONT_WEIGHT {
        DWRITE_FONT_WEIGHT(match self {
            Self::Regular => 400,
            Self::Medium => 500,
            Self::Semi => 600,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum VAlign {
    Top,
    Center,
}

/// Text appearance. Sizes are DIPs.
#[derive(Clone, Copy, Debug)]
pub struct T {
    pub size: f32,
    pub weight: Weight,
    pub mono: bool,
    pub align: Align,
    pub valign: VAlign,
    pub wrap: bool,
    pub ellipsis: bool,
    /// Extra spacing between characters in DIPs.
    pub tracking: f32,
    /// Line height multiplier for wrapped text (0 = font default).
    pub line: f32,
}

impl T {
    pub const fn new(size: f32, weight: Weight) -> Self {
        Self {
            size,
            weight,
            mono: false,
            align: Align::Left,
            valign: VAlign::Center,
            wrap: false,
            ellipsis: true,
            tracking: 0.0,
            line: 0.0,
        }
    }
    pub const fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
    pub const fn center(mut self) -> Self {
        self.align = Align::Center;
        self
    }
    pub const fn right(mut self) -> Self {
        self.align = Align::Right;
        self
    }
    pub const fn wrap(mut self, line: f32) -> Self {
        self.wrap = true;
        self.ellipsis = false;
        self.valign = VAlign::Top;
        self.line = line;
        self
    }
    pub const fn track(mut self, tracking: f32) -> Self {
        self.tracking = tracking;
        self
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct LayoutKey {
    text: String,
    size: u32,
    weight: Weight,
    mono: bool,
    align: Align,
    valign: VAlign,
    wrap: bool,
    ellipsis: bool,
    tracking: u32,
    line: u32,
    w: u32,
    h: u32,
}

struct CachedLayout {
    layout: IDWriteTextLayout,
    used: u64,
}

/// A decoded, device-independent image plus its per-target GPU copy.
pub struct Image {
    wic: IWICBitmap,
    pub w: u32,
    pub h: u32,
    gpu: Option<ID2D1Bitmap>,
}

pub type ImageId = usize;

pub struct Gfx {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    wic: IWICImagingFactory,
    fonts: Option<IDWriteFontCollection>,
    /// Draws flag emoji with [`FONT_FLAGS`]; `None` leaves them to the system.
    flag_fallback: Option<IDWriteFontFallback>,
    mono_family: HSTRING,
    hwnd_rt: Option<ID2D1HwndRenderTarget>,
    rt: Option<ID2D1RenderTarget>,
    dc: Option<ID2D1DeviceContext>,
    brush: Option<ID2D1SolidColorBrush>,
    round: ID2D1StrokeStyle,
    formats: HashMap<(u32, Weight, bool), IDWriteTextFormat>,
    layouts: HashMap<LayoutKey, CachedLayout>,
    images: Vec<Image>,
    /// Tiled blue-ish noise that breaks up 8-bit banding in large dark fills.
    noise: Option<ImageId>,
    noise_brush: Option<ID2D1BitmapBrush>,
    frame: u64,
    /// Global opacity multiplier applied to every fill, stroke, text run and image.
    pub alpha: f32,
    pub dpi: f32,
}

impl Gfx {
    pub fn new() -> Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let round = d2d.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    ..Default::default()
                },
                None,
            )?;
            let fonts = load_ui_font(&dwrite).ok();
            let flag_fallback = load_flag_fallback(&dwrite).ok();
            let mono_family = if system_has_family(&dwrite, "Cascadia Mono") {
                HSTRING::from("Cascadia Mono")
            } else {
                HSTRING::from("Consolas")
            };
            Ok(Self {
                d2d,
                dwrite,
                wic,
                fonts,
                flag_fallback,
                mono_family,
                hwnd_rt: None,
                rt: None,
                dc: None,
                brush: None,
                round,
                formats: HashMap::new(),
                layouts: HashMap::new(),
                images: Vec::new(),
                noise: None,
                noise_brush: None,
                frame: 0,
                alpha: 1.0,
                dpi: 96.0,
            })
        }
    }

    /// Creates (or keeps) the window render target at `size` physical pixels and `dpi`.
    pub fn ensure_hwnd_target(&mut self, hwnd: HWND, w: u32, h: u32, dpi: f32) -> Result<()> {
        unsafe {
            if let Some(rt) = &self.hwnd_rt {
                if (self.dpi - dpi).abs() > f32::EPSILON {
                    rt.SetDpi(dpi, dpi);
                    self.dpi = dpi;
                }
                let size = rt.GetPixelSize();
                if size.width != w || size.height != h {
                    rt.Resize(&D2D_SIZE_U {
                        width: w.max(1),
                        height: h.max(1),
                    })?;
                }
                return Ok(());
            }
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: dpi,
                dpiY: dpi,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let hprops = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: w.max(1),
                    height: h.max(1),
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = self.d2d.CreateHwndRenderTarget(&props, &hprops)?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            self.dpi = dpi;
            self.attach(rt.cast()?);
            self.hwnd_rt = Some(rt);
            Ok(())
        }
    }

    /// Renders into an offscreen WIC bitmap (tests and screenshots).
    #[cfg(test)]
    pub fn offscreen_target(&mut self, w: u32, h: u32, dpi: f32) -> Result<IWICBitmap> {
        unsafe {
            let bmp = self.wic.CreateBitmap(
                w,
                h,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode:
                        windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let rt = self.d2d.CreateWicBitmapRenderTarget(&bmp, &props)?;
            rt.SetTextAntialiasMode(
                windows::Win32::Graphics::Direct2D::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            );
            self.dpi = dpi;
            self.hwnd_rt = None;
            self.attach(rt);
            Ok(bmp)
        }
    }

    fn attach(&mut self, rt: ID2D1RenderTarget) {
        self.dc = rt.cast().ok();
        self.brush = None;
        self.noise_brush = None;
        for img in &mut self.images {
            img.gpu = None;
        }
        self.rt = Some(rt);
    }

    /// Drops the device-dependent resources after `D2DERR_RECREATE_TARGET`.
    pub fn discard_target(&mut self) {
        self.hwnd_rt = None;
        self.rt = None;
        self.dc = None;
        self.brush = None;
        self.noise_brush = None;
        for img in &mut self.images {
            img.gpu = None;
        }
    }

    pub fn begin(&mut self, clear: C) {
        self.frame += 1;
        self.alpha = 1.0;
        if let Some(rt) = &self.rt {
            unsafe {
                rt.BeginDraw();
                rt.SetTransform(&Matrix3x2::identity());
                rt.Clear(Some(&clear.d2d(1.0)));
            }
        }
    }

    /// Finishes the frame. `Err` means the target must be recreated.
    pub fn end(&mut self) -> Result<()> {
        let r = match &self.rt {
            Some(rt) => unsafe { rt.EndDraw(None, None) },
            None => Ok(()),
        };
        if self.layouts.len() > 900 {
            let keep_after = self.frame.saturating_sub(90);
            self.layouts.retain(|_, v| v.used >= keep_after);
        }
        r
    }

    fn brush(&mut self, c: C) -> Option<ID2D1SolidColorBrush> {
        let rt = self.rt.as_ref()?;
        let col = c.d2d(self.alpha);
        unsafe {
            if let Some(b) = &self.brush {
                b.SetColor(&col);
                return Some(b.clone());
            }
            let b = rt.CreateSolidColorBrush(&col, None).ok()?;
            self.brush = Some(b.clone());
            Some(b)
        }
    }

    pub fn push_clip(&self, r: R) {
        if let Some(rt) = &self.rt {
            unsafe { rt.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        }
    }

    pub fn pop_clip(&self) {
        if let Some(rt) = &self.rt {
            unsafe { rt.PopAxisAlignedClip() };
        }
    }

    /// Clips following drawing to a rounded rectangle until [`Gfx::pop_layer`].
    pub fn push_round_clip(&self, r: R, radius: f32) -> bool {
        let Some(rt) = &self.rt else { return false };
        unsafe {
            let Ok(geom) = self.d2d.CreateRoundedRectangleGeometry(&D2D1_ROUNDED_RECT {
                rect: r.d2d(),
                radiusX: radius,
                radiusY: radius,
            }) else {
                return false;
            };
            let Ok(mask) = geom.cast() else { return false };
            let params = D2D1_LAYER_PARAMETERS {
                contentBounds: D2D_RECT_F {
                    left: -1.0e6,
                    top: -1.0e6,
                    right: 1.0e6,
                    bottom: 1.0e6,
                },
                geometricMask: ManuallyDrop::new(Some(mask)),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: 1.0,
                opacityBrush: ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            rt.PushLayer(&params, None::<&ID2D1Layer>);
            let _ = ManuallyDrop::into_inner(params.geometricMask);
            let _ = ManuallyDrop::into_inner(params.opacityBrush);
        }
        true
    }

    pub fn pop_layer(&self) {
        if let Some(rt) = &self.rt {
            unsafe { rt.PopLayer() };
        }
    }

    pub fn fill(&mut self, r: R, c: C) {
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe { rt.FillRectangle(&r.d2d(), &b) };
        }
    }

    pub fn round(&mut self, r: R, radius: f32, c: C) {
        if c.a <= 0.0 {
            return;
        }
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: r.d2d(),
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                )
            };
        }
    }

    pub fn round_stroke(&mut self, r: R, radius: f32, c: C, width: f32) {
        if c.a <= 0.0 {
            return;
        }
        let half = width / 2.0;
        let rr = R::new(r.x + half, r.y + half, r.w - width, r.h - width);
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: rr.d2d(),
                        radiusX: (radius - half).max(0.0),
                        radiusY: (radius - half).max(0.0),
                    },
                    &b,
                    width,
                    None::<&ID2D1StrokeStyle>,
                )
            };
        }
    }

    /// Soft drop shadow approximated by stacked translucent rounded rectangles.
    pub fn shadow(&mut self, r: R, radius: f32, strength: f32, spread: f32) {
        let steps = 6;
        for i in 0..steps {
            let t = (i + 1) as f32 / steps as f32;
            let grow = spread * t;
            let rr = R::new(
                r.x - grow,
                r.y - grow + spread * 0.35,
                r.w + grow * 2.0,
                r.h + grow * 2.0,
            );
            self.round(
                rr,
                radius + grow,
                C::rgb(0, 0, 0).a(strength * (1.0 - t) * 0.35),
            );
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, radius: f32, c: C) {
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: Vector2 { x: cx, y: cy },
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                )
            };
        }
    }

    pub fn circle_stroke(&mut self, cx: f32, cy: f32, radius: f32, c: C, width: f32) {
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: Vector2 { x: cx, y: cy },
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                    width,
                    None::<&ID2D1StrokeStyle>,
                )
            };
        }
    }

    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: C, width: f32) {
        let round = self.round.clone();
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.DrawLine(
                    Vector2 { x: x0, y: y0 },
                    Vector2 { x: x1, y: y1 },
                    &b,
                    width,
                    &round,
                )
            };
        }
    }

    fn path(&self, pts: &[(f32, f32)], closed: bool) -> Option<ID2D1PathGeometry> {
        if pts.len() < 2 {
            return None;
        }
        unsafe {
            let geom = self.d2d.CreatePathGeometry().ok()?;
            let sink = geom.Open().ok()?;
            sink.BeginFigure(
                Vector2 {
                    x: pts[0].0,
                    y: pts[0].1,
                },
                D2D1_FIGURE_BEGIN_FILLED,
            );
            for p in &pts[1..] {
                sink.AddLine(Vector2 { x: p.0, y: p.1 });
            }
            sink.EndFigure(if closed {
                D2D1_FIGURE_END_CLOSED
            } else {
                D2D1_FIGURE_END_OPEN
            });
            sink.Close().ok()?;
            Some(geom)
        }
    }

    /// Stroked polyline with round caps and joins (icon drawing).
    pub fn polyline(&mut self, pts: &[(f32, f32)], c: C, width: f32, closed: bool) {
        let Some(geom) = self.path(pts, closed) else {
            return;
        };
        let round = self.round.clone();
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe { rt.DrawGeometry(&geom, &b, width, &round) };
        }
    }

    pub fn polygon(&mut self, pts: &[(f32, f32)], c: C) {
        let Some(geom) = self.path(pts, true) else {
            return;
        };
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.FillGeometry(
                    &geom,
                    &b,
                    None::<&windows::Win32::Graphics::Direct2D::ID2D1Brush>,
                )
            };
        }
    }

    fn format(&mut self, size: f32, weight: Weight, mono: bool) -> Option<IDWriteTextFormat> {
        let key = ((size * 100.0) as u32, weight, mono);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let fmt = if mono {
                self.dwrite.CreateTextFormat(
                    &self.mono_family,
                    None,
                    weight.dwrite(),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
            } else if let Some(coll) = &self.fonts {
                self.dwrite.CreateTextFormat(
                    FONT_FAMILY,
                    coll,
                    weight.dwrite(),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
            } else {
                self.dwrite.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    weight.dwrite(),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
            }
            .ok()?;
            if let Some(fallback) = &self.flag_fallback
                && let Ok(fmt1) = fmt.cast::<IDWriteTextFormat1>()
            {
                let _ = fmt1.SetFontFallback(fallback);
            }
            self.formats.insert(key, fmt.clone());
            Some(fmt)
        }
    }

    fn layout(&mut self, text: &str, t: &T, w: f32, h: f32) -> Option<IDWriteTextLayout> {
        let key = LayoutKey {
            text: text.to_owned(),
            size: (t.size * 100.0) as u32,
            weight: t.weight,
            mono: t.mono,
            align: t.align,
            valign: t.valign,
            wrap: t.wrap,
            ellipsis: t.ellipsis,
            tracking: (t.tracking * 100.0) as i32 as u32,
            line: (t.line * 100.0) as u32,
            w: (w * 4.0) as u32,
            h: (h * 4.0) as u32,
        };
        let frame = self.frame;
        if let Some(c) = self.layouts.get_mut(&key) {
            c.used = frame;
            return Some(c.layout.clone());
        }
        let fmt = self.format(t.size, t.weight, t.mono)?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout = self
                .dwrite
                .CreateTextLayout(&wide, &fmt, w.max(0.0), h.max(0.0))
                .ok()?;
            let _ = layout.SetTextAlignment(match t.align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let _ = layout.SetParagraphAlignment(match t.valign {
                VAlign::Top => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                VAlign::Center => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            });
            let _ = layout.SetWordWrapping(if t.wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });
            if t.ellipsis
                && let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&fmt)
            {
                let trim = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = layout.SetTrimming(&trim, &sign);
            }
            if t.line > 0.0 {
                let lh = t.size * t.line;
                let _ = layout.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, lh, lh * 0.8);
            }
            if t.tracking.abs() > f32::EPSILON
                && let Ok(l1) = layout.cast::<IDWriteTextLayout1>()
            {
                let _ = l1.SetCharacterSpacing(
                    0.0,
                    t.tracking,
                    0.0,
                    DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: wide.len() as u32,
                    },
                );
            }
            self.layouts.insert(
                key,
                CachedLayout {
                    layout: layout.clone(),
                    used: frame,
                },
            );
            Some(layout)
        }
    }

    /// Draws `text` inside `r` with style `t`.
    pub fn text(&mut self, text: &str, r: R, t: T, c: C) {
        if text.is_empty() || r.w <= 0.0 {
            return;
        }
        let Some(layout) = self.layout(text, &t, r.w, r.h.max(1.0)) else {
            return;
        };
        if let Some(b) = self.brush(c)
            && let Some(rt) = &self.rt
        {
            unsafe {
                rt.DrawTextLayout(
                    Vector2 { x: r.x, y: r.y },
                    &layout,
                    &b,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                )
            };
        }
    }

    /// Width and height of `text` laid out with `t` and at most `max_w` wide.
    pub fn measure(&mut self, text: &str, t: T, max_w: f32) -> (f32, f32) {
        if text.is_empty() {
            return (0.0, t.size * 1.2);
        }
        let mut tt = t;
        tt.align = Align::Left;
        tt.valign = VAlign::Top;
        let Some(layout) = self.layout(text, &tt, max_w, 10_000.0) else {
            return (0.0, 0.0);
        };
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            if layout.GetMetrics(&mut m).is_err() {
                return (0.0, 0.0);
            }
        }
        (m.widthIncludingTrailingWhitespace, m.height)
    }

    /// X offset of the caret before UTF-16 index `pos` in a single-line `text`.
    pub fn caret_x(&mut self, text: &str, t: T, pos: u32) -> f32 {
        if text.is_empty() || pos == 0 {
            return 0.0;
        }
        let mut tt = t;
        tt.align = Align::Left;
        tt.valign = VAlign::Top;
        tt.ellipsis = false;
        let Some(layout) = self.layout(text, &tt, 100_000.0, 1000.0) else {
            return 0.0;
        };
        let (mut x, mut y) = (0.0f32, 0.0f32);
        let mut m = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            let _ = layout.HitTestTextPosition(pos, false, &mut x, &mut y, &mut m);
        }
        x
    }

    /// UTF-16 index nearest to `x` in a single-line `text`.
    pub fn hit_index(&mut self, text: &str, t: T, x: f32) -> u32 {
        if text.is_empty() {
            return 0;
        }
        let mut tt = t;
        tt.align = Align::Left;
        tt.valign = VAlign::Top;
        tt.ellipsis = false;
        let Some(layout) = self.layout(text, &tt, 100_000.0, 1000.0) else {
            return 0;
        };
        let mut trailing = BOOL(0);
        let mut inside = BOOL(0);
        let mut m = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            let _ = layout.HitTestPoint(x, t.size / 2.0, &mut trailing, &mut inside, &mut m);
        }
        m.textPosition + u32::from(trailing.as_bool())
    }

    /// Decodes PNG/JPEG bytes. `max_px` (> 0) pre-scales large images with a Fant filter.
    pub fn load_image(&mut self, bytes: &[u8], max_px: u32) -> Option<ImageId> {
        unsafe {
            let stream = self.wic.CreateStream().ok()?;
            stream.InitializeFromMemory(bytes).ok()?;
            let dec = self
                .wic
                .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
                .ok()?;
            let frame = dec.GetFrame(0).ok()?;
            let (mut w, mut h) = (0u32, 0u32);
            frame.GetSize(&mut w, &mut h).ok()?;
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return None;
            }
            let conv = self.wic.CreateFormatConverter().ok()?;
            conv.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )
            .ok()?;
            let longest = w.max(h);
            let bmp = if max_px > 0 && longest > max_px {
                let f = max_px as f32 / longest as f32;
                let (nw, nh) = (
                    ((w as f32) * f).round().max(1.0) as u32,
                    ((h as f32) * f).round().max(1.0) as u32,
                );
                let scaler = self.wic.CreateBitmapScaler().ok()?;
                scaler
                    .Initialize(&conv, nw, nh, WICBitmapInterpolationModeFant)
                    .ok()?;
                w = nw;
                h = nh;
                self.wic
                    .CreateBitmapFromSource(&scaler, WICBitmapCacheOnLoad)
                    .ok()?
            } else {
                self.wic
                    .CreateBitmapFromSource(&conv, WICBitmapCacheOnLoad)
                    .ok()?
            };
            self.images.push(Image {
                wic: bmp,
                w,
                h,
                gpu: None,
            });
            Some(self.images.len() - 1)
        }
    }

    pub fn image_size(&self, id: ImageId) -> Option<(u32, u32)> {
        self.images.get(id).map(|i| (i.w, i.h))
    }

    /// Overlays a faint, pixel-sized noise tile on `r` so wide dark gradients
    /// don't show visible 8-bit bands (ordered dithering by hand).
    pub fn dither(&mut self, r: R, strength: f32) {
        if self.noise.is_none() {
            const N: u32 = 128;
            let mut px = vec![0u8; (N * N * 4) as usize];
            let mut s: u32 = 0x9E37_79B9;
            for p in px.chunks_exact_mut(4) {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                // Triangular distribution in 0..=4 premultiplied white.
                let a = ((s & 0xFF) % 3 + ((s >> 8) & 0xFF) % 3) as u8;
                p.copy_from_slice(&[a, a, a, a]);
            }
            let bmp = unsafe {
                self.wic
                    .CreateBitmapFromMemory(N, N, &GUID_WICPixelFormat32bppPBGRA, N * 4, &px)
            };
            if let Ok(wic) = bmp {
                self.images.push(Image {
                    wic,
                    w: N,
                    h: N,
                    gpu: None,
                });
                self.noise = Some(self.images.len() - 1);
            }
        }
        let Some(id) = self.noise else { return };
        if self.noise_brush.is_none() {
            let Some(bmp) = self.gpu_bitmap(id) else {
                return;
            };
            let Some(rt) = &self.rt else { return };
            self.noise_brush = unsafe {
                rt.CreateBitmapBrush(
                    &bmp,
                    Some(&D2D1_BITMAP_BRUSH_PROPERTIES {
                        extendModeX: D2D1_EXTEND_MODE_WRAP,
                        extendModeY: D2D1_EXTEND_MODE_WRAP,
                        interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    }),
                    None,
                )
                .ok()
            };
        }
        let (Some(rt), Some(brush)) = (&self.rt, &self.noise_brush) else {
            return;
        };
        unsafe {
            // One noise texel per physical pixel at any DPI.
            let k = 96.0 / self.dpi.max(1.0);
            brush.SetTransform(&Matrix3x2 {
                m11: k,
                m12: 0.0,
                m21: 0.0,
                m22: k,
                m31: 0.0,
                m32: 0.0,
            });
            brush.SetOpacity(strength * self.alpha);
            rt.FillRectangle(&r.d2d(), brush);
        }
    }

    fn gpu_bitmap(&mut self, id: ImageId) -> Option<ID2D1Bitmap> {
        let rt = self.rt.as_ref()?;
        let img = self.images.get_mut(id)?;
        if img.gpu.is_none() {
            img.gpu = unsafe { rt.CreateBitmapFromWicBitmap(&img.wic, None).ok() };
        }
        img.gpu.clone()
    }

    /// Draws image `id` scaled to cover `dst` (cropping the overflow), anchored by `ax`/`ay`
    /// in 0..1, and zoomed by `zoom` (1 = exact cover).
    pub fn image_cover(&mut self, id: ImageId, dst: R, ax: f32, ay: f32, zoom: f32, opacity: f32) {
        let Some((iw, ih)) = self.image_size(id) else {
            return;
        };
        let Some(bmp) = self.gpu_bitmap(id) else {
            return;
        };
        let (iw, ih) = (iw as f32, ih as f32);
        let scale = (dst.w / iw).max(dst.h / ih) * zoom.max(1.0);
        let sw = dst.w / scale;
        let sh = dst.h / scale;
        let sx = (iw - sw) * ax.clamp(0.0, 1.0);
        let sy = (ih - sh) * ay.clamp(0.0, 1.0);
        self.draw_bitmap(&bmp, dst, R::new(sx, sy, sw, sh), opacity);
    }

    fn draw_bitmap(&self, bmp: &ID2D1Bitmap, dst: R, src: R, opacity: f32) {
        // Source rectangles are in DIPs of the bitmap (96 DPI = pixels for WIC bitmaps).
        let op = opacity * self.alpha;
        unsafe {
            if let Some(dc) = &self.dc {
                dc.DrawBitmap(
                    bmp,
                    Some(&dst.d2d()),
                    op,
                    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                    Some(&src.d2d()),
                    None,
                );
            } else if let Some(rt) = &self.rt {
                rt.DrawBitmap(
                    bmp,
                    Some(&dst.d2d()),
                    op,
                    windows::Win32::Graphics::Direct2D::D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    Some(&src.d2d()),
                );
            }
        }
    }

    /// Encodes an offscreen target bitmap as PNG.
    #[cfg(test)]
    pub fn save_png(&self, bmp: &IWICBitmap, path: &std::path::Path) -> Result<()> {
        use windows::Win32::Graphics::Imaging::{GUID_ContainerFormatPng, WICBitmapEncoderNoCache};
        unsafe {
            let stream = self.wic.CreateStream()?;
            stream.InitializeFromFilename(
                &HSTRING::from(path.as_os_str()),
                windows::Win32::Foundation::GENERIC_WRITE.0,
            )?;
            let enc = self
                .wic
                .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(windows::core::Error::empty)?;
            frame.Initialize(None)?;
            frame.WriteSource(bmp, std::ptr::null())?;
            frame.Commit()?;
            enc.Commit()
        }
    }
}

fn load_ui_font(dwrite: &IDWriteFactory) -> Result<IDWriteFontCollection> {
    unsafe {
        let f5: IDWriteFactory5 = dwrite.cast()?;
        let loader = f5.CreateInMemoryFontFileLoader()?;
        f5.RegisterFontFileLoader(&loader)?;
        let builder = f5.CreateFontSetBuilder()?;
        for data in [FONT_REGULAR, FONT_MEDIUM, FONT_SEMIBOLD] {
            let file = loader.CreateInMemoryFontFileReference(
                &f5,
                data.as_ptr().cast(),
                data.len() as u32,
                None::<&windows::core::IUnknown>,
            )?;
            builder.AddFontFile(&file)?;
        }
        let set = builder.CreateFontSet()?;
        let coll = f5.CreateFontCollectionFromFontSet(&set)?;
        coll.cast()
    }
}

/// The system's font fallback with flag emoji drawn from [`FONT_FLAGS`] first.
fn load_flag_fallback(dwrite: &IDWriteFactory) -> Result<IDWriteFontFallback> {
    unsafe {
        let f5: IDWriteFactory5 = dwrite.cast()?;
        let stream = f5.UnpackFontFile(
            DWRITE_CONTAINER_TYPE_WOFF2,
            FONT_FLAGS.as_ptr().cast(),
            FONT_FLAGS.len() as u32,
        )?;
        let size = stream.GetFileSize()?;
        let mut start: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut context: *mut std::ffi::c_void = std::ptr::null_mut();
        stream.ReadFileFragment(&mut start, 0, size, &mut context)?;
        // SAFETY: the stream gave `size` readable bytes at `start` until the release below.
        let unpacked = std::slice::from_raw_parts(start.cast::<u8>(), size as usize).to_vec();
        stream.ReleaseFileFragment(context);

        let loader = f5.CreateInMemoryFontFileLoader()?;
        f5.RegisterFontFileLoader(&loader)?;
        // Without an owner the loader keeps its own copy of the bytes.
        let file = loader.CreateInMemoryFontFileReference(
            &f5,
            unpacked.as_ptr().cast(),
            unpacked.len() as u32,
            None::<&windows::core::IUnknown>,
        )?;
        let builder = f5.CreateFontSetBuilder()?;
        builder.AddFontFile(&file)?;
        let coll = f5.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?;
        // The family as the font names itself.
        let names = coll.GetFontFamily(0)?.GetFamilyNames()?;
        let mut family = vec![0u16; names.GetStringLength(0)? as usize + 1];
        names.GetString(0, &mut family)?;

        let fallback = f5.CreateFontFallbackBuilder()?;
        fallback.AddMapping(
            &[FLAG_LETTERS],
            &[family.as_ptr()],
            &coll,
            PCWSTR::null(),
            PCWSTR::null(),
            1.0,
        )?;
        fallback.AddMappings(&f5.GetSystemFontFallback()?)?;
        fallback.CreateFontFallback()
    }
}

fn system_has_family(dwrite: &IDWriteFactory, name: &str) -> bool {
    unsafe {
        let mut coll = None;
        if dwrite.GetSystemFontCollection(&mut coll, false).is_err() {
            return false;
        }
        let Some(coll) = coll else { return false };
        let mut index = 0u32;
        let mut exists = BOOL(0);
        coll.FindFamilyName(&HSTRING::from(name), &mut index, &mut exists)
            .is_ok()
            && exists.as_bool()
    }
}
