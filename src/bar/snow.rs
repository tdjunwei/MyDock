//! Christmas: snow drifting through the menu bar and a little way below it.
//!
//! A click-through window over each menu bar (and a band below it) holds the flakes. They come
//! in three depths: far ones small, crisp and slow, near ones large, soft and quicker, and a
//! few six-armed crystals turning slowly. All of them fall at a slant with the wind, sway, and
//! fade out below the bar. Each flake is a composition sprite with looping key-frame
//! animations, so the compositor plays it all: the UI thread does nothing while it snows.

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Foundation::Numerics::Vector3;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::comp::{self, v2, v3, Comp};

const CLASS: PCWSTR = w!("MyDock.Snow");
/// How far below the menu bar the snow falls before it is gone (points).
const BELOW: f32 = 64.0;

pub struct Snow {
    pub hwnd: HWND,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
}

impl Drop for Snow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Windows' "Show animations" is off (Reduce motion): no snow then.
pub fn motion_reduced() -> bool {
    let mut on = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut BOOL as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    !on.as_bool()
}

fn register() {
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_PAINT => {
                let _ = ValidateRect(hwnd, None);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    unsafe {
        let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance.into(), lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&wc);
    }
}

/// A small pseudo-random sequence (no crate needed).
pub struct Rng(pub u32);
impl Rng {
    pub fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 % 10_000) as f32 / 10_000.0
    }
}

/// A soft snowflake: a bright core melting into a glow (`px` square).
pub fn soft_flake(comp: &Comp, px: f32) -> Option<CompositionDrawingSurface> {
    let surface = comp.surface(px, px).ok()?;
    comp::draw(&surface, |dc| unsafe {
        let rt: &ID2D1RenderTarget = dc;
        let white = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
        let stops = [
            D2D1_GRADIENT_STOP { position: 0.0, color: white(1.0) },
            D2D1_GRADIENT_STOP { position: 0.38, color: white(0.92) },
            D2D1_GRADIENT_STOP { position: 0.7, color: white(0.35) },
            D2D1_GRADIENT_STOP { position: 1.0, color: white(0.0) },
        ];
        let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else { return };
        let c = D2D_POINT_2F { x: px / 2.0, y: px / 2.0 };
        let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES { center: c, gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 }, radiusX: px / 2.0, radiusY: px / 2.0 };
        if let Ok(b) = rt.CreateRadialGradientBrush(&props, None, &coll) {
            dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: px / 2.0, radiusY: px / 2.0 }, &b);
        }
    })
    .ok()?;
    Some(surface)
}

/// A six-armed ice crystal with little side branches (`px` square).
fn crystal(comp: &Comp, px: f32) -> Option<CompositionDrawingSurface> {
    let surface = comp.surface(px, px).ok()?;
    comp::draw(&surface, |dc| unsafe {
        let Ok(factory) = dc.GetFactory() else { return };
        let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() };
        let round = factory.CreateStrokeStyle(&props, None).ok();
        let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None) else { return };
        let (cx, cy, r) = (px / 2.0, px / 2.0, px * 0.44);
        let stroke = px * 0.07;
        let p = |a: f32, d: f32| D2D_POINT_2F { x: cx + d * a.cos(), y: cy + d * a.sin() };
        for k in 0..6 {
            let a = k as f32 * std::f32::consts::PI / 3.0;
            dc.DrawLine(p(a, 0.0), p(a, r), &b, stroke, round.as_ref());
            // Two little branches on each arm.
            for (at, len) in [(0.55, 0.28), (0.78, 0.18)] {
                let base = p(a, r * at);
                for side in [-1.0f32, 1.0] {
                    let b2 = a + side * 0.75;
                    let tip = D2D_POINT_2F { x: base.x + r * len * b2.cos(), y: base.y + r * len * b2.sin() };
                    dc.DrawLine(base, tip, &b, stroke * 0.8, round.as_ref());
                }
            }
        }
    })
    .ok()?;
    Some(surface)
}

impl Snow {
    /// Snow over the menu bar at `bar` (screen pixels), DPI scale `s`.
    pub fn new(comp: &Comp, bar: RECT, s: f32) -> Option<Self> {
        register();
        let below = (BELOW * s).round() as i32;
        let (w, h) = (bar.right - bar.left, bar.bottom - bar.top + below);
        unsafe {
            let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).ok()?;
            // Layered + transparent: clicks go through to whatever is under the falling snow.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("MyDock Snow"),
                WS_POPUP,
                bar.left,
                bar.top,
                w,
                h,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )
            .ok()?;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let built = (|| -> Result<(DesktopWindowTarget, ContainerVisual)> {
                let c = &comp.compositor;
                let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
                let root = c.CreateContainerVisual()?;
                target.SetRoot(&root)?;
                let children = root.Children()?;
                let soft = soft_flake(comp, (24.0 * s).round()).ok_or_else(windows::core::Error::empty)?;
                let star = crystal(comp, (28.0 * s).round()).ok_or_else(windows::core::Error::empty)?;
                let soft_brush = c.CreateSurfaceBrushWithSurface(&soft)?;
                let star_brush = c.CreateSurfaceBrushWithSurface(&star)?;
                let linear = c.CreateLinearEasingFunction()?;
                let mut rng = Rng(0x9E37_79B9 ^ (w as u32).wrapping_mul(2654435761));
                let (wf, hf) = (w as f32, h as f32);
                let bar_h = (bar.bottom - bar.top) as f32;
                let count = ((wf / (17.0 * s)) as usize).clamp(16, 220);
                for _ in 0..count {
                    // Depth: 0 far .. 1 near.
                    let depth = rng.next().powf(1.6);
                    let is_crystal = depth > 0.45 && rng.next() < 0.18;
                    let size = if is_crystal { (7.0 + depth * 6.0) * s } else { (2.2 + depth * 6.5) * s };
                    let flake = c.CreateSpriteVisual()?;
                    flake.SetBrush(if is_crystal { &star_brush } else { &soft_brush })?;
                    flake.SetSize(v2(size, size))?;
                    flake.SetCenterPoint(v3(size / 2.0, size / 2.0, 0.0))?;
                    // Falling at a slant with the wind, swaying; near flakes faster, further.
                    let x0 = rng.next() * (wf + 80.0 * s) - 80.0 * s;
                    let wind = (24.0 + 40.0 * depth) * s;
                    let sway = (2.0 + rng.next() * 5.0 + depth * 4.0) * s;
                    let phase = rng.next() * std::f32::consts::TAU;
                    let fall = c.CreateVector3KeyFrameAnimation()?;
                    const STEPS: usize = 12;
                    for k in 0..=STEPS {
                        let t = k as f32 / STEPS as f32;
                        let p = Vector3 { X: x0 + wind * t + sway * (phase + t * 1.6 * std::f32::consts::TAU).sin(), Y: -size + t * (hf + size), Z: 0.0 };
                        fall.InsertKeyFrameWithEasingFunction(t, p, &linear)?;
                    }
                    let secs = (9.0 - 4.5 * depth) * (0.85 + rng.next() * 0.3);
                    let span = windows::Foundation::TimeSpan::from(std::time::Duration::from_secs_f32(secs));
                    let delay = windows::Foundation::TimeSpan::from(std::time::Duration::from_secs_f32(rng.next() * secs));
                    fall.SetDuration(span)?;
                    fall.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                    fall.SetDelayTime(delay)?;
                    fall.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay)?;
                    // Bright through the bar, fading away in the band below it.
                    let peak = if is_crystal { 0.85 } else { 0.55 + 0.4 * (1.0 - depth * 0.5) };
                    let gone = (bar_h / hf).clamp(0.2, 0.7);
                    let fade = c.CreateScalarKeyFrameAnimation()?;
                    for (t, v) in [(0.0, 0.0), (0.08, peak), (gone, peak), (gone + (1.0 - gone) * 0.55, peak * 0.35), (1.0, 0.0)] {
                        fade.InsertKeyFrameWithEasingFunction(t, v, &linear)?;
                    }
                    fade.SetDuration(span)?;
                    fade.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                    fade.SetDelayTime(delay)?;
                    fade.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay)?;
                    flake.SetOffset(v3(x0, -size, 0.0))?;
                    flake.SetOpacity(0.0)?;
                    children.InsertAtTop(&flake)?;
                    flake.StartAnimation(windows::core::h!("Offset"), &fall)?;
                    flake.StartAnimation(windows::core::h!("Opacity"), &fade)?;
                    if is_crystal {
                        // Crystals turn slowly as they fall.
                        let spin = c.CreateScalarKeyFrameAnimation()?;
                        let turn = if rng.next() < 0.5 { 360.0 } else { -360.0 };
                        spin.InsertKeyFrameWithEasingFunction(0.0, 0.0, &linear)?;
                        spin.InsertKeyFrameWithEasingFunction(1.0, turn, &linear)?;
                        spin.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_secs_f32(6.0 + rng.next() * 6.0)))?;
                        spin.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                        flake.StartAnimation(windows::core::h!("RotationAngleInDegrees"), &spin)?;
                    }
                }
                Ok((target, root))
            })();
            match built {
                Ok((target, root)) => {
                    let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                    Some(Snow { hwnd, _target: target, _root: root })
                }
                Err(e) => {
                    crate::util::log!("snow failed: {e}");
                    let _ = DestroyWindow(hwnd);
                    None
                }
            }
        }
    }
}
