//! Small helpers over Windows.UI.Composition (the visual layer WinUI uses).

use std::time::Duration;

use windows::core::{h, Interface, Result, HSTRING};
use windows::Foundation::Numerics::{Vector2, Vector3};
use windows::Foundation::{Size, TimeSpan};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorInterop};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
};
use windows::System::DispatcherQueueController;
use windows::UI::Composition::*;
use windows::UI::Color;

use crate::config::BarStyle;
use crate::gfx::Gfx;

pub fn v2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

pub fn v3(x: f32, y: f32, z: f32) -> Vector3 {
    Vector3 { X: x, Y: y, Z: z }
}

pub fn color(a: u8, r: u8, g: u8, b: u8) -> Color {
    Color { A: a, R: r, G: g, B: b }
}

/// Compositor + a graphics device that renders with our shared D2D device.
pub struct Comp {
    pub compositor: Compositor,
    pub device: CompositionGraphicsDevice,
    _queue: DispatcherQueueController,
}

impl Comp {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        unsafe {
            // Composition needs a DispatcherQueue on this (UI) thread; our message loop pumps it.
            let queue = CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?;
            let compositor = Compositor::new()?;
            let interop: ICompositorInterop = compositor.cast()?;
            let device = interop.CreateGraphicsDevice(&gfx.d2d)?;
            Ok(Self { compositor, device, _queue: queue })
        }
    }

    pub fn surface(&self, w: f32, h: f32) -> Result<CompositionDrawingSurface> {
        self.device.CreateDrawingSurface(
            Size { Width: w.max(1.0), Height: h.max(1.0) },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )
    }

    pub fn sprite_with_surface(&self, surface: &CompositionDrawingSurface) -> Result<SpriteVisual> {
        let sprite = self.compositor.CreateSpriteVisual()?;
        let brush = self.compositor.CreateSurfaceBrushWithSurface(surface)?;
        brush.SetStretch(CompositionStretch::Uniform)?;
        sprite.SetBrush(&brush)?;
        Ok(sprite)
    }

    pub fn sprite_with_color(&self, c: Color) -> Result<SpriteVisual> {
        let sprite = self.compositor.CreateSpriteVisual()?;
        sprite.SetBrush(&self.compositor.CreateColorBrushWithColor(c)?)?;
        Ok(sprite)
    }

    /// Implicit animations with a fast ease-out (Vector3 properties, and "Opacity" for fades).
    /// Every new target restarts from the current value, which behaves like exponential
    /// smoothing toward the cursor (the same approach as dash2dock's per-frame lerp) — smooth,
    /// never jumps, never lags far behind.
    pub fn implicit_ease(&self, props: &[&str], ms: u64) -> Result<ImplicitAnimationCollection> {
        let c = &self.compositor;
        let coll = c.CreateImplicitAnimationCollection()?;
        let ease = c.CreateCubicBezierEasingFunction(v2(0.2, 0.8), v2(0.25, 1.0))?;
        for p in props {
            let name = HSTRING::from(*p);
            let anim: CompositionAnimation = if *p == "Opacity" {
                let a = c.CreateScalarKeyFrameAnimation()?;
                a.InsertExpressionKeyFrameWithEasingFunction(1.0, h!("this.FinalValue"), &ease)?;
                a.SetDuration(TimeSpan::from(Duration::from_millis(ms)))?;
                a.cast()?
            } else {
                let a = c.CreateVector3KeyFrameAnimation()?;
                a.InsertExpressionKeyFrameWithEasingFunction(1.0, h!("this.FinalValue"), &ease)?;
                a.SetDuration(TimeSpan::from(Duration::from_millis(ms)))?;
                a.cast()?
            };
            anim.SetTarget(&name)?;
            coll.Insert(&name, &anim)?;
        }
        Ok(coll)
    }

    /// Win11-flyout-style entrance: fade in, grow from 96 %, rise 12 px (≈220 ms, decelerate).
    pub fn animate_in(&self, visual: &Visual, w: f32, h: f32, s: f32) -> Result<()> {
        let c = &self.compositor;
        let ease = c.CreateCubicBezierEasingFunction(v2(0.1, 0.9), v2(0.2, 1.0))?;
        let dur = TimeSpan::from(Duration::from_millis(220));
        visual.SetCenterPoint(v3(w / 2.0, h, 0.0))?;

        let fade = c.CreateScalarKeyFrameAnimation()?;
        fade.InsertKeyFrame(0.0, 0.0)?;
        fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ease)?;
        fade.SetDuration(dur)?;
        visual.StartAnimation(h!("Opacity"), &fade)?;

        let grow = c.CreateVector3KeyFrameAnimation()?;
        grow.InsertKeyFrame(0.0, v3(0.96, 0.96, 1.0))?;
        grow.InsertKeyFrameWithEasingFunction(1.0, v3(1.0, 1.0, 1.0), &ease)?;
        grow.SetDuration(dur)?;
        visual.StartAnimation(h!("Scale"), &grow)?;

        let rise = c.CreateVector3KeyFrameAnimation()?;
        rise.InsertKeyFrame(0.0, v3(0.0, 12.0 * s, 0.0))?;
        rise.InsertKeyFrameWithEasingFunction(1.0, v3(0.0, 0.0, 0.0), &ease)?;
        rise.SetDuration(dur)?;
        visual.StartAnimation(h!("Offset"), &rise)?;
        Ok(())
    }

    /// Quick fade-out (≈120 ms) before a popup is destroyed.
    pub fn animate_out(&self, visual: &Visual) -> Result<()> {
        let c = &self.compositor;
        let ease = c.CreateCubicBezierEasingFunction(v2(0.7, 0.0), v2(1.0, 0.5))?;
        let fade = c.CreateScalarKeyFrameAnimation()?;
        fade.InsertKeyFrameWithEasingFunction(1.0, 0.0, &ease)?;
        fade.SetDuration(TimeSpan::from(Duration::from_millis(120)))?;
        visual.StartAnimation(h!("Opacity"), &fade)?;
        let shrink = c.CreateVector3KeyFrameAnimation()?;
        shrink.InsertKeyFrameWithEasingFunction(1.0, v3(0.98, 0.98, 1.0), &ease)?;
        shrink.SetDuration(TimeSpan::from(Duration::from_millis(120)))?;
        visual.StartAnimation(h!("Scale"), &shrink)?;
        Ok(())
    }

    /// Soft shadow that follows the visual's own (icon) alpha.
    pub fn icon_shadow(&self, visual: &SpriteVisual, s: f32) -> Result<()> {
        let shadow = self.compositor.CreateDropShadow()?;
        shadow.SetSourcePolicy(CompositionDropShadowSourcePolicy::InheritFromVisualContent)?;
        shadow.SetBlurRadius(8.0 * s)?;
        shadow.SetOpacity(0.35)?;
        shadow.SetOffset(v3(0.0, 3.0 * s, 0.0))?;
        shadow.SetColor(color(255, 0, 0, 0))?;
        visual.SetShadow(&shadow)
    }

    /// Clip `visual` to a rounded rectangle that follows the visual's Size.
    pub fn round_clip(&self, visual: &Visual, radius: f32) -> Result<()> {
        let geom = self.compositor.CreateRoundedRectangleGeometry()?;
        geom.SetCornerRadius(v2(radius, radius))?;
        let follow = self.compositor.CreateExpressionAnimationWithExpression(h!("host.Size"))?;
        follow.SetReferenceParameter(h!("host"), visual)?;
        geom.StartAnimation(h!("Size"), &follow)?;
        visual.SetClip(&self.compositor.CreateGeometricClipWithGeometry(&geom)?)?;
        Ok(())
    }
}

/// Redraw a composition drawing surface with D2D. `f` draws in local pixel coordinates.
pub fn draw(surface: &CompositionDrawingSurface, f: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
    unsafe {
        let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
        let mut offset = POINT::default();
        let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
        dc.SetDpi(96.0, 96.0);
        dc.SetTransform(&windows::Foundation::Numerics::Matrix3x2::translation(
            offset.x as f32,
            offset.y as f32,
        ));
        dc.Clear(Some(&windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        f(&dc);
        drop(dc);
        interop.EndDraw()
    }
}

/// Let DWM feed the blurred desktop behind `hwnd` into a HostBackdropBrush.
pub fn enable_host_backdrop(hwnd: HWND) {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
    const DWMWA_USE_HOSTBACKDROPBRUSH: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(17);
    let on = BOOL(1);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            &on as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// How a glass surface looks: material style plus user transparency (0 = frosted, 1 = clear).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub style: BarStyle,
    pub transparency: f32,
}

/// The shared material, used by the taskbar, start menu and island so they all match.
///
/// ```text
/// root (unclipped)
///  ├─ shadow   soft drop shadow in the shape of the glass (optional)
///  ├─ body     clipped to a rounded rect
///  │   ├─ backdrop  DWM-blurred desktop (opacity = how frosted)
///  │   ├─ dim       black, stronger the brighter the desktop behind (keeps text readable)
///  │   ├─ tint      faint white wash
///  │   └─ noise     grain
///  └─ rim      specular edge + top sheen ("liquid glass" highlight)
/// ```
pub struct Glass {
    pub root: ContainerVisual,
    body: ContainerVisual,
    shadow: Option<SpriteVisual>,
    shadow_mask: Option<CompositionDrawingSurface>,
    backdrop: SpriteVisual,
    dim: SpriteVisual,
    tint: SpriteVisual,
    noise: SpriteVisual,
    rim: SpriteVisual,
    rim_surface: Option<CompositionDrawingSurface>,
    radius: f32,
    s: f32,
    size: (f32, f32),
}

impl Glass {
    pub fn new(comp: &Comp, look: Look, w: f32, h: f32, radius: f32, s: f32, shadow: bool) -> Result<Self> {
        let c = &comp.compositor;
        let root = c.CreateContainerVisual()?;
        let children = root.Children()?;

        let shadow_sprite = if shadow {
            let sprite = c.CreateSpriteVisual()?;
            children.InsertAtTop(&sprite)?;
            Some(sprite)
        } else {
            None
        };

        let body = c.CreateContainerVisual()?;
        children.InsertAtTop(&body)?;
        let body_children = body.Children()?;
        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        body_children.InsertAtTop(&backdrop)?;
        let dim = comp.sprite_with_color(color(255, 0, 0, 0))?;
        dim.SetOpacity(0.0)?;
        body_children.InsertAtTop(&dim)?;
        let tint = comp.sprite_with_color(color(0, 0, 0, 0))?;
        body_children.InsertAtTop(&tint)?;
        let noise = c.CreateSpriteVisual()?;
        body_children.InsertAtTop(&noise)?;
        comp.round_clip(&body.cast()?, radius)?;

        let rim = c.CreateSpriteVisual()?;
        children.InsertAtTop(&rim)?;

        let mut glass = Self {
            root,
            body,
            shadow: shadow_sprite,
            shadow_mask: None,
            backdrop,
            dim,
            tint,
            noise,
            rim,
            rim_surface: None,
            radius,
            s,
            size: (0.0, 0.0),
        };
        glass.set_size(comp, w, h)?;
        glass.set_look(look)?;
        Ok(glass)
    }

    /// Resize (redraws the rim, grain and shadow mask).
    pub fn set_size(&mut self, comp: &Comp, w: f32, h: f32) -> Result<()> {
        let (w, h) = (w.max(1.0).round(), h.max(1.0).round());
        if self.size == (w, h) {
            return Ok(());
        }
        self.size = (w, h);
        for v in [&self.backdrop, &self.dim, &self.tint, &self.noise, &self.rim] {
            v.SetSize(v2(w, h))?;
        }
        self.body.SetSize(v2(w, h))?;
        self.root.SetSize(v2(w, h))?;

        let noise_surface = comp.surface(w, h)?;
        draw_noise(&noise_surface, w, h)?;
        let nb = comp.compositor.CreateSurfaceBrushWithSurface(&noise_surface)?;
        nb.SetStretch(CompositionStretch::None)?;
        self.noise.SetBrush(&nb)?;

        let rim_surface = comp.surface(w, h)?;
        draw_rim(&rim_surface, w, h, self.radius, self.s)?;
        let rb = comp.compositor.CreateSurfaceBrushWithSurface(&rim_surface)?;
        rb.SetStretch(CompositionStretch::None)?;
        self.rim.SetBrush(&rb)?;
        self.rim_surface = Some(rim_surface);

        if let Some(sprite) = &self.shadow {
            let mask = comp.surface(w, h)?;
            let r = self.radius;
            draw(&mask, |dc| unsafe {
                use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
                use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
                if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }, None) {
                    let rect = D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: h };
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: r, radiusY: r }, &b);
                }
            })?;
            let shadow = comp.compositor.CreateDropShadow()?;
            shadow.SetBlurRadius(22.0 * self.s)?;
            shadow.SetOpacity(0.30)?;
            shadow.SetOffset(v3(0.0, 4.0 * self.s, 0.0))?;
            shadow.SetColor(color(255, 0, 0, 0))?;
            shadow.SetMask(&comp.compositor.CreateSurfaceBrushWithSurface(&mask)?)?;
            sprite.SetSize(v2(w, h))?;
            sprite.SetShadow(&shadow)?;
            self.shadow_mask = Some(mask);
        }
        Ok(())
    }

    /// Darken for a bright backdrop (see [`dim_for`]).
    pub fn set_dim(&self, amount: f32) -> Result<()> {
        self.dim.SetOpacity(amount.clamp(0.0, 1.0))
    }

    pub fn set_look(&self, look: Look) -> Result<()> {
        let m = Material::of(look);
        self.backdrop.SetIsVisible(m.backdrop)?;
        self.backdrop.SetOpacity(m.backdrop_opacity)?;
        self.tint.Brush()?.cast::<CompositionColorBrush>()?.SetColor(m.tint)?;
        self.noise.SetOpacity(m.grain)?;
        self.rim.SetOpacity(m.rim)?;
        Ok(())
    }
}

/// Perceived brightness (0..1) of a set of BGRA pixels: the 80th percentile, so a bright patch
/// (where white text would vanish) counts even when the rest is dark.
pub fn luminance(bgra: &[u8]) -> f32 {
    let mut v: Vec<f32> = bgra
        .chunks_exact(4)
        .map(|p| (0.0722 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.2126 * p[2] as f32) / 255.0)
        .collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[(v.len() * 4 / 5).min(v.len() - 1)]
}

/// Brightness of what the screen shows inside `r` (sampled at 8×8). Take it before our own
/// window covers the area.
pub fn screen_luminance(r: windows::Win32::Foundation::RECT) -> f32 {
    use windows::Win32::Graphics::Gdi::*;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return 0.0;
    }
    unsafe {
        let screen = GetDC(windows::Win32::Foundation::HWND::default());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, 8, 8);
        let old = SelectObject(mem, bmp);
        SetStretchBltMode(mem, HALFTONE);
        let _ = StretchBlt(mem, 0, 0, 8, 8, screen, r.left, r.top, w, h, SRCCOPY);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 8,
                biHeight: -8,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; 8 * 8 * 4];
        let got = GetDIBits(mem, bmp, 0, 8, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(windows::Win32::Foundation::HWND::default(), screen);
        if got == 0 {
            return 0.0;
        }
        luminance(&px)
    }
}

/// What the screen shows inside `r`, at full resolution: BGRA rows, top to bottom (our own
/// windows included, so it reads the glass as drawn).
pub fn screen_pixels(r: windows::Win32::Foundation::RECT) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::*;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(windows::Win32::Foundation::HWND::default());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let _ = BitBlt(mem, 0, 0, w, h, screen, r.left, r.top, SRCCOPY);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let got = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(windows::Win32::Foundation::HWND::default(), screen);
        (got != 0).then_some(px)
    }
}

/// Fade a colour brush to `to` (a quarter second, eased).
pub fn fade_brush(comp: &Comp, brush: &CompositionColorBrush, to: Color) -> Result<()> {
    let anim = comp.compositor.CreateColorKeyFrameAnimation()?;
    anim.InsertKeyFrame(1.0, to)?;
    anim.SetDuration(windows::Foundation::TimeSpan { Duration: 250 * 10_000 })?;
    brush.StartAnimation(&windows::core::HSTRING::from("Color"), &anim)
}

/// How much black to lay under the glass so white text stays readable over a backdrop this
/// bright (0 on dark backdrops, up to 0.6 on white). Mid-grey already needs some: white text
/// on grey is hard to read long before the background is white.
pub fn dim_for(lum: f32) -> f32 {
    ((lum - 0.25) / 0.5).clamp(0.0, 1.0) * 0.6
}

/// The parameters of the shared glass material for a look (so other surfaces, e.g. the
/// island, can build the same material from their own visuals).
pub struct Material {
    pub backdrop: bool,
    /// Less frost = more of the sharp desktop shows through the blur.
    pub backdrop_opacity: f32,
    pub tint: Color,
    pub grain: f32,
    pub rim: f32,
}

impl Material {
    pub fn of(look: Look) -> Self {
        let frost = (1.0 - look.transparency).clamp(0.0, 1.0);
        let (backdrop, tint, grain, rim) = match look.style {
            // Liquid glass: barely tinted, see-through, bright specular rim.
            // Surfaces that need a backing (start menu, island, cards) keep the glass in the
            // gradient style; only the bar itself goes borderless.
            BarStyle::Glass | BarStyle::Gradient => (true, color((8.0 + 46.0 * frost) as u8, 255, 255, 255), 0.25 * frost, 1.0),
            BarStyle::Acrylic => (true, color((60.0 + 100.0 * frost) as u8, 28, 28, 32), 1.0, 0.35),
            BarStyle::Blur => (true, color((10.0 + 40.0 * frost) as u8, 0, 0, 0), 0.0, 0.3),
            BarStyle::Transparent => (false, color(0, 0, 0, 0), 0.0, 0.6),
        };
        Self { backdrop, backdrop_opacity: 0.12 + 0.88 * frost, tint, grain, rim }
    }
}

/// Specular edge + top sheen + faint bottom shade: what makes it read as a glass object.
fn draw_rim(surface: &CompositionDrawingSurface, w: f32, h: f32, radius: f32, s: f32) -> Result<()> {
    use windows::Win32::Graphics::Direct2D::Common::*;
    use windows::Win32::Graphics::Direct2D::*;
    draw(surface, |dc| unsafe {
        let stop = |position: f32, a: f32, v: f32| D2D1_GRADIENT_STOP { position, color: D2D1_COLOR_F { r: v, g: v, b: v, a } };
        let gradient = |stops: &[D2D1_GRADIENT_STOP], start: (f32, f32), end: (f32, f32)| -> Option<ID2D1LinearGradientBrush> {
            let coll = dc
                .CreateGradientStopCollection(
                    stops,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_BUFFER_PRECISION_8BPC_UNORM,
                    D2D1_EXTEND_MODE_CLAMP,
                    D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
                )
                .ok()?;
            dc.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: D2D_POINT_2F { x: start.0, y: start.1 },
                    endPoint: D2D_POINT_2F { x: end.0, y: end.1 },
                },
                None,
                &coll,
            )
            .ok()
        };
        let shape = |inset: f32| D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F { left: inset, top: inset, right: w - inset, bottom: h - inset },
            radiusX: (radius - inset).max(0.0),
            radiusY: (radius - inset).max(0.0),
        };

        // Top sheen: light catching the upper curve of the glass.
        if let Some(b) = gradient(&[stop(0.0, 0.30, 1.0), stop(0.35, 0.06, 1.0), stop(0.55, 0.0, 1.0)], (0.0, 0.0), (0.0, h)) {
            dc.FillRoundedRectangle(&shape(0.0), &b);
        }
        // Bottom shade: the glass has thickness.
        if let Some(b) = gradient(&[stop(0.55, 0.0, 0.0), stop(1.0, 0.10, 0.0)], (0.0, 0.0), (0.0, h)) {
            dc.FillRoundedRectangle(&shape(0.0), &b);
        }
        // Inner edge shade (soft dark line just inside the rim) for depth.
        let inner = (2.5 * s).max(2.0);
        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.06 }, None) {
            dc.DrawRoundedRectangle(&shape(inner), &b, inner, None);
        }
        // Rim 1: thin, even white edge all round.
        let thin = (1.0 * s).max(1.0);
        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.28 }, None) {
            dc.DrawRoundedRectangle(&shape(thin / 2.0), &b, thin, None);
        }
        // Rim 2: specular highlight — strong at the top-left, fading, catching again
        // bottom-right (iOS 26 "liquid glass" edge lighting).
        let stroke = (1.6 * s).max(1.0);
        let stops = [stop(0.0, 0.95, 1.0), stop(0.22, 0.35, 1.0), stop(0.5, 0.0, 1.0), stop(0.8, 0.10, 1.0), stop(1.0, 0.55, 1.0)];
        if let Some(b) = gradient(&stops, (0.0, 0.0), (w.min(h * 3.0), h)) {
            dc.DrawRoundedRectangle(&shape(stroke / 2.0), &b, stroke, None);
        }
    })
}

/// Fill a surface with faint monochrome grain (the "material" texture of acrylic/glass).
fn draw_noise(surface: &CompositionDrawingSurface, w: f32, h: f32) -> Result<()> {
    use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U};
    use windows::Win32::Graphics::Direct2D::{D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    const N: u32 = 128;
    let mut seed: u32 = 0x9E37_79B9;
    let mut pixels = vec![0u8; (N * N * 4) as usize];
    for px in pixels.chunks_exact_mut(4) {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let a = (seed & 0x0F) as u8; // alpha 0..15 (≈ up to 6%)
        let v = if seed & 0x100 != 0 { a } else { 0 }; // premultiplied white or black grain
        px.copy_from_slice(&[v, v, v, a]);
    }
    draw(surface, |dc| unsafe {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let Ok(tile) = dc.CreateBitmap(D2D_SIZE_U { width: N, height: N }, Some(pixels.as_ptr() as *const _), N * 4, &props) else { return };
        let mut y = 0.0;
        while y < h {
            let mut x = 0.0;
            while x < w {
                let r = D2D_RECT_F { left: x, top: y, right: x + N as f32, bottom: y + N as f32 };
                dc.DrawBitmap(&tile, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
                x += N as f32;
            }
            y += N as f32;
        }
    })
}
