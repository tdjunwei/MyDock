//! YouTube Music inside MyDock: a rounded panel under the dynamic island hosting
//! music.youtube.com in WebView2 (the system's Edge runtime).
//!
//! * Opens with the system window animation plus a short slide down from the island; stays
//!   open while you browse (it does not vanish on outside clicks). A slim header drags it,
//!   holds a volume slider (the narrow page has none) and a button to tuck it away — the
//!   music keeps playing. The edges resize it.
//! * The page reports to Windows' media controls, so the island shows and controls it like any
//!   other player (and gets the live spectrum like everything else).
//! * Sign-in happens in the page itself and is remembered (own profile folder under
//!   %APPDATA%\MyDock\WebView2).

use std::cell::{Cell, RefCell};

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler};
use windows::core::{w, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::log;

const CLASS: PCWSTR = w!("MyDock.Music");
const URL: &str = "https://music.youtube.com/";
// Sizes in DIPs.
const W: f32 = 440.0;
const H: f32 = 720.0;
/// Below the island.
const TOP: f32 = 64.0;
const HEADER: f32 = 38.0;
const EDGE: f32 = 6.0;
const SLIDER_W: f32 = 96.0;
/// Opening slide distance.
const SLIDE: f32 = 22.0;
const TIMER_SLIDE: usize = 1;
const TIMER_HIDE: usize = 2;
/// Tuck-away animation frames (15 ms each).
const HIDE_FRAMES: u32 = 11;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Slider,
    Hide,
}

thread_local! {
    static CONTROLLER: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
    /// Page volume 0..1 (applied through the page's player).
    static VOLUME: Cell<f32> = const { Cell::new(1.0) };
    static HOVER: Cell<Option<Part>> = const { Cell::new(None) };
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
    /// Slide-in animation: (step, final y).
    static SLIDING: Cell<(u32, i32)> = const { Cell::new((0, 0)) };
    /// Tuck-away animation: (step, window rect when it started); step 0 = not running.
    static HIDING: Cell<(u32, RECT)> = const { Cell::new((0, RECT { left: 0, top: 0, right: 0, bottom: 0 })) };
}

pub struct MusicPanel {
    hwnd: HWND,
    monitor: RECT,
    s: f32,
    /// Where the user left it (dragged / resized), reused when shown again.
    placed: Cell<bool>,
}

impl MusicPanel {
    /// Create the (hidden) panel and start loading YouTube Music in the background.
    pub fn new(hinstance: HINSTANCE, monitor: RECT, s: f32) -> Result<Self> {
        SCALE.with(|c| c.set(s));
        // The volume chosen last time.
        if let Some(v) = std::fs::read_to_string(volume_file()).ok().and_then(|t| t.trim().parse::<f32>().ok()) {
            VOLUME.with(|c| c.set(v.clamp(0.0, 1.0)));
        }
        unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: CLASS,
                hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
                hbrBackground: CreateSolidBrush(COLORREF(0x000F0F0F)),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
            // A captioned (frame-less in practice, see WM_NCCALCSIZE) window gets the system's
            // open / close animation, shadow and resize handling; a tool window stays out of the
            // taskbar.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                w!("YouTube Music"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
                monitor.left + ((monitor.right - monitor.left) - w) / 2,
                monitor.top + (TOP * s) as i32,
                w,
                h,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;
            let set = |attr: i32, value: u32| {
                let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(attr), &value as *const u32 as *const _, 4);
            };
            set(33, 2); // DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND
            set(20, 1); // DWMWA_USE_IMMERSIVE_DARK_MODE
            set(34, 0x003C3C3C); // DWMWA_BORDER_COLOR
            // Apply the frame change (WM_NCCALCSIZE) before the first show.
            let _ = SetWindowPos(hwnd, HWND::default(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            create_webview(hwnd);
            Ok(Self { hwnd, monitor, s, placed: Cell::new(false) })
        }
    }

    /// Shown and not tucking away (callable from anywhere).
    pub fn is_open() -> bool {
        unsafe {
            match FindWindowW(CLASS, PCWSTR::null()) {
                Ok(h) if !h.is_invalid() => IsWindowVisible(h).as_bool() && HIDING.with(|x| x.get().0) == 0,
                _ => false,
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// Hidden → show; shown but behind other windows → bring to front; in front → tuck away.
    pub fn toggle(&self) {
        unsafe {
            if !self.is_visible() || HIDING.with(|h| h.get().0) != 0 {
                self.show();
            } else if GetForegroundWindow() != self.hwnd {
                let _ = SetForegroundWindow(self.hwnd);
                focus_page();
            } else {
                self.hide();
            }
        }
    }

    pub fn show(&self) {
        let s = self.s;
        cancel_hide(self.hwnd);
        unsafe {
            let mut r = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut r);
            if r.right - r.left != 0 && self.placed.get() {
                // Keep where the user put it; just a short slide.
            } else {
                let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
                let m = self.monitor;
                r = RECT { left: m.left + ((m.right - m.left) - w) / 2, top: m.top + (TOP * s) as i32, right: 0, bottom: 0 };
                r.right = r.left + w;
                r.bottom = r.top + h;
                self.placed.set(true);
            }
            // Start a little higher (coming out of the island) and slide down while the
            // system fade-in plays.
            let start = r.top - (SLIDE * s) as i32;
            let _ = SetWindowPos(self.hwnd, HWND_TOP, r.left, start, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE);
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            SLIDING.with(|c| c.set((0, r.top)));
            SetTimer(self.hwnd, TIMER_SLIDE, 15, None);
        }
        focus_page();
    }

    pub fn hide(&self) {
        start_hide(self.hwnd);
    }
}

impl Drop for MusicPanel {
    fn drop(&mut self) {
        CONTROLLER.with(|c| {
            if let Some(c) = c.borrow_mut().take() {
                unsafe {
                    let _ = c.Close();
                }
            }
        });
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Tuck the panel away: it rolls up towards the island while fading out, then hides.
fn start_hide(hwnd: HWND) {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || HIDING.with(|h| h.get().0) != 0 {
            return;
        }
        let _ = KillTimer(hwnd, TIMER_SLIDE);
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        HIDING.with(|h| h.set((1, r)));
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as i32);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        SetTimer(hwnd, TIMER_HIDE, 15, None);
    }
}

/// One frame of the tuck-away animation.
fn hide_frame(hwnd: HWND) {
    let (step, start) = HIDING.with(|h| h.get());
    if step == 0 {
        return;
    }
    let s = SCALE.with(|c| c.get());
    let t = (step as f32 / HIDE_FRAMES as f32).min(1.0);
    let e = t * t * (3.0 - 2.0 * t); // smoothstep: gentle start and end
    let (w, h) = (start.right - start.left, start.bottom - start.top);
    unsafe {
        if step >= HIDE_FRAMES {
            finish_hide(hwnd, true);
            return;
        }
        // Drift up towards the island while fading out (the page fades with the window).
        let _ = (w, h);
        let y = start.top - ((SLIDE * 1.4 * s) * e) as i32;
        let _ = SetWindowPos(hwnd, HWND::default(), start.left, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), (255.0 * (1.0 - e)) as u8, LWA_ALPHA);
    }
    HIDING.with(|hd| hd.set((step + 1, start)));
}

/// End (or abort) the tuck-away animation: restore geometry and opacity.
fn finish_hide(hwnd: HWND, hide: bool) {
    let (step, start) = HIDING.with(|h| h.replace((0, RECT::default())));
    if step == 0 {
        return;
    }
    unsafe {
        let _ = KillTimer(hwnd, TIMER_HIDE);
        if hide {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        let _ = SetWindowPos(hwnd, HWND::default(), start.left, start.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED.0 as i32));
    }
}

fn cancel_hide(hwnd: HWND) {
    finish_hide(hwnd, false);
}

fn focus_page() {
    CONTROLLER.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            unsafe {
                let _ = c.SetIsVisible(true);
                let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
    });
}

/// The web page fills the window below the header.
fn web_bounds(hwnd: HWND) -> RECT {
    let s = SCALE.with(|c| c.get());
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    r.top += (HEADER * s) as i32;
    r
}

fn volume_file() -> std::path::PathBuf {
    std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("MyDock").join("music_volume")).unwrap_or_default()
}

/// Script that applies `v` once the page's player exists (run on every page load).
fn volume_on_load(v: f32) -> String {
    format!(
        "(()=>{{let n=0;const t=setInterval(()=>{{const p=document.getElementById('movie_player');const m=document.querySelector('video');if(p&&p.setVolume&&m){{p.setVolume({pct});m.volume={v};clearInterval(t);}}if(++n>60)clearInterval(t);}},500);}})()",
        pct = (v * 100.0).round()
    )
}

/// Set the page's player volume (the narrow layout shows no volume control); remembered.
fn apply_volume(v: f32) {
    let v = v.clamp(0.0, 1.0);
    VOLUME.with(|c| c.set(v));
    let _ = std::fs::write(volume_file(), format!("{v:.3}"));
    let script = format!(
        "(()=>{{const p=document.getElementById('movie_player');if(p&&p.setVolume){{p.setVolume({pct});}}const m=document.querySelector('video');if(m){{m.volume={v};m.muted={muted};}}}})()",
        pct = (v * 100.0).round(),
        muted = if v <= 0.001 { "true" } else { "false" }
    );
    CONTROLLER.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            unsafe {
                if let Ok(web) = c.CoreWebView2() {
                    let _ = web.ExecuteScript(&HSTRING::from(script), None);
                }
            }
        }
    });
}

/// Start WebView2 asynchronously (the callbacks arrive through the message loop).
fn create_webview(hwnd: HWND) {
    let folder = std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("MyDock").join("WebView2")).unwrap_or_default();
    let folder = HSTRING::from(folder.as_os_str());
    let hwnd_raw = hwnd.0 as isize;
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env: Option<ICoreWebView2Environment>| {
        result?;
        let Some(env) = env else { return Ok(()) };
        let hwnd = HWND(hwnd_raw as *mut _);
        let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller: Option<ICoreWebView2Controller>| {
            result?;
            let Some(controller) = controller else { return Ok(()) };
            unsafe {
                let _ = controller.SetBounds(web_bounds(hwnd));
                if let Ok(c2) = windows::core::Interface::cast::<ICoreWebView2Controller2>(&controller) {
                    let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 15, G: 15, B: 15 });
                }
                let webview = controller.CoreWebView2()?;
                if let Ok(settings) = webview.Settings() {
                    let _ = settings.SetIsStatusBarEnabled(false);
                    let _ = settings.SetAreDevToolsEnabled(false);
                }
                // Restore the remembered volume when the player comes up.
                let volume = VOLUME.with(|c| c.get());
                let _ = webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(volume_on_load(volume)), None);
                webview.Navigate(&HSTRING::from(URL))?;
            }
            CONTROLLER.with(|c| *c.borrow_mut() = Some(controller));
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd, &done) }
    }));
    let result = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, None::<&ICoreWebView2EnvironmentOptions>, &handler) };
    if let Err(e) = result {
        log!("WebView2 unavailable: {e}");
    }
}

// ---------------------------------------------------------------- header

struct Layout {
    header: RECT,
    title: RECT,
    speaker: RECT,
    slider: RECT,
    hide: RECT,
}

fn layout(hwnd: HWND) -> Layout {
    let s = SCALE.with(|c| c.get());
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    let hh = (HEADER * s) as i32;
    let px = |v: f32| (v * s).round() as i32;
    let hide = RECT { left: r.right - px(44.0), top: 0, right: r.right - px(6.0), bottom: hh };
    let slider = RECT { left: hide.left - px(10.0) - px(SLIDER_W), top: 0, right: hide.left - px(10.0), bottom: hh };
    let speaker = RECT { left: slider.left - px(28.0), top: 0, right: slider.left - px(4.0), bottom: hh };
    Layout { header: RECT { left: 0, top: 0, right: r.right, bottom: hh }, title: RECT { left: px(16.0), top: 0, right: speaker.left, bottom: hh }, speaker, slider, hide }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn part_at(hwnd: HWND, x: i32, y: i32) -> Option<Part> {
    let l = layout(hwnd);
    if inside(&l.hide, x, y) {
        Some(Part::Hide)
    } else if inside(&RECT { left: l.speaker.left, ..l.slider }, x, y) {
        Some(Part::Slider)
    } else {
        None
    }
}

fn volume_from_x(hwnd: HWND, x: i32) -> f32 {
    let l = layout(hwnd);
    (x - l.slider.left) as f32 / (l.slider.right - l.slider.left).max(1) as f32
}

unsafe fn paint_header(hwnd: HWND, hdc: HDC) {
    let s = SCALE.with(|c| c.get());
    let l = layout(hwnd);
    let (w, h) = (l.header.right, l.header.bottom);
    // Double-buffered.
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w.max(1), h.max(1));
    let old = SelectObject(mem, bmp);
    let fill = |r: &RECT, c: u32| {
        let b = CreateSolidBrush(COLORREF(c));
        FillRect(mem, r, b);
        let _ = DeleteObject(b);
    };
    fill(&l.header, 0x00171717);
    fill(&RECT { left: 0, top: h - 1, right: w, bottom: h }, 0x00262626);
    SetBkMode(mem, TRANSPARENT);
    let font = |size: f32, family: PCWSTR, weight: i32| CreateFontW(-(size * s).round() as i32, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET.0 as u32, 0, 0, CLEARTYPE_QUALITY.0 as u32, 0, family);
    let text = |t: &str, r: &RECT, f: HFONT, color: u32, flags: DRAW_TEXT_FORMAT| {
        let prev = SelectObject(mem, f);
        SetTextColor(mem, COLORREF(color));
        let mut wide: Vec<u16> = t.encode_utf16().collect();
        let mut rr = *r;
        DrawTextW(mem, &mut wide, &mut rr, flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
        SelectObject(mem, prev);
    };
    let ui = font(12.5, w!("Segoe UI Variable Text"), 600);
    let icons = font(12.0, w!("Segoe Fluent Icons"), 400);
    // Title with a small red play badge.
    let badge = RECT { left: l.title.left, top: h / 2 - (7.0 * s) as i32, right: l.title.left + (20.0 * s) as i32, bottom: h / 2 + (7.0 * s) as i32 };
    let red = CreateSolidBrush(COLORREF(0x000000FF));
    let prev_brush = SelectObject(mem, red);
    let prev_pen = SelectObject(mem, GetStockObject(NULL_PEN));
    let _ = RoundRect(mem, badge.left, badge.top, badge.right, badge.bottom, (6.0 * s) as i32, (6.0 * s) as i32);
    SelectObject(mem, prev_pen);
    SelectObject(mem, prev_brush);
    let _ = DeleteObject(red);
    text("\u{E768}", &badge, font(8.0, w!("Segoe Fluent Icons"), 400), 0x00FFFFFF, DT_CENTER);
    text("YouTube Music", &RECT { left: badge.right + (8.0 * s) as i32, ..l.title }, ui, 0x00F0F0F0, DT_LEFT);

    let hover = HOVER.with(|c| c.get());
    let volume = VOLUME.with(|c| c.get());
    // Volume: speaker glyph + slider.
    let glyph = if volume <= 0.001 { "\u{E74F}" } else if volume < 0.34 { "\u{E993}" } else if volume < 0.67 { "\u{E994}" } else { "\u{E995}" };
    text(glyph, &l.speaker, icons, if hover == Some(Part::Slider) { 0x00FFFFFF } else { 0x00C8C8C8 }, DT_CENTER);
    let track_h = (4.0 * s).max(2.0) as i32;
    let cy = h / 2;
    let track = RECT { left: l.slider.left, top: cy - track_h / 2, right: l.slider.right, bottom: cy - track_h / 2 + track_h };
    fill(&track, 0x00404040);
    let filled = RECT { right: track.left + ((track.right - track.left) as f32 * volume) as i32, ..track };
    fill(&filled, 0x00F0F0F0);
    if hover == Some(Part::Slider) || DRAGGING.with(|c| c.get()) {
        let k = (6.0 * s) as i32;
        let x = filled.right;
        let white = CreateSolidBrush(COLORREF(0x00FFFFFF));
        let pb = SelectObject(mem, white);
        let pp = SelectObject(mem, GetStockObject(NULL_PEN));
        let _ = Ellipse(mem, x - k, cy - k, x + k, cy + k);
        SelectObject(mem, pp);
        SelectObject(mem, pb);
        let _ = DeleteObject(white);
    }
    // Tuck away (music keeps playing).
    if hover == Some(Part::Hide) {
        let r = RECT { left: l.hide.left + (4.0 * s) as i32, top: (5.0 * s) as i32, right: l.hide.right - (4.0 * s) as i32, bottom: h - (5.0 * s) as i32 };
        fill(&r, 0x00333333);
    }
    text("\u{E70E}", &l.hide, icons, 0x00E0E0E0, DT_CENTER);

    let _ = BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
    let _ = DeleteObject(ui);
    let _ = DeleteObject(icons);
}

fn redraw_header(hwnd: HWND) {
    let l = layout(hwnd);
    unsafe {
        let _ = InvalidateRect(hwnd, Some(&l.header), false);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pos = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        // The whole window is client area: no system title bar or frame is drawn.
        WM_NCCALCSIZE if wp.0 != 0 => LRESULT(0),
        WM_NCACTIVATE => DefWindowProcW(hwnd, msg, wp, LPARAM(-1)),
        WM_NCHITTEST => {
            let s = SCALE.with(|c| c.get());
            let (sx, sy) = pos();
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            let e = (EDGE * s) as i32;
            let (left, right, top, bottom) = (pt.x < e, pt.x >= r.right - e, pt.y < e, pt.y >= r.bottom - e);
            let hit = match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, _, _, _) => HTLEFT,
                (_, true, _, _) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ if pt.y < (HEADER * s) as i32 && part_at(hwnd, pt.x, pt.y).is_none() => HTCAPTION,
                _ => HTCLIENT,
            };
            LRESULT(hit as isize)
        }
        WM_GETMINMAXINFO => {
            let s = SCALE.with(|c| c.get());
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: (360.0 * s) as i32, y: (420.0 * s) as i32 };
            LRESULT(0)
        }
        WM_SIZE => {
            CONTROLLER.with(|c| {
                if let Some(c) = c.borrow().as_ref() {
                    let _ = c.SetBounds(web_bounds(hwnd));
                }
            });
            redraw_header(hwnd);
            LRESULT(0)
        }
        WM_MOVE => {
            CONTROLLER.with(|c| {
                if let Some(c) = c.borrow().as_ref() {
                    let _ = c.NotifyParentWindowPositionChanged();
                }
            });
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_header(hwnd, hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER if wp.0 == TIMER_SLIDE => {
            // Ease-out slide into place (10 frames).
            let (step, target) = SLIDING.with(|c| c.get());
            let step = step + 1;
            let s = SCALE.with(|c| c.get());
            let t = step as f32 / 10.0;
            let e = 1.0 - (1.0 - t).powi(3);
            let y = target - ((SLIDE * s) * (1.0 - e)) as i32;
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            let _ = SetWindowPos(hwnd, HWND::default(), r.left, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            SLIDING.with(|c| c.set((step, target)));
            if step >= 10 {
                let _ = KillTimer(hwnd, TIMER_SLIDE);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = pos();
            if DRAGGING.with(|c| c.get()) {
                apply_volume(volume_from_x(hwnd, x));
                redraw_header(hwnd);
                return LRESULT(0);
            }
            let part = part_at(hwnd, x, y);
            if part != HOVER.with(|c| c.get()) {
                HOVER.with(|c| c.set(part));
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                redraw_header(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if HOVER.with(|c| c.take()).is_some() {
                redraw_header(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pos();
            if part_at(hwnd, x, y) == Some(Part::Slider) {
                DRAGGING.with(|c| c.set(true));
                SetCapture(hwnd);
                apply_volume(volume_from_x(hwnd, x));
                redraw_header(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = pos();
            if DRAGGING.with(|c| c.replace(false)) {
                let _ = ReleaseCapture();
                redraw_header(hwnd);
            } else if part_at(hwnd, x, y) == Some(Part::Hide) {
                start_hide(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // Wheel over the header: volume.
            let delta = (wp.0 >> 16) as u16 as i16;
            apply_volume(VOLUME.with(|c| c.get()) + delta as f32 / 120.0 * 0.05);
            redraw_header(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            start_hide(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_HIDE => {
            hide_frame(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
