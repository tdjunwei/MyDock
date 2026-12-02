//! macOS-style app switcher (Alt+Tab): one icon per app, most recently used first, on a dark
//! frosted panel, with the selected app's name under it. A quick Alt+Tab tap switches to the
//! previous app without ever showing the panel (it only appears after a short delay).
//!
//! The keys come from the low-level keyboard hook (see `app::keyboard_hook`); the panel never
//! takes the focus, so the app in front keeps it until the switch.

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::bar::Bars;
use crate::comp::{self, color, v2, v3, Comp, Glass, Look};
use crate::config::BarStyle;
use crate::gfx::Gfx;

const CLASS: PCWSTR = w!("MyDock.Switcher");
/// Shows the panel (a release before it fires is a quick switch).
pub const TIMER_SHOW: usize = 1;
const SHOW_DELAY_MS: u32 = 120;
// Layout in DIPs.
const ICON: f32 = 64.0;
const CELL: f32 = 92.0;
const PAD: f32 = 16.0;
const LABEL: f32 = 30.0;

struct App {
    /// Its windows, front-most first.
    windows: Vec<HWND>,
    name: String,
}

pub struct Switcher {
    pub hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    _glass: Glass,
    highlight: SpriteVisual,
    label: CompositionDrawingSurface,
    icons: Vec<SpriteVisual>,
    apps: Vec<App>,
    sel: usize,
    shown: bool,
    /// Where the cursor rested when switching began, and whether it has moved since.
    cursor: POINT,
    moved: bool,
    s: f32,
    cell: f32,
    w: f32,
    h: f32,
}

/// The running apps, most recently used first.
fn collect_apps(recent: &[isize]) -> Vec<App> {
    let me = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    let mut out: Vec<(String, App)> = Vec::new();
    // Z-order alone puts always-on-top windows first: order by last activation, the window in
    // front first, then the never-seen ones by z-order.
    let front = unsafe { GetForegroundWindow() }.0 as isize;
    let mut list = crate::bar::task_windows();
    let rank = |h: &HWND| {
        let k = h.0 as isize;
        if k == front {
            0
        } else {
            recent.iter().position(|&r| r == k).map_or(usize::MAX, |i| i + 1)
        }
    };
    list.sort_by_key(rank);
    for h in list {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(h, Some(&mut pid));
        }
        if pid == me {
            continue;
        }
        let key = crate::bar::app_key(h).unwrap_or_else(|| format!("hwnd:{}", h.0 as isize));
        match out.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            Some((_, app)) => app.windows.push(h),
            None => {
                let name = crate::bar::app_label(h, &key);
                out.push((key, App { windows: vec![h], name }));
            }
        }
    }
    out.into_iter().map(|(_, a)| a).collect()
}

impl Switcher {
    /// Start switching: the next app (`forward`) or the last one. None if nothing runs.
    pub fn new(comp: &Comp, gfx: &Gfx, bars: &mut Bars, hinstance: HINSTANCE, forward: bool) -> Option<Self> {
        let apps = collect_apps(bars.recent());
        if apps.is_empty() {
            return None;
        }
        let n = apps.len();
        let sel = if forward { 1.min(n - 1) } else { n - 1 };
        unsafe {
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinstance, lpszClassName: CLASS, ..Default::default() };
            RegisterClassW(&wc);
            let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut info);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let s = dx as f32 / 96.0;
            let m = info.rcMonitor;
            let mw = (m.right - m.left) as f32;
            let pad = (PAD * s).round();
            // Many apps: smaller cells so the row still fits the screen.
            let cell = (CELL * s).min((mw - 80.0 * s - 2.0 * pad) / n as f32).floor().max(36.0 * s);
            let w = (n as f32 * cell + 2.0 * pad).round();
            let h = (pad + cell + LABEL * s + pad * 0.5).round();
            let x = m.left + ((mw - w) / 2.0) as i32;
            let y = m.top + (((m.bottom - m.top) as f32 - h) / 2.0) as i32;
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("MyDock Switcher"),
                WS_POPUP,
                x,
                y,
                w as i32,
                h as i32,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )
            .ok()?;
            comp::enable_host_backdrop(hwnd);
            let mut build = || -> Result<Self> {
                let c = &comp.compositor;
                let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
                let root = c.CreateContainerVisual()?;
                target.SetRoot(&root)?;
                let glass = Glass::new(comp, Look { style: BarStyle::Acrylic, transparency: 0.25 }, w, h, 22.0 * s, s, false)?;
                root.Children()?.InsertAtTop(&glass.root)?;
                let children = glass.root.Children()?;
                let highlight = comp.sprite_with_color(color(48, 255, 255, 255))?;
                highlight.SetSize(v2(cell - 6.0 * s, cell - 6.0 * s))?;
                comp.round_clip(&highlight.cast()?, 16.0 * s)?;
                children.InsertAtTop(&highlight)?;
                let icon = (ICON * s).min(cell * 0.72).round();
                let mut icons = Vec::new();
                for (i, app) in apps.iter().enumerate() {
                    let sprite = match bars.icon_for(app.windows[0]) {
                        Some(surface) => comp.sprite_with_surface(&surface)?,
                        None => comp.sprite_with_color(color(60, 255, 255, 255))?,
                    };
                    sprite.SetSize(v2(icon, icon))?;
                    sprite.SetOffset(v3(pad + i as f32 * cell + (cell - icon) / 2.0, pad + (cell - icon) / 2.0, 0.0))?;
                    children.InsertAtTop(&sprite)?;
                    icons.push(sprite);
                }
                let label = comp.surface(w, LABEL * s)?;
                let label_sprite = comp.sprite_with_surface(&label)?;
                label_sprite.SetSize(v2(w, LABEL * s))?;
                label_sprite.SetOffset(v3(0.0, pad + cell, 0.0))?;
                children.InsertAtTop(&label_sprite)?;
                Ok(Self { hwnd, _target: target, root, _glass: glass, highlight, label, icons, apps: Vec::new(), sel, shown: false, cursor: POINT::default(), moved: false, s, cell, w, h })
            };
            let mut me = match build() {
                Ok(me) => me,
                Err(_) => {
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };
            me.apps = apps;
            let _ = GetCursorPos(&mut me.cursor);
            me.place(gfx);
            let _ = me.highlight.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], 120).ok()?);
            SetTimer(hwnd, TIMER_SHOW, SHOW_DELAY_MS, None);
            Some(me)
        }
    }

    /// Show the panel (the keys are still held after the quick-switch delay).
    pub fn show(&mut self, comp: &Comp) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_SHOW);
        }
        if self.shown {
            return;
        }
        self.shown = true;
        if let Ok(v) = self.root.cast() {
            let _ = comp.animate_in(&v, self.w, self.h, self.s);
        }
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }

    /// Move the highlight to the selection and write its name under it.
    fn place(&self, gfx: &Gfx) {
        let s = self.s;
        let pad = (PAD * s).round();
        let _ = self.highlight.SetOffset(v3(pad + self.sel as f32 * self.cell + 3.0 * s, pad + 3.0 * s, 0.0));
        let Some(app) = self.apps.get(self.sel) else { return };
        let center = pad + (self.sel as f32 + 0.5) * self.cell;
        let text: Vec<u16> = app.name.encode_utf16().collect();
        let format = gfx.text_format("Segoe UI Variable Text", 13.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, false);
        // Centered under the icon; slid inward only as far as a long name needs near an edge.
        let edge = 4.0 * s;
        let room = self.w - 2.0 * edge;
        let width = match &format {
            Some(f) => unsafe {
                let mut m = DWRITE_TEXT_METRICS::default();
                match gfx.dwrite.CreateTextLayout(&text, f, room, 100.0) {
                    Ok(l) if l.GetMetrics(&mut m).is_ok() => m.widthIncludingTrailingWhitespace + 8.0 * s,
                    _ => room,
                }
            },
            None => room,
        }
        .min(room);
        let left = (center - width / 2.0).clamp(edge, self.w - edge - width);
        let right = left + width;
        let (lw, lh) = (self.w, LABEL * s);
        let _ = comp::draw(&self.label, |dc| unsafe {
            let _ = (lw, lh);
            let (Some(f), Ok(b)) = (&format, dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None)) else { return };
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let r = D2D_RECT_F { left, top: 0.0, right, bottom: lh - 6.0 * s };
            dc.DrawText(&text, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        });
    }

    /// Next / previous app (wrapping around).
    pub fn step(&mut self, gfx: &Gfx, forward: bool) {
        let n = self.apps.len();
        if n == 0 {
            return;
        }
        self.sel = if forward { (self.sel + 1) % n } else { (self.sel + n - 1) % n };
        self.place(gfx);
    }

    /// The mouse over the panel selects the app under it.
    pub fn hover(&mut self, gfx: &Gfx, x: f32) {
        // The panel popping up under a resting cursor also sends a move: only a real one selects.
        if !self.moved {
            let mut p = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut p);
            }
            if p == self.cursor {
                return;
            }
            self.moved = true;
        }
        let pad = (PAD * self.s).round();
        let i = ((x - pad) / self.cell).floor();
        if i >= 0.0 && (i as usize) < self.apps.len() && i as usize != self.sel {
            self.sel = i as usize;
            self.place(gfx);
        }
    }

    /// A click picks the app under it, moved or not.
    pub fn pick(&mut self, gfx: &Gfx, x: f32) {
        self.moved = true;
        self.hover(gfx, x);
    }

    /// Switch to the selected app (its front-most window).
    pub fn commit(self) {
        if let Some(h) = self.apps.get(self.sel).and_then(|a| a.windows.first().copied()) {
            crate::bar::bring_to_front(h);
        }
    }

    /// Q: quit the selected app (close its windows); it leaves the panel.
    pub fn quit_selected(&mut self, gfx: &Gfx) {
        self.act_on_selected(gfx, SC_CLOSE);
    }

    /// H: hide (minimize) the selected app.
    pub fn hide_selected(&mut self, gfx: &Gfx) {
        self.act_on_selected(gfx, SC_MINIMIZE);
    }

    fn act_on_selected(&mut self, gfx: &Gfx, command: u32) {
        let Some(app) = self.apps.get(self.sel) else { return };
        for &h in &app.windows {
            unsafe {
                let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0));
            }
        }
        if command == SC_CLOSE {
            // Gone from the row: its icon fades out, the rest keeps its place.
            if let Some(icon) = self.icons.get(self.sel) {
                let _ = icon.SetOpacity(0.25);
            }
        }
        self.place(gfx);
    }

    pub fn is_empty(&self) -> bool {
        self.apps.is_empty()
    }
}

impl Drop for Switcher {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(hwnd, None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => crate::app::switcher_event(hwnd, msg, wp, lp).unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp)),
    }
}
