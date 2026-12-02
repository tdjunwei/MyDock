//! Control Center (the menu bar's switches icon): Wi-Fi, Bluetooth, dark mode and power mode
//! tiles, display brightness and sound sliders, and the music that is playing.
//!
//! Radios (Windows.Devices.Radios) and monitor brightness (DDC/CI) answer slowly, so they are
//! read and set on short-lived helper threads.

use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, CLSCTX_INPROC_SERVER};

use crate::gfx::Gfx;
use crate::media::{Cmd, MediaInfo};
use crate::popup::Popup;

// Layout in DIPs.
const W: f32 = 324.0;
const PAD: f32 = 12.0;
const TILE_H: f32 = 58.0;
const SLIDER: f32 = 54.0;
const MEDIA_H: f32 = 64.0;
const FOOT: f32 = 36.0;
const UI_FONT: &str = "Segoe UI Variable Text";
const ICON_FONT: &str = "Segoe Fluent Icons";
const ACCENT: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.04, g: 0.52, b: 1.0, a: 1.0 };

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Spot {
    Wifi,
    Bluetooth,
    Dark,
    Power,
    Brightness,
    Volume,
    Mute,
    Prev,
    Play,
    Next,
    Settings,
}

pub enum Action {
    Nothing,
    Redraw,
    Close,
    /// A playback command for the island's media session.
    Media(Cmd),
}

#[derive(Clone, Copy, PartialEq)]
enum Power {
    Efficiency,
    Balanced,
    Performance,
}

const POWER_EFFICIENCY: GUID = GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);
const POWER_PERFORMANCE: GUID = GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238);

/// Windows' power mode (the overlay scheme, from powrprof.dll at run time).
fn power_fn(name: &[u8]) -> Option<unsafe extern "system" fn(*mut GUID) -> u32> {
    unsafe {
        let lib = windows::Win32::System::LibraryLoader::LoadLibraryW(w!("powrprof.dll")).ok()?;
        let f = windows::Win32::System::LibraryLoader::GetProcAddress(lib, windows::core::PCSTR(name.as_ptr()))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(*mut GUID) -> u32>(f))
    }
}

fn power_mode() -> Option<Power> {
    let get = power_fn(b"PowerGetEffectiveOverlayScheme\0")?;
    let mut g = GUID::zeroed();
    unsafe {
        if get(&mut g) != 0 {
            return None;
        }
    }
    Some(if g == POWER_EFFICIENCY {
        Power::Efficiency
    } else if g == POWER_PERFORMANCE {
        Power::Performance
    } else {
        Power::Balanced
    })
}

fn set_power_mode(p: Power) {
    let Some(set) = power_fn(b"PowerSetActiveOverlayScheme\0") else { return };
    let mut g = match p {
        Power::Efficiency => POWER_EFFICIENCY,
        Power::Balanced => GUID::zeroed(),
        Power::Performance => POWER_PERFORMANCE,
    };
    unsafe {
        set(&mut g);
    }
}

const PERSONALIZE: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");

fn dark_mode() -> bool {
    use windows::Win32::System::Registry::*;
    let mut v = 1u32;
    let mut size = 4u32;
    unsafe {
        let _ = RegGetValueW(HKEY_CURRENT_USER, PERSONALIZE, w!("AppsUseLightTheme"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut size));
    }
    v == 0
}

fn set_dark_mode(dark: bool) {
    use windows::Win32::System::Registry::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    let v: u32 = if dark { 0 } else { 1 };
    unsafe {
        for name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, PERSONALIZE, name, REG_DWORD.0, Some(&v as *const u32 as *const _), 4);
        }
        // Tell running apps (and Explorer) to switch.
        let topic = w!("ImmersiveColorSet");
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(topic.as_ptr() as isize), SMTO_ABORTIFHUNG, 200, None);
    }
}

/// Wi-Fi / Bluetooth radio state (None = no such radio), read on a helper thread.
fn radios() -> (Option<bool>, Option<bool>) {
    std::thread::spawn(|| {
        use windows::Devices::Radios::*;
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let read = || -> windows::core::Result<(Option<bool>, Option<bool>)> {
            let _ = Radio::RequestAccessAsync()?.get();
            let list = Radio::GetRadiosAsync()?.get()?;
            let (mut wifi, mut bt) = (None, None);
            for r in list {
                let on = r.State()? == RadioState::On;
                match r.Kind()? {
                    RadioKind::WiFi => wifi = Some(wifi.unwrap_or(false) || on),
                    RadioKind::Bluetooth => bt = Some(bt.unwrap_or(false) || on),
                    _ => {}
                }
            }
            Ok((wifi, bt))
        };
        read().unwrap_or((None, None))
    })
    .join()
    .unwrap_or((None, None))
}

/// Switch a radio (in the background).
pub fn set_radio(wifi: bool, on: bool) {
    std::thread::spawn(move || set_radio_now(wifi, on));
}

/// Switch a radio, waiting for it (on a helper thread: it blocks).
pub fn set_radio_now(wifi: bool, on: bool) {
    {
        use windows::Devices::Radios::*;
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let run = || -> windows::core::Result<()> {
            let _ = Radio::RequestAccessAsync()?.get();
            let kind = if wifi { RadioKind::WiFi } else { RadioKind::Bluetooth };
            for r in Radio::GetRadiosAsync()?.get()? {
                if r.Kind()? == kind {
                    let _ = r.SetStateAsync(if on { RadioState::On } else { RadioState::Off })?.get();
                }
            }
            Ok(())
        };
        let _ = run();
    }
}

/// The brightness (0..1) of the monitor at `pt`, if it takes DDC/CI commands.
fn brightness(pt: POINT) -> Option<f32> {
    std::thread::spawn(move || unsafe {
        use windows::Win32::Devices::Display::*;
        let mon = windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
        let mut n = 0u32;
        GetNumberOfPhysicalMonitorsFromHMONITOR(mon, &mut n).ok()?;
        let mut list = vec![PHYSICAL_MONITOR::default(); n.max(1) as usize];
        GetPhysicalMonitorsFromHMONITOR(mon, &mut list).ok()?;
        let (mut lo, mut cur, mut hi) = (0u32, 0u32, 0u32);
        let ok = GetMonitorBrightness(list[0].hPhysicalMonitor, &mut lo, &mut cur, &mut hi) != 0;
        let _ = DestroyPhysicalMonitors(&list);
        (ok && hi > lo).then(|| (cur - lo) as f32 / (hi - lo) as f32)
    })
    .join()
    .ok()
    .flatten()
}

fn set_brightness(pt: POINT, value: f32) {
    std::thread::spawn(move || unsafe {
        use windows::Win32::Devices::Display::*;
        let mon = windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
        let mut n = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(mon, &mut n).is_err() {
            return;
        }
        let mut list = vec![PHYSICAL_MONITOR::default(); n.max(1) as usize];
        if GetPhysicalMonitorsFromHMONITOR(mon, &mut list).is_err() {
            return;
        }
        for m in &list {
            let (mut lo, mut cur, mut hi) = (0u32, 0u32, 0u32);
            if GetMonitorBrightness(m.hPhysicalMonitor, &mut lo, &mut cur, &mut hi) != 0 && hi > lo {
                let v = lo + ((hi - lo) as f32 * value.clamp(0.0, 1.0)).round() as u32;
                SetMonitorBrightness(m.hPhysicalMonitor, v);
            }
        }
        let _ = DestroyPhysicalMonitors(&list);
    });
}

pub struct ControlCenter {
    pub popup: Popup,
    anchor: POINT,
    wifi: Option<bool>,
    bluetooth: Option<bool>,
    dark: bool,
    power: Option<Power>,
    brightness: Option<f32>,
    volume: f32,
    muted: bool,
    endpoint: Option<IAudioEndpointVolume>,
    media: Option<MediaInfo>,
    hover: Option<Spot>,
    /// The slider being dragged, and whether the mouse has moved since the press.
    drag: Option<Spot>,
    dragged: bool,
    /// What is on screen: tile on-ness (Wi-Fi, Bluetooth, dark, power) then brightness and
    /// volume; eased toward the state by `animate`.
    shown: std::cell::Cell<[f32; 6]>,
    /// A transition under way: (start, from, to); stepped by `tick`.
    anim: Option<(std::time::Instant, [f32; 6], [f32; 6])>,
}

/// Height for what it shows.
fn height(brightness: bool, media: bool) -> f32 {
    PAD + 2.0 * TILE_H + PAD + if brightness { SLIDER } else { 0.0 } + SLIDER + if media { MEDIA_H + PAD } else { 0.0 } + FOOT + 4.0
}

/// Gather the state; the popup rectangle hangs below `anchor` (kept on its screen).
pub fn prepare(anchor: POINT, s: f32, media: Option<MediaInfo>) -> (RECT, Prepared) {
    let (wifi, bluetooth) = radios();
    let bright = brightness(anchor);
    let media = media.filter(|m| !m.title.is_empty());
    let (w, h) = ((W * s).round() as i32, (height(bright.is_some(), media.is_some()) * s).round() as i32);
    let mut left = anchor.x - w + (60.0 * s) as i32;
    unsafe {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
            let margin = (8.0 * s) as i32;
            left = left.min(mi.rcMonitor.right - w - margin).max(mi.rcMonitor.left + margin);
        }
    }
    let top = anchor.y + (6.0 * s) as i32;
    (RECT { left, top, right: left + w, bottom: top + h }, Prepared { anchor, wifi, bluetooth, brightness: bright, media })
}

/// State read before the popup opens (see `prepare`).
pub struct Prepared {
    anchor: POINT,
    wifi: Option<bool>,
    bluetooth: Option<bool>,
    brightness: Option<f32>,
    media: Option<MediaInfo>,
}

impl ControlCenter {
    pub fn new(popup: Popup, p: Prepared) -> Self {
        let endpoint: Option<IAudioEndpointVolume> = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
                .and_then(|d| d.GetDefaultAudioEndpoint(eRender, eConsole))
                .and_then(|dev| dev.Activate(CLSCTX_ALL, None))
                .ok()
        };
        let (volume, muted) = endpoint
            .as_ref()
            .map(|e| unsafe { (e.GetMasterVolumeLevelScalar().unwrap_or(0.5), e.GetMute().map(|m| m.as_bool()).unwrap_or(false)) })
            .unwrap_or((0.5, false));
        Self {
            popup,
            anchor: p.anchor,
            wifi: p.wifi,
            bluetooth: p.bluetooth,
            dark: dark_mode(),
            power: power_mode(),
            brightness: p.brightness,
            volume,
            muted,
            endpoint,
            media: p.media,
            hover: None,
            drag: None,
            dragged: false,
            shown: std::cell::Cell::new([0.0; 6]),
            anim: None,
        }
        .settled()
    }

    fn settled(self) -> Self {
        self.shown.set(self.targets());
        self
    }

    /// Where the visuals are heading (see `shown`).
    fn targets(&self) -> [f32; 6] {
        let b = |on: bool| if on { 1.0 } else { 0.0 };
        [
            b(self.wifi == Some(true)),
            b(self.bluetooth == Some(true)),
            b(self.dark),
            b(self.power == Some(Power::Performance)),
            self.brightness.unwrap_or(0.0),
            if self.muted { 0.0 } else { self.volume },
        ]
    }

    /// Redraw, easing tiles and sliders over to the new state (≈160 ms). A slider being
    /// dragged follows the mouse at once. True while the transition runs: call `tick` every
    /// frame (from a timer, so each frame reaches the screen).
    pub fn animate(&mut self, gfx: &Gfx) -> bool {
        let to = self.targets();
        let mut from = self.shown.get();
        if self.drag.is_some() && self.dragged {
            from[4] = to[4];
            from[5] = to[5];
        }
        if from == to {
            self.anim = None;
            self.shown.set(to);
            self.draw(gfx);
            return false;
        }
        self.anim = Some((std::time::Instant::now(), from, to));
        self.tick(gfx)
    }

    /// One frame of the transition; false when it is over.
    pub fn tick(&mut self, gfx: &Gfx) -> bool {
        let Some((start, from, to)) = self.anim else { return false };
        let x = start.elapsed().as_secs_f32() / 0.16;
        let t = crate::util::ease_out(x);
        let mut cur = [0.0f32; 6];
        for i in 0..6 {
            cur[i] = from[i] + (to[i] - from[i]) * t;
        }
        self.shown.set(cur);
        self.draw(gfx);
        if x >= 1.0 {
            self.anim = None;
        }
        self.anim.is_some()
    }

    fn rects(&self) -> Vec<(Spot, D2D_RECT_F)> {
        let s = self.popup.s;
        let w = self.popup.w;
        let mut out = Vec::new();
        let tile_w = (w - 3.0 * PAD * s) / 2.0;
        for (k, spot) in [Spot::Wifi, Spot::Bluetooth, Spot::Dark, Spot::Power].into_iter().enumerate() {
            let (col, row) = ((k % 2) as f32, (k / 2) as f32);
            let left = PAD * s + col * (tile_w + PAD * s);
            let top = PAD * s + row * (TILE_H * s + PAD * s / 2.0);
            out.push((spot, D2D_RECT_F { left, top, right: left + tile_w, bottom: top + TILE_H * s }));
        }
        let mut y = (PAD + 2.0 * TILE_H + PAD) * s;
        let track = |y: f32| D2D_RECT_F { left: PAD * s, top: y + 22.0 * s, right: w - PAD * s, bottom: y + 46.0 * s };
        if self.brightness.is_some() {
            out.push((Spot::Brightness, track(y)));
            y += SLIDER * s;
        }
        let vol = track(y);
        out.push((Spot::Mute, D2D_RECT_F { right: vol.left + 30.0 * s, ..vol }));
        out.push((Spot::Volume, D2D_RECT_F { left: vol.left + 30.0 * s, ..vol }));
        y += SLIDER * s;
        if self.media.is_some() {
            let top = y + 4.0 * s;
            let bottom = top + MEDIA_H * s;
            let cy = (top + bottom) / 2.0;
            for (k, spot) in [Spot::Prev, Spot::Play, Spot::Next].into_iter().enumerate() {
                let right = w - PAD * s - 8.0 * s - (2 - k) as f32 * 36.0 * s;
                out.push((spot, D2D_RECT_F { left: right - 34.0 * s, top: cy - 17.0 * s, right, bottom: cy + 17.0 * s }));
            }
            y = bottom + PAD * s;
        }
        out.push((Spot::Settings, D2D_RECT_F { left: 8.0 * s, top: y, right: w - 8.0 * s, bottom: y + FOOT * s }));
        out
    }

    fn at(&self, x: f32, y: f32) -> Option<Spot> {
        self.rects().into_iter().find(|(sp, r)| {
            let enabled = match sp {
                Spot::Wifi => self.wifi.is_some(),
                Spot::Bluetooth => self.bluetooth.is_some(),
                Spot::Power => self.power.is_some(),
                _ => true,
            };
            enabled && x >= r.left && x < r.right && y >= r.top - 4.0 && y < r.bottom + 4.0
        }).map(|(sp, _)| sp)
    }

    fn set_slider(&mut self, spot: Spot, x: f32) {
        let Some((_, r)) = self.rects().into_iter().find(|(sp, _)| *sp == spot) else { return };
        let v = ((x - r.left) / (r.right - r.left)).clamp(0.0, 1.0);
        match spot {
            Spot::Volume => {
                self.volume = v;
                if let Some(e) = &self.endpoint {
                    unsafe {
                        let _ = e.SetMasterVolumeLevelScalar(v, std::ptr::null());
                        if self.muted && v > 0.0 {
                            let _ = e.SetMute(false, std::ptr::null());
                            self.muted = false;
                        }
                    }
                }
            }
            Spot::Brightness => self.brightness = Some(v),
            _ => {}
        }
    }

    pub fn on_mouse_down(&mut self, hwnd: HWND, x: f32, y: f32) -> Action {
        match self.at(x, y) {
            Some(sp @ (Spot::Volume | Spot::Brightness)) => {
                self.drag = Some(sp);
                self.dragged = false;
                unsafe {
                    windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
                }
                self.set_slider(sp, x);
                Action::Redraw
            }
            _ => Action::Nothing,
        }
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> Action {
        if let Some(sp) = self.drag {
            self.dragged = true;
            self.set_slider(sp, x);
            return Action::Redraw;
        }
        let h = self.at(x, y);
        if h != self.hover {
            self.hover = h;
            return Action::Redraw;
        }
        Action::Nothing
    }

    pub fn on_click(&mut self, x: f32, y: f32) -> Action {
        if let Some(sp) = self.drag.take() {
            unsafe {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            }
            if sp == Spot::Brightness {
                if let Some(v) = self.brightness {
                    set_brightness(self.anchor, v);
                }
            }
            return Action::Redraw;
        }
        match self.at(x, y) {
            Some(Spot::Wifi) => {
                let on = !self.wifi.unwrap_or(false);
                self.wifi = Some(on);
                set_radio(true, on);
                Action::Redraw
            }
            Some(Spot::Bluetooth) => {
                let on = !self.bluetooth.unwrap_or(false);
                self.bluetooth = Some(on);
                set_radio(false, on);
                Action::Redraw
            }
            Some(Spot::Dark) => {
                self.dark = !self.dark;
                set_dark_mode(self.dark);
                Action::Redraw
            }
            Some(Spot::Power) => {
                let next = match self.power {
                    Some(Power::Efficiency) => Power::Balanced,
                    Some(Power::Balanced) => Power::Performance,
                    _ => Power::Efficiency,
                };
                set_power_mode(next);
                self.power = power_mode().or(Some(next));
                Action::Redraw
            }
            Some(Spot::Mute) => {
                self.muted = !self.muted;
                if let Some(e) = &self.endpoint {
                    unsafe {
                        let _ = e.SetMute(self.muted, std::ptr::null());
                    }
                }
                Action::Redraw
            }
            Some(Spot::Prev) => Action::Media(Cmd::Prev),
            Some(Spot::Play) => {
                if let Some(m) = &mut self.media {
                    m.playing = !m.playing;
                }
                Action::Media(Cmd::PlayPause)
            }
            Some(Spot::Next) => Action::Media(Cmd::Next),
            Some(Spot::Settings) => {
                // Windows' quick settings has the rest (Bluetooth devices, cast, accessibility…).
                crate::bar::open_quick_settings();
                Action::Close
            }
            _ => Action::Nothing,
        }
    }

    pub fn on_wheel(&mut self, delta: i16) -> Action {
        let v = (self.volume + if delta > 0 { 0.04 } else { -0.04 }).clamp(0.0, 1.0);
        self.volume = v;
        if let Some(e) = &self.endpoint {
            unsafe {
                let _ = e.SetMasterVolumeLevelScalar(v, std::ptr::null());
            }
        }
        Action::Redraw
    }

    pub fn draw(&self, gfx: &Gfx) {
        let s = self.popup.s;
        let w = self.popup.w;
        let rects = self.rects();
        let fmt = |family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(family, size * s, weight, align, false);
        let bold = fmt(UI_FONT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
        let small = fmt(UI_FONT, 11.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
        let label = fmt(UI_FONT, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
        let glyph = fmt(ICON_FONT, 16.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER);
        let glyph_small = fmt(ICON_FONT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER);
        let tr = crate::i18n::tr;
        let on_off = |on: Option<bool>| match on {
            Some(true) => tr("开"),
            Some(false) => tr("关"),
            None => tr("不可用"),
        };
        let power_name = match self.power {
            Some(Power::Efficiency) => tr("节能"),
            Some(Power::Balanced) => tr("平衡"),
            Some(Power::Performance) => tr("最佳性能"),
            None => tr("不可用"),
        };
        let tiles: [(Spot, &str, &str, String, bool); 4] = [
            (Spot::Wifi, "\u{E701}", tr("Wi‑Fi"), on_off(self.wifi).to_string(), self.wifi == Some(true)),
            (Spot::Bluetooth, "\u{E702}", tr("蓝牙"), on_off(self.bluetooth).to_string(), self.bluetooth == Some(true)),
            (Spot::Dark, "\u{E708}", tr("深色模式"), on_off(Some(self.dark)).to_string(), self.dark),
            (Spot::Power, "\u{E945}", tr("电源模式"), power_name.to_string(), self.power == Some(Power::Performance)),
        ];
        let (hover, volume, muted, brightness) = (self.hover, self.volume, self.muted, self.brightness);
        let shown = self.shown.get();
        let media = self.media.clone();
        let slider_names = (tr("显示器"), tr("声音"));
        let settings_label = tr("更多设置…");
        let _ = self.popup.redraw(|dc| unsafe {
            dc.Clear(None);
            let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
            let white = |a: f32| brush(D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a });
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
                if let (Some(f), Some(b)) = (f, brush(c)) {
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
            let rect_of = |spot: Spot| rects.iter().find(|(sp, _)| *sp == spot).map(|(_, r)| *r);
            let round = |r: D2D_RECT_F, rad: f32, b: &Option<ID2D1SolidColorBrush>| {
                if let Some(b) = b {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad }, b);
                }
            };
            // Tiles: a round icon (blue when on), the name and the state.
            for (k, (spot, icon, name, state, _)) in tiles.iter().enumerate() {
                let Some(r) = rect_of(*spot) else { continue };
                round(r, 12.0 * s, &white(if hover == Some(*spot) { 0.16 } else { 0.10 }));
                let d = 30.0 * s;
                let (cx, cy) = (r.left + 10.0 * s + d / 2.0, (r.top + r.bottom) / 2.0);
                let disc = D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: d / 2.0, radiusY: d / 2.0 };
                // Off (faint white) blending into on (accent) as it switches.
                let t = shown[k];
                let mix = |a: f32, b: f32| a + (b - a) * t;
                if let Some(b) = brush(D2D1_COLOR_F { r: mix(1.0, ACCENT.r), g: mix(1.0, ACCENT.g), b: mix(1.0, ACCENT.b), a: mix(0.16, ACCENT.a) }) {
                    dc.FillEllipse(&disc, &b);
                }
                text(icon, &glyph_small, D2D_RECT_F { left: cx - d / 2.0, top: cy - d / 2.0, right: cx + d / 2.0, bottom: cy + d / 2.0 }, ink(0.95));
                let tx = r.left + 10.0 * s + d + 10.0 * s;
                text(name, &bold, D2D_RECT_F { left: tx, top: r.top + 9.0 * s, right: r.right - 6.0 * s, bottom: cy + 1.0 * s }, ink(0.95));
                text(state, &small, D2D_RECT_F { left: tx, top: cy, right: r.right - 6.0 * s, bottom: r.bottom - 9.0 * s }, ink(0.6));
            }
            // Sliders: name above, then a pill filled to the value with its icon inside.
            let slider = |track: D2D_RECT_F, name: &str, icon: &str, value: f32| {
                text(name, &label, D2D_RECT_F { left: track.left + 2.0 * s, top: track.top - 22.0 * s, right: track.right, bottom: track.top - 2.0 * s }, ink(0.85));
                let rad = (track.bottom - track.top) / 2.0;
                round(track, rad, &white(0.14));
                let fill_w = (track.right - track.left - 2.0 * rad) * value.clamp(0.0, 1.0) + 2.0 * rad;
                round(D2D_RECT_F { right: track.left + fill_w, ..track }, rad, &white(0.9));
                text(icon, &glyph_small, D2D_RECT_F { right: track.left + 2.0 * rad + 4.0 * s, ..track }, D2D1_COLOR_F { r: 0.25, g: 0.25, b: 0.28, a: 1.0 });
            };
            if let (Some(r), Some(_)) = (rect_of(Spot::Brightness), brightness) {
                slider(r, slider_names.0, "\u{E706}", shown[4]);
            }
            if let (Some(m), Some(v)) = (rect_of(Spot::Mute), rect_of(Spot::Volume)) {
                let track = D2D_RECT_F { left: m.left, ..v };
                let icon = if muted || volume <= 0.001 { "\u{E74F}" } else { "\u{E767}" };
                slider(track, slider_names.1, icon, shown[5]);
            }
            // Now playing: title, artist and the transport buttons.
            if let (Some(m), Some(play)) = (&media, rect_of(Spot::Play)) {
                let top = play.top - (MEDIA_H * s - 34.0 * s) / 2.0;
                let card = D2D_RECT_F { left: PAD * s, top, right: w - PAD * s, bottom: top + MEDIA_H * s };
                round(card, 12.0 * s, &white(0.10));
                let text_right = rect_of(Spot::Prev).map_or(card.right, |r| r.left) - 6.0 * s;
                let cy = (card.top + card.bottom) / 2.0;
                text(&m.title, &bold, D2D_RECT_F { left: card.left + 14.0 * s, top: card.top + 10.0 * s, right: text_right, bottom: cy + 1.0 * s }, ink(0.95));
                text(&m.artist, &small, D2D_RECT_F { left: card.left + 14.0 * s, top: cy, right: text_right, bottom: card.bottom - 10.0 * s }, ink(0.6));
                for (spot, icon) in [(Spot::Prev, "\u{E892}"), (Spot::Play, if m.playing { "\u{E769}" } else { "\u{E768}" }), (Spot::Next, "\u{E893}")] {
                    if let Some(r) = rect_of(spot) {
                        if hover == Some(spot) {
                            round(r, 8.0 * s, &white(0.14));
                        }
                        text(icon, &glyph, r, ink(0.92));
                    }
                }
            }
            if let Some(r) = rect_of(Spot::Settings) {
                if hover == Some(Spot::Settings) {
                    round(r, 8.0 * s, &white(0.12));
                }
                text(settings_label, &bold, D2D_RECT_F { left: r.left + 10.0 * s, ..r }, ink(0.85));
            }
        });
    }
}
