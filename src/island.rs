//! Dynamic Island: an iPhone-style black capsule at the top center of the primary screen.
//!
//! * Media (any app that reports to Windows' media controls — Spotify, NetEase, browsers…):
//!   compact capsule with the artwork on the left and live level bars on the right (tinted with
//!   the artwork's color, driven by the real output level). Hover morphs it into a card with a
//!   color wash from the artwork, title/artist, a seekable progress bar and play controls;
//!   clicking the artwork/title brings the player to the front.
//! * Volume: changing the volume morphs it into a level capsule for ~1.6 s.
//! * Pops out when playback starts, shrinks away when nothing plays; hidden for fullscreen apps.
//!
//! The capsule is a composition shape (anti-aliased vector) whose size and corner radius are
//! driven by spring animations on a property set; every layer (content clip, shadow, content
//! anchors) follows that property set through expressions, so the morph runs entirely on the
//! compositor. Timers only run for the level bars (while playing and shown) and the progress
//! text (once a second, while expanded).

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{h, implement, w, Interface, Result, HSTRING, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl, IAudioMeterInformation,
};
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, CLSCTX_INPROC_SERVER};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::comp::{self, color, v2, v3, Comp, Look};
use crate::gfx::Gfx;
use crate::media::{Cmd, MediaInfo, MediaWorker, ART_PX, GLOW_PX};
use crate::util::log;

const CLASS: PCWSTR = w!("MyDock.Island");
/// Posted (from any thread) when media or volume changed.
const WM_ISLAND_MEDIA: u32 = WM_APP + 40;
const WM_ISLAND_VOLUME: u32 = WM_APP + 41;
const WM_ISLAND_NOTICE: u32 = WM_APP + 42;
const TIMER_VOLUME_HIDE: usize = 2;
const TIMER_BARS: usize = 3;
const TIMER_TICK: usize = 4;
const TIMER_HIDE: usize = 5;
const TIMER_REGION: usize = 6;
const TIMER_NOTICE: usize = 7;
const TIMER_IDLE: usize = 8;
/// While hovered: check the cursor is still there (a WM_MOUSELEAVE can get lost while the
/// app is busy, which would leave the island stuck open).
const TIMER_HOVER: usize = 9;
/// The Siri-style light has finished: stop turning its colours.
const TIMER_GLOW: usize = 10;
/// How long the light shows when the island comes out or opens.
const GLOW_MS: u64 = 2200;
/// One turn of the light's colours round the capsule.
const GLOW_TURN_MS: u64 = 2400;
/// After the music pauses the island stays this long (to resume it), then tucks away.
const PAUSE_LINGER_MS: u32 = 6000;
/// How long a notification stays (hovering keeps it).
const NOTICE_MS: u32 = 6000;
const WM_MOUSELEAVE: u32 = 0x02A3;

// Shapes in DIPs: (width, height, corner radius).
const HIDDEN: (f32, f32, f32) = (96.0, 30.0, 15.0);
const COMPACT: (f32, f32, f32) = (204.0, 36.0, 18.0);
const EXPANDED: (f32, f32, f32) = (404.0, 192.0, 42.0);
const VOLUME: (f32, f32, f32) = (252.0, 40.0, 20.0);
const NOTICE: (f32, f32, f32) = (380.0, 76.0, 38.0);
const MARGIN: f32 = 28.0; // room for the shadow inside the window
/// Gap above the island; none when the menu bar is on (it sits in the bar like a notch).
fn top() -> f32 {
    if NOTCH.load(Ordering::Relaxed) {
        0.0
    } else {
        8.0
    }
}

/// The menu bar is on: the island hangs from the top edge, in the middle of the bar.
pub static NOTCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
// Level bars.
const BARS: usize = 5;
const BAR_W: f32 = 3.0;
const BAR_GAP: f32 = 2.5;
const BAR_H: f32 = 16.0;
const BARS_RIGHT: f32 = 14.0;
// Compact artwork.
const ART_SMALL: f32 = 24.0;

static ISLAND_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Hidden,
    Compact,
    Expanded,
    Volume,
    /// A system notification.
    Notice,
}

impl Mode {
    fn shape(self) -> (f32, f32, f32) {
        match self {
            Mode::Hidden => HIDDEN,
            Mode::Compact => COMPACT,
            Mode::Expanded => EXPANDED,
            Mode::Volume => VOLUME,
            Mode::Notice => NOTICE,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Prev,
    PlayPause,
    Next,
    Progress,
    Open,
    /// Open the built-in YouTube Music panel.
    Music,
    /// Open the app a notification came from.
    NoticeOpen,
    NoticeClose,
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback;

impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        unsafe {
            if let Some(d) = data.as_ref() {
                let level = (d.fMasterVolume * 100.0).round() as usize;
                let muted = d.bMuted.as_bool() as usize;
                post(WM_ISLAND_VOLUME, level | (muted << 16));
            }
        }
        Ok(())
    }
}

fn post(msg: u32, wp: usize) {
    let hwnd = HWND(ISLAND_HWND.load(Ordering::Relaxed) as *mut _);
    if !hwnd.0.is_null() {
        unsafe {
            let _ = PostMessageW(hwnd, msg, WPARAM(wp), LPARAM(0));
        }
    }
}

/// Layout of the expanded card (pill-local pixels).
struct Card {
    art: D2D_RECT_F,
    title: D2D_RECT_F,
    artist: D2D_RECT_F,
    track: D2D_RECT_F,
    times: D2D_RECT_F,
    buttons: [(D2D_RECT_F, Hit); 4],
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

fn card(s: f32) -> Card {
    let w = EXPANDED.0 * s;
    let pad = 20.0 * s;
    let art = 76.0 * s;
    let bars_w = (BARS as f32 * BAR_W + (BARS - 1) as f32 * BAR_GAP) * s;
    let tx = pad + art + 16.0 * s;
    let text_right = w - BARS_RIGHT * s - bars_w - 12.0 * s;
    let cy = 162.0 * s;
    let size = 44.0 * s;
    let button = |dx: f32, hit| (rect(w / 2.0 + dx - size / 2.0, cy - size / 2.0, w / 2.0 + dx + size / 2.0, cy + size / 2.0), hit);
    Card {
        art: rect(pad, pad, pad + art, pad + art),
        title: rect(tx, 30.0 * s, text_right, 54.0 * s),
        artist: rect(tx, 54.0 * s, text_right, 76.0 * s),
        track: rect(pad, 116.0 * s, w - pad, 120.0 * s),
        times: rect(pad, 124.0 * s, w - pad, 140.0 * s),
        buttons: [button(-76.0 * s, Hit::Prev), button(0.0, Hit::PlayPause), button(76.0 * s, Hit::Next), button(w / 2.0 - pad - size / 2.0, Hit::Music)],
    }
}

/// The notification card's close button (pill-local pixels).
fn notice_close(s: f32) -> D2D_RECT_F {
    let (w, h) = (NOTICE.0 * s, NOTICE.1 * s);
    let size = 26.0 * s;
    rect(w - 22.0 * s - size, (h - size) / 2.0, w - 22.0 * s, (h + size) / 2.0)
}

fn contains(r: &D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn clock(secs: f64) -> String {
    let t = secs.max(0.0) as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

pub struct Island {
    hwnd: HWND,
    s: f32,
    win_w: f32,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    backdrop: SpriteVisual,
    tint_brush: CompositionColorBrush,
    /// The current material and how much it is darkened for a bright backdrop.
    look: std::cell::Cell<Look>,
    dim: std::cell::Cell<f32>,
    rim: ShapeVisual,
    /// Siri-style light round the capsule's edge (shown in flashes, see `flash_glow`).
    edge_glow: ContainerVisual,
    edge_brush: CompositionLinearGradientBrush,
    glow_on: bool,
    /// "Size" (Vector2) and "Radius" (scalar) of the capsule, sprung between shapes.
    props: CompositionPropertySet,
    compact: ContainerVisual,
    art_small: SpriteVisual,
    bars_box: ContainerVisual,
    bar_brush: CompositionColorBrush,
    /// "E": how high the fallback waves dance; "Bass": drives the music glow.
    energy: CompositionPropertySet,
    level: f32,
    /// Per-bar "Level" (live spectrum band).
    bar_props: Vec<CompositionPropertySet>,
    glow_stops: Vec<(CompositionColorGradientStop, u8)>,
    spectrum: Arc<Mutex<crate::audio::Spectrum>>,
    ticks: u32,
    expanded: SpriteVisual,
    expanded_surface: Option<CompositionDrawingSurface>,
    volume_visual: SpriteVisual,
    volume_surface: Option<CompositionDrawingSurface>,
    notice_visual: SpriteVisual,
    notice_surface: Option<CompositionDrawingSurface>,
    notices: Option<crate::notify::Watcher>,
    notice: Option<crate::notify::Notice>,
    mode: Mode,
    shown: bool,
    /// Pill size the window region currently covers.
    region: (f32, f32),
    media: MediaInfo,
    worker: MediaWorker,
    volume: (usize, bool),
    _endpoint: Option<IAudioEndpointVolume>,
    _callback: Option<IAudioEndpointVolumeCallback>,
    meter: Option<IAudioMeterInformation>,
    hover: Option<Hit>,
    tracking: bool,
    /// When the music last stopped playing (it stays out a little while after).
    paused_at: Option<Instant>,
    /// Tucked away but listening: the window is only a thin invisible strip on the top edge,
    /// and the mouse touching it brings the island out.
    peeking: bool,
}

impl Island {
    pub fn new(comp: &Comp, hinstance: HINSTANCE, monitor: RECT, s: f32, look: Look, spectrum: Arc<Mutex<crate::audio::Spectrum>>, notifications: bool) -> Result<Self> {
        unsafe {
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance, lpszClassName: CLASS, ..Default::default() };
            RegisterClassW(&wc);
            let win_w = ((EXPANDED.0 + 2.0 * MARGIN) * s).round();
            let win_h = ((EXPANDED.1 + top() + MARGIN) * s).round();
            let left = monitor.left + ((monitor.right - monitor.left) as f32 - win_w) as i32 / 2;
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("MyDock Island"),
                WS_POPUP,
                left,
                monitor.top,
                win_w as i32,
                win_h as i32,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;
            ISLAND_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
            // Without this DWM fills the uncovered parts of the window region with black.
            comp::enable_host_backdrop(hwnd);

            let c = &comp.compositor;
            let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
            let root = c.CreateContainerVisual()?;
            root.SetSize(v2(win_w, win_h))?;
            root.SetOpacity(0.0)?;
            root.SetImplicitAnimations(&fade(comp, 180, 0)?)?;
            target.SetRoot(&root)?;

            let props = c.CreatePropertySet()?;
            props.InsertVector2(h!("Size"), v2(HIDDEN.0 * s, HIDDEN.1 * s))?;
            props.InsertScalar(h!("Radius"), HIDDEN.2 * s)?;
            props.InsertScalar(h!("W"), win_w)?;
            props.InsertScalar(h!("Top"), (top() * s).round())?;

            // Soft shadow in the capsule's shape. The mask is the capsule itself rendered live
            // into a visual surface, so the shadow follows the morph. (A LayerVisual shadow
            // turned the whole window region black.)
            let mask_shape = c.CreateSpriteShapeWithGeometry(&pill_geometry(comp, &props)?)?;
            mask_shape.SetFillBrush(&c.CreateColorBrushWithColor(color(255, 0, 0, 0))?)?;
            let mask_visual = c.CreateShapeVisual()?;
            mask_visual.SetSize(v2(win_w, win_h))?;
            mask_visual.Shapes()?.Append(&mask_shape)?;
            let mask_surface = c.CreateVisualSurface()?;
            mask_surface.SetSourceVisual(&mask_visual)?;
            mask_surface.SetSourceSize(v2(win_w, win_h))?;
            let shadow_sprite = c.CreateSpriteVisual()?;
            shadow_sprite.SetSize(v2(win_w, win_h))?;
            let shadow = c.CreateDropShadow()?;
            shadow.SetMask(&c.CreateSurfaceBrushWithSurface(&mask_surface)?)?;
            shadow.SetBlurRadius(24.0 * s)?;
            shadow.SetOpacity(0.38)?;
            shadow.SetOffset(v3(0.0, 6.0 * s, 0.0))?;
            shadow.SetColor(color(255, 0, 0, 0))?;
            shadow_sprite.SetShadow(&shadow)?;
            root.Children()?.InsertAtTop(&shadow_sprite)?;

            // Everything inside is clipped to the (animated) capsule.
            let inner = c.CreateContainerVisual()?;
            inner.SetSize(v2(win_w, win_h))?;
            inner.SetClip(&c.CreateGeometricClipWithGeometry(&pill_geometry(comp, &props)?)?)?;
            root.Children()?.InsertAtTop(&inner)?;

            // The dock's liquid-glass material, built from window-sized layers so the clip
            // above shapes it while it morphs: blurred desktop + tint.
            let backdrop = c.CreateSpriteVisual()?;
            backdrop.SetSize(v2(win_w, win_h))?;
            backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
            inner.Children()?.InsertAtTop(&backdrop)?;
            let tint_brush = c.CreateColorBrushWithColor(color(0, 0, 0, 0))?;
            let tint = c.CreateSpriteVisual()?;
            tint.SetSize(v2(win_w, win_h))?;
            tint.SetBrush(&tint_brush)?;
            inner.Children()?.InsertAtTop(&tint)?;

            // Music glow: a soft radial wash of the artwork colour that breathes with the bass.
            let glow_brush = c.CreateRadialGradientBrush()?;
            let mut glow_stops = Vec::new();
            for (offset, alpha) in [(0.0f32, 190u8), (0.55, 70), (1.0, 0)] {
                let stop = c.CreateColorGradientStopWithOffsetAndColor(offset, color(alpha, 255, 255, 255))?;
                glow_brush.ColorStops()?.Append(&stop)?;
                glow_stops.push((stop, alpha));
            }
            let glow = c.CreateSpriteVisual()?;
            glow.SetBrush(&glow_brush)?;
            follow(comp, &glow, "Size", "p.Size", &props)?;
            follow(comp, &glow, "Offset", "Vector3((p.W - p.Size.X) / 2, p.Top, 0)", &props)?;
            follow(comp, &glow, "CenterPoint", "Vector3(p.Size.X / 2, p.Size.Y / 2, 0)", &props)?;
            inner.Children()?.InsertAtTop(&glow)?;

            // Glass edge, as vector shapes on the same animated geometry: top sheen, an even
            // hairline, and a specular gradient rim (bright top-left, catching bottom-right).
            let rim = c.CreateShapeVisual()?;
            rim.SetSize(v2(win_w, win_h))?;
            let geom = pill_geometry(comp, &props)?;
            let gradient = |stops: &[(f32, u8)], start: (f32, f32), end: (f32, f32)| -> Result<CompositionLinearGradientBrush> {
                let b = c.CreateLinearGradientBrush()?;
                for (offset, alpha) in stops {
                    b.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(*offset, color(*alpha, 255, 255, 255))?)?;
                }
                b.SetStartPoint(v2(start.0, start.1))?;
                b.SetEndPoint(v2(end.0, end.1))?;
                Ok(b)
            };
            let sheen = c.CreateSpriteShapeWithGeometry(&geom)?;
            sheen.SetFillBrush(&gradient(&[(0.0, 70), (0.35, 14), (0.6, 0)], (0.0, 0.0), (0.0, 1.0))?)?;
            let hairline = c.CreateSpriteShapeWithGeometry(&geom)?;
            hairline.SetStrokeBrush(&c.CreateColorBrushWithColor(color(70, 255, 255, 255))?)?;
            hairline.SetStrokeThickness((1.0 * s).max(1.0))?;
            let specular = c.CreateSpriteShapeWithGeometry(&geom)?;
            specular.SetStrokeBrush(&gradient(&[(0.0, 240), (0.22, 90), (0.5, 0), (0.8, 26), (1.0, 140)], (0.0, 0.0), (1.0, 1.0))?)?;
            specular.SetStrokeThickness((1.6 * s).max(1.0))?;
            for shape in [&sheen, &hairline, &specular] {
                rim.Shapes()?.Append(shape)?;
            }

            let anchor_left = "Vector3((p.W - p.Size.X) / 2, p.Top, 0)";
            let expanded = c.CreateSpriteVisual()?;
            expanded.SetSize(v2(EXPANDED.0 * s, EXPANDED.1 * s))?;
            expanded.SetOpacity(0.0)?;
            expanded.SetImplicitAnimations(&fade(comp, 200, 70)?)?;
            follow(comp, &expanded, "Offset", anchor_left, &props)?;
            inner.Children()?.InsertAtTop(&expanded)?;

            let volume_visual = c.CreateSpriteVisual()?;
            volume_visual.SetSize(v2(VOLUME.0 * s, VOLUME.1 * s))?;
            volume_visual.SetOpacity(0.0)?;
            volume_visual.SetImplicitAnimations(&fade(comp, 160, 60)?)?;
            follow(comp, &volume_visual, "Offset", anchor_left, &props)?;
            inner.Children()?.InsertAtTop(&volume_visual)?;

            let notice_visual = c.CreateSpriteVisual()?;
            notice_visual.SetSize(v2(NOTICE.0 * s, NOTICE.1 * s))?;
            notice_visual.SetOpacity(0.0)?;
            notice_visual.SetImplicitAnimations(&fade(comp, 200, 80)?)?;
            follow(comp, &notice_visual, "Offset", anchor_left, &props)?;
            inner.Children()?.InsertAtTop(&notice_visual)?;

            let compact = c.CreateContainerVisual()?;
            compact.SetSize(v2(COMPACT.0 * s, COMPACT.1 * s))?;
            compact.SetOpacity(0.0)?;
            compact.SetImplicitAnimations(&fade(comp, 160, 40)?)?;
            follow(comp, &compact, "Offset", anchor_left, &props)?;
            inner.Children()?.InsertAtTop(&compact)?;
            let art_small = c.CreateSpriteVisual()?;
            let pad = ((COMPACT.1 - ART_SMALL) / 2.0 * s).round();
            art_small.SetOffset(v3(pad + 2.0 * s, pad, 0.0))?;
            art_small.SetSize(v2(ART_SMALL * s, ART_SMALL * s))?;
            compact.Children()?.InsertAtTop(&art_small)?;

            // Level bars stay pinned to the capsule's top-right corner in every media shape.
            let bars_w = (BARS as f32 * BAR_W + (BARS - 1) as f32 * BAR_GAP) * s;
            let bars_box = c.CreateContainerVisual()?;
            bars_box.SetSize(v2(bars_w, BAR_H * s))?;
            bars_box.SetOpacity(0.0)?;
            bars_box.SetImplicitAnimations(&fade(comp, 160, 40)?)?;
            let bars_expr = format!(
                "Vector3((p.W + p.Size.X) / 2 - {right}, p.Top + {top}, 0)",
                right = bars_w + BARS_RIGHT * s,
                top = (COMPACT.1 - BAR_H) / 2.0 * s
            );
            follow(comp, &bars_box, "Offset", &bars_expr, &props)?;
            inner.Children()?.InsertAtTop(&bars_box)?;
            let bar_brush = c.CreateColorBrushWithColor(color(255, 255, 255, 255))?;
            // The bars dance entirely on the compositor: each loops its own "Wave" keyframes,
            // and its height is an expression of that wave times the shared "E" (energy),
            // which we only update a few times a second from the output peak.
            let energy = c.CreatePropertySet()?;
            energy.InsertScalar(h!("E"), 0.0)?;
            energy.InsertScalar(h!("Bass"), 0.0)?;
            let glow_opacity = c.CreateExpressionAnimationWithExpression(h!("0.08 + 0.7 * e.Bass"))?;
            glow_opacity.SetReferenceParameter(h!("e"), &energy)?;
            glow.StartAnimation(h!("Opacity"), &glow_opacity)?;
            let glow_scale = c.CreateExpressionAnimationWithExpression(h!("Vector3(1 + 0.12 * e.Bass, 1 + 0.35 * e.Bass, 1)"))?;
            glow_scale.SetReferenceParameter(h!("e"), &energy)?;
            glow.StartAnimation(h!("Scale"), &glow_scale)?;
            const SHAPE: [f32; BARS] = [0.55, 0.85, 1.0, 0.8, 0.6];
            let mut bar_props = Vec::new();
            const WAVES: [[f32; 6]; BARS] = [
                [0.35, 0.9, 0.5, 1.0, 0.3, 0.7],
                [0.8, 0.4, 1.0, 0.55, 0.9, 0.35],
                [0.5, 1.0, 0.65, 0.3, 0.95, 0.6],
                [0.95, 0.45, 0.75, 1.0, 0.4, 0.85],
                [0.4, 0.75, 0.3, 0.9, 0.6, 1.0],
            ];
            for i in 0..BARS {
                let bar = c.CreateSpriteVisual()?;
                bar.SetBrush(&bar_brush)?;
                bar.SetSize(v2(BAR_W * s, BAR_H * s))?;
                bar.SetOffset(v3(i as f32 * (BAR_W + BAR_GAP) * s, 0.0, 0.0))?;
                bar.SetCenterPoint(v3(BAR_W * s / 2.0, BAR_H * s / 2.0, 0.0))?;
                comp.round_clip(&bar.cast()?, BAR_W * s / 2.0)?;
                let props_bar = bar.Properties()?;
                props_bar.InsertScalar(h!("Wave"), 0.5)?;
                let wave = c.CreateScalarKeyFrameAnimation()?;
                for (k, v) in WAVES[i].iter().enumerate() {
                    wave.InsertKeyFrame(k as f32 / WAVES[i].len() as f32, *v)?;
                }
                wave.InsertKeyFrame(1.0, WAVES[i][0])?;
                wave.SetDuration(TimeSpan::from(Duration::from_millis(1100 + 170 * i as u64)))?;
                wave.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                props_bar.StartAnimation(h!("Wave"), &wave)?;
                props_bar.InsertScalar(h!("Level"), 0.0)?;
                let height = c.CreateExpressionAnimationWithExpression(&HSTRING::from(format!(
                    "Vector3(1, 0.18 + 0.82 * Min(1, Max(w.Level, e.E * {} * w.Wave)), 1)",
                    SHAPE[i]
                )))?;
                height.SetReferenceParameter(h!("e"), &energy)?;
                height.SetReferenceParameter(h!("w"), &props_bar)?;
                bar.StartAnimation(h!("Scale"), &height)?;
                bars_box.Children()?.InsertAtTop(&bar)?;
                bar_props.push(props_bar);
            }

            // Siri-style light: bands of blue, violet, pink, orange and cyan running round the
            // capsule's edge. Layered strokes (wide and faint to thin and bright) make a soft
            // glow that spills a little over the glass. Hidden until a flash.
            let edge_glow = c.CreateContainerVisual()?;
            edge_glow.SetSize(v2(win_w, win_h))?;
            edge_glow.SetOpacity(0.0)?;
            let edge_brush = c.CreateLinearGradientBrush()?;
            for (offset, (r, g, b)) in [
                (0.0f32, (64u8, 140u8, 255u8)),
                (0.2, (150, 92, 255)),
                (0.4, (255, 84, 170)),
                (0.6, (255, 152, 64)),
                (0.8, (64, 220, 232)),
                (1.0, (64, 140, 255)),
            ] {
                edge_brush.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(offset, color(255, r, g, b))?)?;
            }
            for (width, alpha) in [(20.0f32, 0.14f32), (12.0, 0.26), (6.0, 0.5), (2.2, 1.0)] {
                let layer = c.CreateShapeVisual()?;
                layer.SetSize(v2(win_w, win_h))?;
                layer.SetOpacity(alpha)?;
                let stroke = c.CreateSpriteShapeWithGeometry(&pill_geometry(comp, &props)?)?;
                stroke.SetStrokeBrush(&edge_brush)?;
                stroke.SetStrokeThickness(width * s)?;
                layer.Shapes()?.Append(&stroke)?;
                edge_glow.Children()?.InsertAtTop(&layer)?;
            }
            root.Children()?.InsertAtTop(&edge_glow)?;

            root.Children()?.InsertAtTop(&rim)?;

            let mut island = Self {
                hwnd,
                s,
                win_w,
                _target: target,
                root,
                backdrop,
                tint_brush,
                look: std::cell::Cell::new(look),
                dim: std::cell::Cell::new(0.0),
                rim,
                edge_glow,
                edge_brush,
                glow_on: true,
                props,
                compact,
                art_small,
                bars_box,
                bar_brush,
                energy,
                level: 0.0,
                bar_props,
                glow_stops,
                spectrum,
                ticks: 0,
                expanded,
                expanded_surface: None,
                volume_visual,
                volume_surface: None,
                notice_visual,
                notice_surface: None,
                notices: notifications.then(|| crate::notify::Watcher::start(|| post(WM_ISLAND_NOTICE, 0))),
                notice: None,
                mode: Mode::Hidden,
                shown: false,
                region: (0.0, 0.0),
                media: MediaInfo::default(),
                worker: MediaWorker::start(|| post(WM_ISLAND_MEDIA, 0)),
                volume: (0, false),
                _endpoint: None,
                _callback: None,
                meter: None,
                hover: None,
                tracking: false,
                paused_at: None,
                peeking: false,
            };
            island.watch_audio();
            island.set_look(look);
            island.peek();
            Ok(island)
        }
    }

    /// Turn the Siri-style light on or off (a flash shows what it looks like).
    pub fn set_glow(&mut self, comp: &Comp, on: bool) {
        self.glow_on = on;
        if on && self.shown {
            self.flash_glow(comp, GLOW_MS);
        } else if !on {
            self.stop_glow();
        }
    }

    /// Light up the edge for `ms`: it fades in, breathes while its colours run round the
    /// capsule, and fades out. Only animates while it shows.
    fn flash_glow(&self, comp: &Comp, ms: u64) {
        if !self.glow_on {
            return;
        }
        let ms = ms.max(1200);
        let run = || -> Result<()> {
            let c = &comp.compositor;
            // The gradient's axis turns round the middle: the colours run along the edge.
            let start = c.CreateVector2KeyFrameAnimation()?;
            let end = c.CreateVector2KeyFrameAnimation()?;
            const STEPS: usize = 16;
            for k in 0..=STEPS {
                let t = k as f32 / STEPS as f32;
                let a = t * std::f32::consts::TAU;
                let (dx, dy) = (0.5 * a.cos(), 0.5 * a.sin());
                start.InsertKeyFrame(t, v2(0.5 - dx, 0.5 - dy))?;
                end.InsertKeyFrame(t, v2(0.5 + dx, 0.5 + dy))?;
            }
            for a in [&start, &end] {
                a.SetDuration(TimeSpan::from(Duration::from_millis(GLOW_TURN_MS)))?;
                a.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
            }
            self.edge_brush.StartAnimation(h!("StartPoint"), &start)?;
            self.edge_brush.StartAnimation(h!("EndPoint"), &end)?;
            // Fade in, breathe (bright / soft every 0.9 s), fade out.
            let total = ms as f32;
            let fade_in = 260.0 / total;
            let fade_out = 1.0 - 420.0 / total;
            let ease = c.CreateCubicBezierEasingFunction(v2(0.4, 0.0), v2(0.6, 1.0))?;
            let opacity = c.CreateScalarKeyFrameAnimation()?;
            opacity.InsertKeyFrame(0.0, 0.0)?;
            opacity.InsertKeyFrameWithEasingFunction(fade_in, 1.0, &ease)?;
            let mut t = fade_in;
            let mut bright = false;
            while t + 450.0 / total < fade_out {
                t += 450.0 / total;
                opacity.InsertKeyFrameWithEasingFunction(t, if bright { 1.0 } else { 0.55 }, &ease)?;
                bright = !bright;
            }
            opacity.InsertKeyFrameWithEasingFunction(fade_out, 0.9, &ease)?;
            opacity.InsertKeyFrameWithEasingFunction(1.0, 0.0, &ease)?;
            opacity.SetDuration(TimeSpan::from(Duration::from_millis(ms)))?;
            self.edge_glow.StartAnimation(h!("Opacity"), &opacity)?;
            Ok(())
        };
        if run().is_ok() {
            unsafe {
                SetTimer(self.hwnd, TIMER_GLOW, ms as u32 + 60, None);
            }
        }
    }

    /// Put the light out and stop its animations.
    fn stop_glow(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_GLOW);
        }
        let _ = self.edge_glow.StopAnimation(h!("Opacity"));
        let _ = self.edge_glow.SetOpacity(0.0);
        let _ = self.edge_brush.StopAnimation(h!("StartPoint"));
        let _ = self.edge_brush.StopAnimation(h!("EndPoint"));
    }

    /// The current artwork's accent colour.
    pub fn accent(&self) -> (f32, f32, f32) {
        self.media.accent
    }

    /// Follow the dock's material (style + transparency).
    /// The media session the island shows (for Control Center).
    pub fn media(&self) -> crate::media::MediaInfo {
        self.media.clone()
    }

    /// Play / pause / skip the island's media session.
    pub fn media_cmd(&self, cmd: crate::media::Cmd) {
        self.worker.send(cmd);
    }

    pub fn set_look(&self, look: Look) {
        self.look.set(look);
        let m = comp::Material::of(look);
        let _ = self.backdrop.SetIsVisible(m.backdrop);
        let _ = self.backdrop.SetOpacity(m.backdrop_opacity);
        self.apply_tint();
        let _ = self.rim.SetOpacity(m.rim);
    }

    /// The glass wash: the material's own tint, or black when the desktop behind is bright
    /// (white text would vanish on a white page otherwise).
    fn apply_tint(&self) {
        let dim = self.dim.get();
        let c = if dim > 0.02 { color((dim * 255.0) as u8, 0, 0, 0) } else { comp::Material::of(self.look.get()).tint };
        let _ = self.tint_brush.SetColor(c);
    }

    /// Sample how bright the desktop is beside the island (its own pixels would count
    /// otherwise) and adapt the wash.
    fn adapt_to_backdrop(&self) {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut r);
        }
        let (_, h, _) = self.mode.shape();
        let band = (h * self.s) as i32;
        let side = (140.0 * self.s) as i32;
        let top = r.top + (top() * self.s) as i32;
        let left = comp::screen_luminance(RECT { left: r.left - side, top, right: r.left, bottom: top + band });
        let right = comp::screen_luminance(RECT { left: r.right, top, right: r.right + side, bottom: top + band });
        let dim = comp::dim_for(left.max(right));
        if (dim - self.dim.get()).abs() > 0.03 {
            self.dim.set(dim);
            self.apply_tint();
        }
    }

    fn watch_audio(&mut self) {
        let result = (|| -> Result<()> {
            unsafe {
                let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
                let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
                self.meter = device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok();
                let endpoint: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
                let callback: IAudioEndpointVolumeCallback = VolumeCallback.into();
                endpoint.RegisterControlChangeNotify(&callback)?;
                self._endpoint = Some(endpoint);
                self._callback = Some(callback);
            }
            Ok(())
        })();
        if let Err(e) = result {
            log!("volume watch unavailable: {e}");
        }
    }

    fn has_media(&self) -> bool {
        !self.media.title.is_empty()
    }

    /// The mode for the current state (hover keeps it expanded).
    fn settle_mode(&self) -> Mode {
        if self.mode == Mode::Volume {
            return Mode::Volume;
        }
        if self.mode == Mode::Notice && self.notice.is_some() {
            return Mode::Notice;
        }
        // Nothing going on: tucked away above the screen. Out while music plays, for a moment
        // after it pauses, while hovered and while the music panel hangs below it.
        let lingering = self.paused_at.is_some_and(|t| t.elapsed().as_millis() < PAUSE_LINGER_MS as u128);
        let active = self.media.playing || lingering || (self.tracking && self.shown) || crate::musicpanel::MusicPanel::is_open();
        if !active || (!self.has_media() && !self.tracking) {
            return Mode::Hidden;
        }
        if self.tracking {
            Mode::Expanded
        } else {
            Mode::Compact
        }
    }

    /// A fullscreen app is in front: the shell says so, or the foreground window fills the
    /// island's monitor (borderless fullscreen games are not always reported).
    fn fullscreen() -> bool {
        unsafe {
            if matches!(SHQueryUserNotificationState(), Ok(q) if q == QUNS_BUSY || q == QUNS_RUNNING_D3D_FULL_SCREEN || q == QUNS_PRESENTATION_MODE) {
                return true;
            }
            let island = HWND(ISLAND_HWND.load(Ordering::Relaxed) as *mut _);
            let fg = GetForegroundWindow();
            let mine = windows::Win32::Graphics::Gdi::MonitorFromWindow(island, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
            crate::bar::fullscreen_monitor(fg).is_some_and(|m| m == mine)
        }
    }

    fn set_mode(&mut self, comp: &Comp, gfx: &Gfx, mode: Mode) {
        let s = self.s;
        let (before, was_shown) = (self.mode, self.shown);
        self.mode = mode;
        unsafe {
            if mode == Mode::Hidden || Self::fullscreen() {
                self.stop_glow();
                if self.shown {
                    // Shrink away, then hide the window.
                    let _ = self.spring(comp, HIDDEN);
                    let _ = self.slide(comp, -self.tuck(), 300);
                    let _ = self.root.SetOpacity(0.0);
                    SetTimer(self.hwnd, TIMER_HIDE, 320, None);
                }
                let _ = KillTimer(self.hwnd, TIMER_BARS);
                let _ = KillTimer(self.hwnd, TIMER_TICK);
                return;
            }
            let _ = KillTimer(self.hwnd, TIMER_HIDE);
            if !self.shown {
                // Pop out from a small capsule.
                let _ = self.props.StopAnimation(h!("Size"));
                let _ = self.props.StopAnimation(h!("Radius"));
                let _ = self.props.InsertVector2(h!("Size"), v2(HIDDEN.0 * s, HIDDEN.1 * s));
                let _ = self.props.InsertScalar(h!("Radius"), HIDDEN.2 * s);
                let _ = self.root.StopAnimation(h!("Offset"));
                let _ = self.root.SetOffset(v3(0.0, -self.tuck(), 0.0));
                let _ = ShowWindow(self.hwnd, SW_SHOWNA);
                self.shown = true;
            }
            let _ = self.slide(comp, 0.0, 420);
        }
        self.adapt_to_backdrop();
        let _ = self.root.SetOpacity(1.0);
        let _ = self.spring(comp, mode.shape());
        let media = matches!(mode, Mode::Compact | Mode::Expanded);
        let _ = self.compact.SetOpacity(if mode == Mode::Compact { 1.0 } else { 0.0 });
        let _ = self.bars_box.SetOpacity(if media { 1.0 } else { 0.0 });
        let _ = self.expanded.SetOpacity(if mode == Mode::Expanded { 1.0 } else { 0.0 });
        let _ = self.volume_visual.SetOpacity(if mode == Mode::Volume { 1.0 } else { 0.0 });
        let _ = self.notice_visual.SetOpacity(if mode == Mode::Notice { 1.0 } else { 0.0 });
        match mode {
            Mode::Expanded => self.draw_expanded(comp, gfx),
            Mode::Volume => self.draw_volume(comp, gfx),
            Mode::Notice => self.draw_notice(comp, gfx),
            _ => {}
        }
        self.update_region(mode.shape());
        // The light: through a notification, or a moment as the island comes out or opens.
        if mode == Mode::Notice && before != Mode::Notice {
            self.flash_glow(comp, NOTICE_MS as u64);
        } else if !was_shown || (mode == Mode::Expanded && before != Mode::Expanded) {
            self.flash_glow(comp, GLOW_MS);
        }
        unsafe {
            if media && self.media.playing {
                SetTimer(self.hwnd, TIMER_BARS, 33, None);
            } else {
                let _ = KillTimer(self.hwnd, TIMER_BARS);
                self.rest_bars(comp);
            }
            if mode == Mode::Expanded && self.media.playing {
                SetTimer(self.hwnd, TIMER_TICK, 1000, None);
            } else {
                let _ = KillTimer(self.hwnd, TIMER_TICK);
            }
        }
    }

    /// How far up the island goes when tucked away (fully behind the top edge, shadow too).
    fn tuck(&self) -> f32 {
        ((top() + HIDDEN.1 + 24.0) * self.s).round()
    }

    /// Move the whole island vertically (0 = in place, negative = up behind the edge).
    fn slide(&self, comp: &Comp, y: f32, ms: u64) -> Result<()> {
        let c = &comp.compositor;
        let a = c.CreateVector3KeyFrameAnimation()?;
        let ease = if y < 0.0 { c.CreateCubicBezierEasingFunction(v2(0.4, 0.0), v2(0.7, 0.2))? } else { c.CreateCubicBezierEasingFunction(v2(0.2, 0.9), v2(0.3, 1.0))? };
        a.InsertKeyFrameWithEasingFunction(1.0, v3(0.0, y, 0.0), &ease)?;
        a.SetDuration(TimeSpan::from(Duration::from_millis(ms)))?;
        self.root.StartAnimation(h!("Offset"), &a)?;
        Ok(())
    }

    /// Morph the capsule to a shape. Growing overshoots a little and settles (like iOS);
    /// shrinking eases out without bounce. Starting a new morph mid-way continues from the
    /// current size (single-keyframe animations start at the current value).
    fn spring(&self, comp: &Comp, (w, h, r): (f32, f32, f32)) -> Result<()> {
        let s = self.s;
        let c = &comp.compositor;
        let grow = self.mode != Mode::Hidden;
        let (ease, ms) = if grow {
            (c.CreateCubicBezierEasingFunction(v2(0.32, 1.28), v2(0.42, 1.0))?, 460)
        } else {
            (c.CreateCubicBezierEasingFunction(v2(0.3, 0.0), v2(0.2, 1.0))?, 300)
        };
        let duration = TimeSpan::from(Duration::from_millis(ms));
        let size = c.CreateVector2KeyFrameAnimation()?;
        size.InsertKeyFrameWithEasingFunction(1.0, v2(w * s, h * s), &ease)?;
        size.SetDuration(duration)?;
        self.props.StartAnimation(h!("Size"), &size)?;
        let radius = c.CreateScalarKeyFrameAnimation()?;
        radius.InsertKeyFrameWithEasingFunction(1.0, r * s, &c.CreateCubicBezierEasingFunction(v2(0.2, 0.8), v2(0.25, 1.0))?)?;
        radius.SetDuration(duration)?;
        self.props.StartAnimation(h!("Radius"), &radius)?;
        Ok(())
    }

    /// Hit region = the capsule. Growing applies at once; shrinking waits for the morph so the
    /// animating capsule is never cut off.
    fn update_region(&mut self, (w, h, _): (f32, f32, f32)) {
        let target = (w, h);
        if w * h >= self.region.0 * self.region.1 {
            self.apply_region(target);
        } else {
            unsafe {
                SetTimer(self.hwnd, TIMER_REGION, 450, None);
            }
        }
    }

    fn apply_region(&mut self, (w, h): (f32, f32)) {
        self.region = (w, h);
        let s = self.s;
        let (pw, ph) = (w * s, h * s);
        let x = ((self.win_w - pw) / 2.0).round();
        let y = (top() * s).round();
        // Room for the shadow (it is cut off outside the region).
        let side = (12.0 * s) as i32;
        let below = (22.0 * s) as i32;
        unsafe {
            // Rectangular: a rounded window region is not anti-aliased.
            let rgn = CreateRectRgn(x as i32 - side, 0, (x + pw) as i32 + side, (y + ph) as i32 + below);
            SetWindowRgn(self.hwnd, rgn, true);
        }
    }

    fn pill_origin(&self) -> (f32, f32) {
        let (w, _, _) = self.mode.shape();
        (((self.win_w - w * self.s) / 2.0).round(), (top() * self.s).round())
    }

    /// 30×/s while playing: bars follow the live spectrum bands, the glow follows the bass.
    /// (Only property values change: no new animation objects.) Without a live spectrum the
    /// looping waves are driven by the output peak instead, a few times a second.
    fn tick_bars(&mut self, comp: &Comp) {
        self.ticks = self.ticks.wrapping_add(1);
        let spec = self.spectrum.lock().map(|s| *s).unwrap_or_default();
        if spec.active {
            // 24 bands → 5 bars (low … high).
            const GROUPS: [(usize, usize); BARS] = [(0, 4), (4, 8), (8, 13), (13, 18), (18, 24)];
            for (k, props) in self.bar_props.iter().enumerate() {
                let (a, b) = GROUPS[k];
                let v = spec.bands[a..b].iter().copied().fold(0f32, f32::max);
                let _ = props.InsertScalar(h!("Level"), (v * 1.15).min(1.0));
            }
            let _ = self.energy.InsertScalar(h!("Bass"), spec.bass);
            if self.level != 0.0 {
                self.level = 0.0;
                self.set_energy(comp, 0.0, 200);
            }
            return;
        }
        for props in &self.bar_props {
            let _ = props.InsertScalar(h!("Level"), 0.0);
        }
        let _ = self.energy.InsertScalar(h!("Bass"), 0.0);
        if self.ticks % 6 == 0 {
            let peak = self.meter.as_ref().and_then(|m| unsafe { m.GetPeakValue().ok() }).unwrap_or(0.0);
            // Some outputs report no peak (other device, exclusive mode): keep the bars alive.
            let target = if peak > 0.002 { peak.clamp(0.0, 1.0).powf(0.55) * 1.15 } else { 0.7 };
            self.level = self.level * 0.4 + target * 0.6;
            self.set_energy(comp, self.level, 220);
        }
    }

    fn rest_bars(&mut self, comp: &Comp) {
        self.level = 0.0;
        self.set_energy(comp, 0.0, 260);
        for props in &self.bar_props {
            let _ = props.InsertScalar(h!("Level"), 0.0);
        }
        let _ = self.energy.InsertScalar(h!("Bass"), 0.0);
    }

    fn set_energy(&self, comp: &Comp, value: f32, ms: u64) {
        let Ok(anim) = comp.compositor.CreateScalarKeyFrameAnimation() else { return };
        let _ = anim.InsertKeyFrame(1.0, value);
        let _ = anim.SetDuration(TimeSpan::from(Duration::from_millis(ms)));
        let _ = self.energy.StartAnimation(h!("E"), &anim);
    }

    fn apply_media(&mut self, comp: &Comp, gfx: &Gfx) {
        let (r, g, b) = self.media.accent;
        let _ = self.bar_brush.SetColor(color(255, (r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8));
        for (stop, alpha) in &self.glow_stops {
            let _ = stop.SetColor(color(*alpha, (r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8));
        }
        self.draw_art_small(comp);
        let m = self.settle_mode();
        self.set_mode(comp, gfx, m);
    }

    fn surface_for(comp: &Comp, slot: &mut Option<CompositionDrawingSurface>, visual: &SpriteVisual, w: f32, h: f32) -> Option<CompositionDrawingSurface> {
        if let Some(sf) = slot {
            if sf.Size().map(|z| z.Width == w && z.Height == h).unwrap_or(false) {
                return Some(sf.clone());
            }
        }
        let sf = comp.surface(w, h).ok()?;
        if let Ok(brush) = comp.compositor.CreateSurfaceBrushWithSurface(&sf) {
            let _ = visual.SetBrush(&brush);
        }
        *slot = Some(sf.clone());
        Some(sf)
    }

    fn draw_art_small(&mut self, comp: &Comp) {
        let px = (ART_SMALL * self.s).round();
        let Ok(sf) = comp.surface(px, px) else { return };
        if let Ok(brush) = comp.compositor.CreateSurfaceBrushWithSurface(&sf) {
            let _ = self.art_small.SetBrush(&brush);
        }
        let art = self.media.art.clone();
        let radius = 7.0 * self.s;
        let _ = comp::draw(&sf, |dc| unsafe { draw_art(dc, art.as_deref(), rect(0.0, 0.0, px, px), radius) });
    }

    fn draw_expanded(&mut self, comp: &Comp, gfx: &Gfx) {
        let s = self.s;
        let (w, h) = (EXPANDED.0 * s, EXPANDED.1 * s);
        let Some(sf) = Self::surface_for(comp, &mut self.expanded_surface, &self.expanded, w, h) else { return };
        let media = self.media.clone();
        let hover = self.hover;
        let layout = card(s);
        let _ = comp::draw(&sf, |dc| unsafe {
            let brush = |a: f32| dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a }, None).ok();
            // Color wash: the artwork shrunk to 8×8 and scaled back up smoothly.
            if let Some(glow) = &media.glow {
                if let Some(bmp) = bitmap(dc, glow, GLOW_PX) {
                    let inset = 0.5;
                    let src = rect(inset, inset, GLOW_PX as f32 - inset, GLOW_PX as f32 - inset);
                    dc.DrawBitmap(&bmp, Some(&rect(0.0, 0.0, w, h)), 0.5, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&src), None);
                }
                // Darken towards the bottom so text and controls stay readable.
                let stops = [
                    D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.12 } },
                    D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.42 } },
                ];
                let rt: &ID2D1RenderTarget = dc;
                if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
                    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 }, endPoint: D2D_POINT_2F { x: 0.0, y: h } };
                    if let Ok(g) = dc.CreateLinearGradientBrush(&props, None, &coll) {
                        dc.FillRectangle(&rect(0.0, 0.0, w, h), &g);
                    }
                }
            }
            draw_art(dc, media.art.as_deref(), layout.art, 14.0 * s);

            let ui = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| {
                let f = gfx.text_format("Segoe UI Variable Text", size * s, weight, align, false)?;
                if let Ok(sign) = gfx.dwrite.CreateEllipsisTrimmingSign(&f) {
                    let t = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                    let _ = f.SetTrimming(&t, &sign);
                }
                Some(f)
            };
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, a: f32| {
                if let (Some(f), Some(b)) = (f, brush(a)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            let title = if media.title.is_empty() { crate::i18n::tr("没有正在播放的音乐") } else { media.title.as_str() };
            text(title, &ui(16.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING), layout.title, if media.title.is_empty() { 0.7 } else { 0.98 });
            text(&media.artist, &ui(13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING), layout.artist, 0.62);

            // Progress.
            let track = layout.track;
            let radius = (track.bottom - track.top) / 2.0;
            let thick = hover == Some(Hit::Progress);
            let grow = if thick { 1.5 * s } else { 0.0 };
            let track = rect(track.left, track.top - grow, track.right, track.bottom + grow);
            if let Some(b) = brush(0.22) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: track, radiusX: radius + grow, radiusY: radius + grow }, &b);
            }
            let frac = if media.duration > 0.0 { (media.now() / media.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
            if frac > 0.0 {
                let fill = rect(track.left, track.top, track.left + (track.right - track.left) * frac, track.bottom);
                if let Some(b) = brush(0.92) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: fill, radiusX: radius + grow, radiusY: radius + grow }, &b);
                }
            }
            if media.duration > 0.0 {
                let small = |align| ui(11.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, align);
                text(&clock(media.now()), &small(DWRITE_TEXT_ALIGNMENT_LEADING), layout.times, 0.55);
                text(&format!("-{}", clock(media.duration - media.now())), &small(DWRITE_TEXT_ALIGNMENT_TRAILING), layout.times, 0.55);
            }

            // Controls.
            let glyphs = |size: f32| gfx.text_format("Segoe Fluent Icons", size * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            for (r, b) in layout.buttons {
                if hover == Some(b) {
                    if let Some(br) = brush(0.14) {
                        let c = D2D_POINT_2F { x: (r.left + r.right) / 2.0, y: (r.top + r.bottom) / 2.0 };
                        dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: (r.right - r.left) / 2.0, radiusY: (r.bottom - r.top) / 2.0 }, &br);
                    }
                }
                let (g, size) = match b {
                    Hit::Prev => ("\u{E892}", 18.0),
                    Hit::Next => ("\u{E893}", 18.0),
                    Hit::Music => ("\u{EC4F}", 16.0),
                    _ => (if media.playing { "\u{E769}" } else { "\u{E768}" }, 24.0),
                };
                text(g, &glyphs(size), r, 0.96);
            }
        });
    }

    fn draw_volume(&mut self, comp: &Comp, gfx: &Gfx) {
        let s = self.s;
        let (w, h) = (VOLUME.0 * s, VOLUME.1 * s);
        let Some(sf) = Self::surface_for(comp, &mut self.volume_surface, &self.volume_visual, w, h) else { return };
        let (level, muted) = self.volume;
        let _ = comp::draw(&sf, |dc| unsafe {
            let brush = |a: f32| dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a }, None).ok();
            let text = |t: &str, f: Option<IDWriteTextFormat>, r: D2D_RECT_F| {
                if let (Some(f), Some(b)) = (f, brush(0.95)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, &f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            let icon = if muted || level == 0 { "\u{E74F}" } else if level < 34 { "\u{E993}" } else if level < 67 { "\u{E994}" } else { "\u{E995}" };
            text(icon, gfx.text_format("Segoe Fluent Icons", 15.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false), rect(10.0 * s, 0.0, 42.0 * s, h));
            let track = rect(48.0 * s, h / 2.0 - 3.0 * s, w - 54.0 * s, h / 2.0 + 3.0 * s);
            let r = 3.0 * s;
            if let Some(b) = brush(0.22) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: track, radiusX: r, radiusY: r }, &b);
            }
            let frac = if muted { 0.0 } else { level as f32 / 100.0 };
            if frac > 0.0 {
                let fill = rect(track.left, track.top, track.left + (track.right - track.left) * frac, track.bottom);
                if let Some(b) = brush(0.95) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: fill, radiusX: r, radiusY: r }, &b);
                }
            }
            text(
                &format!("{level}"),
                gfx.text_format("Segoe UI Variable Text", 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, false),
                rect(w - 52.0 * s, 0.0, w - 10.0 * s, h),
            );
        });
    }

    /// Show the next queued notification.
    fn next_notice(&mut self, comp: &Comp, gfx: &Gfx) {
        let next = self.notices.as_ref().and_then(|w| w.queue.lock().ok().and_then(|mut q| q.pop_front()));
        let Some(n) = next else { return };
        self.notice = Some(n);
        self.hover = None;
        // The system notification sound (with Do not disturb on, Windows itself stays silent).
        if !Self::fullscreen() {
            unsafe {
                use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
                let _ = PlaySoundW(w!("Notification.Default"), None, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
            }
        }
        self.set_mode(comp, gfx, Mode::Notice);
        unsafe {
            SetTimer(self.hwnd, TIMER_NOTICE, NOTICE_MS, None);
        }
    }

    /// The current notification is done: the next one, or back to the music / hidden.
    fn end_notice(&mut self, comp: &Comp, gfx: &Gfx) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_NOTICE);
        }
        self.notice = None;
        let queued = self.notices.as_ref().is_some_and(|w| w.queue.lock().is_ok_and(|q| !q.is_empty()));
        if queued {
            self.next_notice(comp, gfx);
            return;
        }
        if self.mode == Mode::Notice {
            self.mode = Mode::Compact;
            let m = self.settle_mode();
            self.set_mode(comp, gfx, m);
        }
    }

    /// Bring the notifying app to the front (or start it); the notification is then handled.
    fn open_notice(&mut self) {
        let Some(n) = &self.notice else { return };
        let id = n.app_id.clone();
        if !id.is_empty() && !crate::bar::activate_app(&id) {
            let target = format!("shell:AppsFolder\\{id}");
            if !crate::launch::unelevated(&target, "", "") {
                let t = HSTRING::from(target);
                unsafe {
                    let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), &t, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                }
            }
        }
        if let Some(w) = &self.notices {
            w.remove(n.id);
        }
    }

    fn draw_notice(&mut self, comp: &Comp, gfx: &Gfx) {
        let s = self.s;
        let (w, h) = (NOTICE.0 * s, NOTICE.1 * s);
        let Some(sf) = Self::surface_for(comp, &mut self.notice_surface, &self.notice_visual, w, h) else { return };
        let Some(n) = self.notice.clone() else { return };
        let hover = self.hover;
        let close = notice_close(s);
        let _ = comp::draw(&sf, |dc| unsafe {
            let brush = |a: f32| dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a }, None).ok();
            let ui = |size: f32, weight: DWRITE_FONT_WEIGHT| {
                let f = gfx.text_format("Segoe UI Variable Text", size * s, weight, DWRITE_TEXT_ALIGNMENT_LEADING, false)?;
                if let Ok(sign) = gfx.dwrite.CreateEllipsisTrimmingSign(&f) {
                    let t = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                    let _ = f.SetTrimming(&t, &sign);
                }
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                Some(f)
            };
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, a: f32| {
                if let (Some(f), Some(b)) = (f, brush(a)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            // Hovering the card (not the close button): a soft highlight says "click to open".
            if hover == Some(Hit::NoticeOpen) {
                if let Some(b) = brush(0.06) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(0.0, 0.0, w, h), radiusX: h / 2.0, radiusY: h / 2.0 }, &b);
                }
            }
            let icon = rect(14.0 * s, (h - 48.0 * s) / 2.0, 62.0 * s, (h + 48.0 * s) / 2.0);
            draw_art(dc, n.icon.as_ref(), icon, 12.0 * s);
            let tx = 76.0 * s;
            let right = close.left - 8.0 * s;
            text(&n.app, &ui(11.5, DWRITE_FONT_WEIGHT_NORMAL), rect(tx, 10.0 * s, right, 26.0 * s), 0.6);
            text(&n.title, &ui(14.5, DWRITE_FONT_WEIGHT_SEMI_BOLD), rect(tx, 26.0 * s, right, 47.0 * s), 0.98);
            if !n.body.is_empty() {
                text(&n.body, &ui(13.0, DWRITE_FONT_WEIGHT_NORMAL), rect(tx, 47.0 * s, right, 66.0 * s), 0.72);
            }
            // Close button.
            let r = (close.right - close.left) / 2.0;
            if let Some(b) = brush(if hover == Some(Hit::NoticeClose) { 0.24 } else { 0.12 }) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: close, radiusX: r, radiusY: r }, &b);
            }
            if let (Some(f), Some(b)) = (gfx.text_format("Segoe Fluent Icons", 10.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false), brush(0.9)) {
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let t: Vec<u16> = "\u{E711}".encode_utf16().collect();
                dc.DrawText(&t, &f, &close, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
        });
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        if self.mode == Mode::Notice {
            let (ox, oy) = self.pill_origin();
            let (x, y) = (x - ox, y - oy);
            let (w, h) = (NOTICE.0 * self.s, NOTICE.1 * self.s);
            if contains(&notice_close(self.s), x, y) {
                return Some(Hit::NoticeClose);
            }
            return contains(&rect(0.0, 0.0, w, h), x, y).then_some(Hit::NoticeOpen);
        }
        if self.mode != Mode::Expanded {
            return None;
        }
        let (ox, oy) = self.pill_origin();
        let (x, y) = (x - ox, y - oy);
        let layout = card(self.s);
        if let Some((_, b)) = layout.buttons.iter().find(|(r, _)| contains(r, x, y)) {
            return Some(*b);
        }
        let t = layout.track;
        let slop = 10.0 * self.s;
        if self.media.duration > 0.0 && contains(&rect(t.left - slop, t.top - slop, t.right + slop, t.bottom + slop), x, y) {
            return Some(Hit::Progress);
        }
        let open = rect(layout.art.left, layout.art.top, layout.title.right, layout.art.bottom);
        if contains(&open, x, y) {
            return Some(Hit::Open);
        }
        None
    }

    /// Foreground changed: only hide/show for fullscreen apps.
    pub fn on_foreground(&mut self, _comp: &Comp, _gfx: &Gfx) {
        if self.shown {
            self.adapt_to_backdrop();
            unsafe {
                let _ = ShowWindow(self.hwnd, if Self::fullscreen() { SW_HIDE } else { SW_SHOWNA });
            }
        } else {
            self.peek();
        }
    }

    /// The mouse is gone (WM_MOUSELEAVE, or the hover check noticed).
    fn mouse_left(&mut self, comp: &Comp, gfx: &Gfx) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_HOVER);
        }
        if !self.tracking {
            return;
        }
        self.tracking = false;
        self.hover = None;
        if matches!(self.mode, Mode::Expanded | Mode::Compact) {
            let m = self.settle_mode();
            self.set_mode(comp, gfx, m);
        }
    }

    /// Tucked away: keep only a thin strip at the top edge for the mouse to find (none while a
    /// fullscreen app is in front).
    fn peek(&mut self) {
        let s = self.s;
        unsafe {
            if Self::fullscreen() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                self.peeking = false;
                return;
            }
            let w = COMPACT.0 * s;
            let x = ((self.win_w - w) / 2.0).round();
            let rgn = CreateRectRgn(x as i32, 0, (x + w) as i32, (3.0 * s).round().max(2.0) as i32);
            SetWindowRgn(self.hwnd, rgn, true);
            self.region = (0.0, 0.0);
            let _ = ShowWindow(self.hwnd, SW_SHOWNA);
            self.peeking = true;
        }
    }

    pub fn handle(&mut self, comp: &Comp, gfx: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
        let pos = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
        unsafe {
            match msg {
                WM_ISLAND_MEDIA => {
                    let Ok(latest) = self.worker.latest.lock().map(|m| m.clone()) else { return true };
                    let was_playing = self.media.playing;
                    self.media = latest;
                    if self.media.playing {
                        self.paused_at = None;
                        let _ = KillTimer(self.hwnd, TIMER_IDLE);
                    } else if was_playing {
                        self.paused_at = Some(Instant::now());
                        SetTimer(self.hwnd, TIMER_IDLE, PAUSE_LINGER_MS + 50, None);
                    }
                    self.apply_media(comp, gfx);
                    crate::app::notify_media();
                }
                WM_ISLAND_VOLUME => {
                    let level = wp.0 & 0xFFFF;
                    let muted = (wp.0 >> 16) & 1 == 1;
                    if self.mode == Mode::Volume && self.volume == (level, muted) {
                        return true;
                    }
                    self.volume = (level, muted);
                    self.set_mode(comp, gfx, Mode::Volume);
                    SetTimer(self.hwnd, TIMER_VOLUME_HIDE, 1600, None);
                }
                WM_TIMER if wp.0 == TIMER_BARS => self.tick_bars(comp),
                WM_TIMER if wp.0 == TIMER_TICK => {
                    if self.mode == Mode::Expanded {
                        self.draw_expanded(comp, gfx);
                    }
                }
                WM_ISLAND_NOTICE => {
                    // Show the next one right away unless one is up (it moves on by itself).
                    if self.notice.is_none() {
                        self.next_notice(comp, gfx);
                    }
                }
                WM_TIMER if wp.0 == TIMER_NOTICE => {
                    let _ = KillTimer(self.hwnd, TIMER_NOTICE);
                    if self.tracking && self.mode == Mode::Notice {
                        SetTimer(self.hwnd, TIMER_NOTICE, 1500, None);
                    } else {
                        self.end_notice(comp, gfx);
                    }
                }
                WM_TIMER if wp.0 == TIMER_VOLUME_HIDE => {
                    let _ = KillTimer(self.hwnd, TIMER_VOLUME_HIDE);
                    self.mode = if self.notice.is_some() { Mode::Notice } else { Mode::Compact };
                    let m = self.settle_mode();
                    self.set_mode(comp, gfx, m);
                }
                WM_TIMER if wp.0 == TIMER_HIDE => {
                    let _ = KillTimer(self.hwnd, TIMER_HIDE);
                    if self.mode == Mode::Hidden || Self::fullscreen() {
                        self.shown = false;
                        self.peek();
                    }
                }
                WM_TIMER if wp.0 == TIMER_IDLE => {
                    let _ = KillTimer(self.hwnd, TIMER_IDLE);
                    // Paused long enough: tuck away (not under the mouse, not over a notice).
                    if self.tracking {
                        SetTimer(self.hwnd, TIMER_IDLE, 1500, None);
                    } else if matches!(self.mode, Mode::Compact | Mode::Expanded) {
                        let m = self.settle_mode();
                        self.set_mode(comp, gfx, m);
                    }
                }
                WM_TIMER if wp.0 == TIMER_GLOW => {
                    self.stop_glow();
                }
                WM_TIMER if wp.0 == TIMER_REGION => {
                    let _ = KillTimer(self.hwnd, TIMER_REGION);
                    let (w, h, _) = self.mode.shape();
                    self.apply_region((w, h));
                }
                WM_MOUSEMOVE if !self.shown && self.peeking => {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    let _ = TrackMouseEvent(&mut tme);
                    self.tracking = true;
                    self.peeking = false;
                    SetTimer(self.hwnd, TIMER_HOVER, 250, None);
                    let mode = if crate::musicpanel::MusicPanel::is_open() { Mode::Compact } else { Mode::Expanded };
                    self.set_mode(comp, gfx, mode);
                }
                WM_MOUSEMOVE => {
                    if !self.tracking {
                        let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                        self.tracking = true;
                        SetTimer(self.hwnd, TIMER_HOVER, 250, None);
                        // While the music panel is open it sits right under the island: expanding
                        // would cover its header (and the hide button), so stay compact.
                        if self.mode == Mode::Compact && !crate::musicpanel::MusicPanel::is_open() {
                            self.set_mode(comp, gfx, Mode::Expanded);
                        }
                    }
                    let (x, y) = pos();
                    let hit = self.hit(x, y);
                    if hit != self.hover {
                        self.hover = hit;
                        let cursor = if hit.is_some() { IDC_HAND } else { IDC_ARROW };
                        if let Ok(c) = LoadCursorW(HINSTANCE::default(), cursor) {
                            SetCursor(c);
                        }
                        if self.mode == Mode::Expanded {
                            self.draw_expanded(comp, gfx);
                        } else if self.mode == Mode::Notice {
                            self.draw_notice(comp, gfx);
                        }
                    }
                }
                // Wheel over the island: system volume (the volume pill shows the change).
                WM_MOUSEWHEEL => {
                    let delta = (wp.0 >> 16) as u16 as i16;
                    if let Some(ep) = &self._endpoint {
                        let now = ep.GetMasterVolumeLevelScalar().unwrap_or(0.5);
                        let next = (now + delta as f32 / 120.0 * 0.02).clamp(0.0, 1.0);
                        let _ = ep.SetMasterVolumeLevelScalar(next, std::ptr::null());
                        if next > 0.0 {
                            let _ = ep.SetMute(false, std::ptr::null());
                        }
                    }
                }
                WM_SETCURSOR => {
                    let open = self.mode == Mode::Compact && crate::musicpanel::MusicPanel::is_open();
                    let cursor = if self.hover.is_some() || open { IDC_HAND } else { IDC_ARROW };
                    if let Ok(c) = LoadCursorW(HINSTANCE::default(), cursor) {
                        SetCursor(c);
                    }
                }
                WM_MOUSELEAVE => self.mouse_left(comp, gfx),
                WM_TIMER if wp.0 == TIMER_HOVER => {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    if !self.tracking || WindowFromPoint(pt) != self.hwnd {
                        self.mouse_left(comp, gfx);
                    }
                }
                WM_LBUTTONUP => {
                    let (x, y) = pos();
                    // Compact island while the panel is open: a click tucks the panel away.
                    if self.mode == Mode::Compact && crate::musicpanel::MusicPanel::is_open() {
                        crate::app::post_music_toggle();
                        return true;
                    }
                    match self.hit(x, y) {
                        Some(Hit::NoticeOpen) => {
                            self.open_notice();
                            self.end_notice(comp, gfx);
                        }
                        Some(Hit::NoticeClose) => {
                            if let (Some(w), Some(n)) = (&self.notices, &self.notice) {
                                w.remove(n.id);
                            }
                            self.end_notice(comp, gfx);
                        }
                        Some(Hit::Prev) => self.worker.send(Cmd::Prev),
                        Some(Hit::Next) => self.worker.send(Cmd::Next),
                        Some(Hit::PlayPause) => self.worker.send(Cmd::PlayPause),
                        Some(Hit::Progress) => {
                            let t = card(self.s).track;
                            let (ox, _) = self.pill_origin();
                            let frac = ((x - ox - t.left) / (t.right - t.left)).clamp(0.0, 1.0) as f64;
                            self.worker.send(Cmd::Seek(frac));
                            // Show the jump right away; the session confirms shortly.
                            self.media.position = frac * self.media.duration;
                            self.media.stamp = Instant::now();
                            self.draw_expanded(comp, gfx);
                        }
                        Some(Hit::Music) => crate::app::post_music_button(),
                        // Playing in our own YouTube Music panel: open that.
                        Some(Hit::Open) if is_own_player(&self.media.app) => crate::app::post_music_toggle(),
                        Some(Hit::Open) => {
                            if !self.media.app.is_empty() && !crate::bar::activate_app(&self.media.app) {
                                let target = HSTRING::from(format!("shell:AppsFolder\\{}", self.media.app));
                                if !crate::launch::unelevated(&target.to_string(), "", "") {
                                    let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                                }
                            }
                        }
                        None => {}
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

impl Drop for Island {
    fn drop(&mut self) {
        unsafe {
            if let (Some(e), Some(c)) = (&self._endpoint, &self._callback) {
                let _ = e.UnregisterControlChangeNotify(c);
            }
            ISLAND_HWND.store(0, Ordering::Relaxed);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Whether a media session comes from MyDock's own YouTube Music panel (WebView2).
fn is_own_player(app: &str) -> bool {
    let a = app.to_lowercase();
    a.contains("webview2") || a.contains("mydock")
}

/// A rounded-rectangle geometry that tracks the capsule property set.
fn pill_geometry(comp: &Comp, props: &CompositionPropertySet) -> Result<CompositionRoundedRectangleGeometry> {
    let g = comp.compositor.CreateRoundedRectangleGeometry()?;
    follow(comp, &g, "Size", "p.Size", props)?;
    follow(comp, &g, "Offset", "Vector2((p.W - p.Size.X) / 2, p.Top)", props)?;
    follow(comp, &g, "CornerRadius", "Vector2(p.Radius, p.Radius)", props)?;
    Ok(g)
}

/// Bind `property` of `target` to an expression over the capsule property set `p`.
fn follow<T: Interface>(comp: &Comp, target: &T, property: &str, expr: &str, props: &CompositionPropertySet) -> Result<()> {
    let anim = comp.compositor.CreateExpressionAnimationWithExpression(&HSTRING::from(expr))?;
    anim.SetReferenceParameter(h!("p"), props)?;
    target.cast::<CompositionObject>()?.StartAnimation(&HSTRING::from(property), &anim)
}

/// Implicit fade for Opacity changes.
fn fade(comp: &Comp, ms: u64, delay_ms: u64) -> Result<ImplicitAnimationCollection> {
    let c = &comp.compositor;
    let coll = c.CreateImplicitAnimationCollection()?;
    let ease = c.CreateCubicBezierEasingFunction(v2(0.2, 0.8), v2(0.25, 1.0))?;
    let anim = c.CreateScalarKeyFrameAnimation()?;
    anim.InsertExpressionKeyFrameWithEasingFunction(1.0, h!("this.FinalValue"), &ease)?;
    anim.SetDuration(TimeSpan::from(Duration::from_millis(ms)))?;
    anim.SetDelayTime(TimeSpan::from(Duration::from_millis(delay_ms)))?;
    anim.SetTarget(h!("Opacity"))?;
    coll.Insert(h!("Opacity"), &anim)?;
    Ok(coll)
}

unsafe fn bitmap(dc: &ID2D1DeviceContext, px: &[u8], size: u32) -> Option<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    dc.CreateBitmap(D2D_SIZE_U { width: size, height: size }, Some(px.as_ptr() as *const _), size * 4, &props).ok()
}

/// Rounded artwork (or a placeholder note) in `r`.
unsafe fn draw_art(dc: &ID2D1DeviceContext, art: Option<&Vec<u8>>, r: D2D_RECT_F, radius: f32) {
    let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius };
    if let Some(bmp) = art.and_then(|px| bitmap(dc, px, ART_PX)) {
        if let Ok(bb) = dc.CreateBitmapBrush(&bmp, None, None) {
            let sx = (r.right - r.left) / ART_PX as f32;
            let sy = (r.bottom - r.top) / ART_PX as f32;
            bb.SetTransform(&Matrix3x2 { M11: sx, M12: 0.0, M21: 0.0, M22: sy, M31: r.left, M32: r.top });
            bb.SetInterpolationMode(D2D1_BITMAP_INTERPOLATION_MODE_LINEAR);
            dc.FillRoundedRectangle(&rr, &bb);
            return;
        }
    }
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.16 }, None) {
        dc.FillRoundedRectangle(&rr, &b);
    }
}

thread_local! {
    /// The compositor wrapper (kept for API compatibility with the app).
    pub static COMP: std::cell::RefCell<Option<std::rc::Rc<Comp>>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(hwnd, None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => {
            if crate::app::island_event(msg, wp, lp) {
                // WM_SETCURSOR must report "handled" so Windows keeps our cursor.
                LRESULT(if msg == WM_SETCURSOR { 1 } else { 0 })
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}
