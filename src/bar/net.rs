//! Network and battery for the menu bar: what carries traffic (cable or Wi-Fi, with its
//! signal), a Wi-Fi menu that switches Wi-Fi, lists nearby networks and joins known ones, and a
//! battery menu.

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::NetworkManagement::WiFi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// An open WLAN client handle, closed when dropped.
struct Wlan(HANDLE);

impl Wlan {
    fn open() -> Option<Self> {
        let (mut version, mut handle) = (0u32, HANDLE::default());
        unsafe { (WlanOpenHandle(2, None, &mut version, &mut handle) == 0).then_some(Self(handle)) }
    }

    /// The wireless adapters.
    fn interfaces(&self) -> Vec<GUID> {
        let mut out = Vec::new();
        unsafe {
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            if WlanEnumInterfaces(self.0, None, &mut list) != 0 || list.is_null() {
                return out;
            }
            let n = (*list).dwNumberOfItems as usize;
            let first = (*list).InterfaceInfo.as_ptr();
            for k in 0..n {
                out.push((*first.add(k)).InterfaceGuid);
            }
            WlanFreeMemory(list as *const _);
        }
        out
    }

    /// The connected network on an adapter: (SSID, signal 0-100).
    fn connection(&self, guid: &GUID) -> Option<(String, u32)> {
        unsafe {
            let mut size = 0u32;
            let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
            if WlanQueryInterface(self.0, guid, wlan_intf_opcode_current_connection, None, &mut size, &mut data, None) != 0 || data.is_null() {
                return None;
            }
            let attrs = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
            let result = (attrs.isState == wlan_interface_state_connected).then(|| {
                let a = &attrs.wlanAssociationAttributes;
                (ssid(&a.dot11Ssid), a.wlanSignalQuality)
            });
            WlanFreeMemory(data as *const _);
            result
        }
    }

    /// Whether an adapter's radio is on (off when switched off in software or by a hardware
    /// switch).
    fn radio_on(&self, guid: &GUID) -> Option<bool> {
        unsafe {
            let mut size = 0u32;
            let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
            if WlanQueryInterface(self.0, guid, wlan_intf_opcode_radio_state, None, &mut size, &mut data, None) != 0 || data.is_null() {
                return None;
            }
            let st = &*(data as *const WLAN_RADIO_STATE);
            let n = (st.dwNumberOfPhys as usize).min(st.PhyRadioState.len());
            let on = st.PhyRadioState[..n]
                .iter()
                .any(|p| p.dot11SoftwareRadioState == dot11_radio_state_on && p.dot11HardwareRadioState == dot11_radio_state_on);
            WlanFreeMemory(data as *const _);
            Some(on)
        }
    }

    /// Whether any adapter's radio is on (None = no adapter).
    fn any_radio_on(&self) -> Option<bool> {
        let ifaces = self.interfaces();
        (!ifaces.is_empty()).then(|| ifaces.iter().any(|g| self.radio_on(g).unwrap_or(true)))
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        unsafe {
            WlanCloseHandle(self.0, None);
        }
    }
}

fn ssid(s: &DOT11_SSID) -> String {
    let n = (s.uSSIDLength as usize).min(32);
    String::from_utf8_lossy(&s.ucSSID[..n]).into_owned()
}

fn bars(quality: u32) -> u8 {
    match quality {
        80.. => 4,
        60..=79 => 3,
        40..=59 => 2,
        20..=39 => 1,
        _ => 0,
    }
}

/// How this PC is online, for the menu bar.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Net {
    /// Through a cable (or any adapter that is not Wi-Fi).
    Wired,
    /// Through Wi-Fi, with its signal (bars 0..=4).
    Wifi(u8),
    /// Offline, with Wi-Fi switched off.
    WifiOff,
    /// Offline.
    Offline,
}

/// The adapter that carries traffic to the internet: Some(true) = Wi-Fi, Some(false) =
/// another one (Ethernet, ...), None = no route out.
fn route_is_wifi() -> Option<bool> {
    use windows::Win32::NetworkManagement::IpHelper::{GetBestInterfaceEx, GetIfEntry2, MIB_IF_ROW2};
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN};
    const IF_TYPE_IEEE80211: u32 = 71;
    unsafe {
        let mut addr = SOCKADDR_IN { sin_family: AF_INET, ..Default::default() };
        // Any public address: only the routing table is asked, nothing is sent.
        addr.sin_addr.S_un.S_addr = u32::from_ne_bytes([1, 1, 1, 1]);
        let mut index = 0u32;
        if GetBestInterfaceEx(&addr as *const _ as *const SOCKADDR, &mut index) != 0 {
            return None;
        }
        let mut row = MIB_IF_ROW2 { InterfaceIndex: index, ..Default::default() };
        if GetIfEntry2(&mut row).0 != 0 {
            return Some(false);
        }
        Some(row.Type == IF_TYPE_IEEE80211)
    }
}

/// Whether Windows sees a way to the internet (its own connectivity test, NCSI): false on a
/// network without internet access or behind a sign-in page not yet filled in. None when
/// Windows can't be asked.
pub fn has_internet() -> Option<bool> {
    use windows::Win32::Networking::NetworkListManager::*;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    unsafe {
        let nlm: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL).ok()?;
        let c = nlm.GetConnectivity().ok()?;
        Some(c.0 & (NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0) != 0)
    }
}

/// The network state for the menu bar.
pub fn net_status() -> Net {
    let wlan = Wlan::open();
    let signal = || wlan.as_ref().and_then(|w| w.interfaces().iter().find_map(|g| w.connection(g)).map(|(_, q)| bars(q)));
    match route_is_wifi() {
        Some(true) => Net::Wifi(signal().unwrap_or(0)),
        Some(false) => Net::Wired,
        None => match signal() {
            Some(b) => Net::Wifi(b),
            None if wlan.as_ref().and_then(|w| w.any_radio_on()) == Some(false) => Net::WifiOff,
            None => Net::Offline,
        },
    }
}

struct Network {
    ssid: String,
    quality: u32,
    secured: bool,
    connected: bool,
    profile: Option<String>,
    iface: GUID,
    /// How it signs in and encrypts (DOT11_AUTH_ALGORITHM, DOT11_CIPHER_ALGORITHM).
    auth: i32,
    cipher: i32,
}

/// Nearby networks, strongest first (one entry per name; the connected one first).
fn networks(wlan: &Wlan) -> Vec<Network> {
    let mut out: Vec<Network> = Vec::new();
    for iface in wlan.interfaces() {
        unsafe {
            let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
            if WlanGetAvailableNetworkList(wlan.0, &iface, 0, None, &mut list) != 0 || list.is_null() {
                continue;
            }
            let n = (*list).dwNumberOfItems as usize;
            let first = (*list).Network.as_ptr();
            for k in 0..n {
                let net = &*first.add(k);
                let name = ssid(&net.dot11Ssid);
                if name.is_empty() {
                    continue;
                }
                let profile_len = net.strProfileName.iter().position(|&c| c == 0).unwrap_or(0);
                let entry = Network {
                    ssid: name,
                    quality: net.wlanSignalQuality,
                    secured: net.bSecurityEnabled.as_bool(),
                    connected: net.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
                    profile: (net.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0 && profile_len > 0).then(|| String::from_utf16_lossy(&net.strProfileName[..profile_len])),
                    iface,
                    auth: net.dot11DefaultAuthAlgorithm.0,
                    cipher: net.dot11DefaultCipherAlgorithm.0,
                };
                match out.iter_mut().find(|e| e.ssid == entry.ssid) {
                    Some(e) => {
                        // Keep the best of the duplicates (profile / connected / signal).
                        e.connected |= entry.connected;
                        e.quality = e.quality.max(entry.quality);
                        if e.profile.is_none() {
                            e.profile = entry.profile;
                        }
                    }
                    None => out.push(entry),
                }
            }
            WlanFreeMemory(list as *const _);
            // Ask for a fresh scan for next time.
            let _ = WlanScan(wlan.0, &iface, None, None, None);
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.quality.cmp(&a.quality)));
    out.truncate(14);
    out
}

/// The Wi-Fi menu is open right now.
static MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Work was started on the menu's behalf (switching, scanning): refresh it when done.
static SCAN_WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Wi-Fi is being switched: 1 = on, 2 = off (the switch shows where it is going).
static SWITCHING: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// When the menu last asked for a scan (not again and again while nothing is found).
static LAST_SCAN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// Window and message to post when the work is done (see `scanned`).
static WAKE: std::sync::Mutex<(isize, u32)> = std::sync::Mutex::new((0, 0));

thread_local! {
    /// The networks the open menu lists (its items' ids index them, from BASE).
    static SHOWN: std::cell::RefCell<Vec<Network>> = const { std::cell::RefCell::new(Vec::new()) };
}

const SETTINGS: usize = 1;
const MORE: usize = 2;
const TOGGLE: usize = 3;
const NETWORK: usize = 4;
const REFRESH: usize = 5;
/// While the Wi-Fi menu stays open it scans again this often.
const RESCAN_SECS: u64 = 15;
const BASE: usize = 100;

/// On a helper thread: switch Wi-Fi (`turn`), scan for networks when it is on, then post the
/// wake message so the open menu shows the result (see `scanned`).
fn work_then_wake(turn: Option<bool>) {
    use std::sync::atomic::Ordering;
    let wake = WAKE.lock().map(|w| *w).unwrap_or((0, 0));
    SCAN_WANTED.store(true, Ordering::SeqCst);
    SWITCHING.store(
        match turn {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        },
        Ordering::SeqCst,
    );
    if let Ok(mut t) = LAST_SCAN.lock() {
        *t = Some(std::time::Instant::now());
    }
    std::thread::spawn(move || {
        let wait = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
        if let Some(on) = turn {
            crate::control::set_radio_now(true, on);
            // The adapter needs a moment to follow.
            for _ in 0..20 {
                wait(250);
                if Wlan::open().and_then(|w| w.any_radio_on()) == Some(on) {
                    break;
                }
            }
        }
        // Switched: show the new state now; with Wi-Fi on, scan and show again when done.
        if turn.is_some() {
            SWITCHING.store(0, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(HWND(wake.0 as *mut _), wake.1, WPARAM(0), LPARAM(0));
            }
        }
        if turn != Some(false) {
            if turn == Some(true) {
                wait(800);
            }
            if let Some(wlan) = Wlan::open() {
                for iface in wlan.interfaces() {
                    unsafe {
                        let _ = WlanScan(wlan.0, &iface, None, None, None);
                    }
                }
            }
            // Windows takes a few seconds to finish a scan.
            wait(3500);
            SCAN_WANTED.store(true, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(HWND(wake.0 as *mut _), wake.1, WPARAM(0), LPARAM(0));
            }
        }
    });
}

/// Work the menu started is done: refresh the open Wi-Fi menu in place.
pub fn scanned() {
    use std::sync::atomic::Ordering;
    if !SCAN_WANTED.swap(false, Ordering::SeqCst) {
        return;
    }
    if MENU_OPEN.load(Ordering::SeqCst) {
        crate::menu::replace(wifi_items());
    }
}

/// Signal glyph (Segoe Fluent Icons) for 0..=4 bars.
fn wifi_glyph(bars: u8) -> char {
    match bars {
        0 | 1 => '\u{E872}',
        2 => '\u{E873}',
        3 => '\u{E874}',
        _ => '\u{E701}',
    }
}

/// The Wi-Fi menu's rows for the current state (and remember the networks listed).
fn wifi_items() -> Vec<crate::menu::Item> {
    use crate::i18n::tr;
    use crate::menu::Item;
    use std::sync::atomic::Ordering;
    let wlan = Wlan::open();
    let radio = wlan.as_ref().and_then(|w| w.any_radio_on());
    let switching = SWITCHING.load(Ordering::SeqCst);
    let nets = match (&wlan, radio) {
        (Some(w), Some(true)) if switching != 2 => networks(w),
        _ => Vec::new(),
    };
    // Nothing seen yet (Wi-Fi just came on): scan, and fill the menu in when done.
    let recent = LAST_SCAN.lock().ok().and_then(|t| *t).is_some_and(|t| t.elapsed().as_secs() < 10);
    if radio == Some(true) && nets.is_empty() && !recent && !SCAN_WANTED.load(Ordering::SeqCst) {
        work_then_wake(None);
    }
    let busy = SCAN_WANTED.load(Ordering::SeqCst);
    let on = match switching {
        1 => true,
        2 => false,
        _ => radio == Some(true),
    };

    let mut items: Vec<Item> = Vec::new();
    match radio {
        None => items.push(Item::header(tr("Wi‑Fi"))),
        // With Wi-Fi on: a refresh button beside the switch, turning while a scan runs.
        Some(_) if on && switching == 0 => items.push(Item::switch(TOGGLE, tr("Wi‑Fi"), on).with_refresh(REFRESH, busy)),
        Some(_) => items.push(Item::switch(TOGGLE, tr("Wi‑Fi"), on).enabled(switching == 0)),
    }
    if route_is_wifi() == Some(false) {
        items.push(Item::separator());
        items.push(Item::header(tr("以太网")));
        items.push(Item::badge(0, tr("已连接"), '\u{E839}', true, None).enabled(false));
    }
    match radio {
        None => items.push(Item::note(tr("没有 Wi‑Fi 网卡"))),
        _ if switching == 1 => items.push(Item::note(tr("正在打开 Wi‑Fi…"))),
        Some(true) if on => {
            let entry = |k: usize, n: &Network| Item::badge(BASE + k, n.ssid.clone(), wifi_glyph(bars(n.quality)), n.connected, n.secured.then_some('\u{E72E}'));
            let known: Vec<usize> = (0..nets.len()).filter(|&k| nets[k].connected || nets[k].profile.is_some()).collect();
            let other: Vec<usize> = (0..nets.len()).filter(|k| !known.contains(k)).collect();
            if !known.is_empty() {
                items.push(Item::separator());
                items.push(Item::header(tr("已知网络")));
                items.extend(known.iter().map(|&k| entry(k, &nets[k])));
            }
            items.push(Item::separator());
            items.push(Item::header(tr("其他网络")));
            if nets.is_empty() {
                items.push(Item::note(tr(if busy { "正在搜索网络…" } else { "没有找到网络" })));
            }
            items.extend(other.iter().map(|&k| entry(k, &nets[k])));
            items.push(Item::action(MORE, tr("其他…")));
        }
        _ => {}
    }
    items.push(Item::separator());
    if radio.is_some() {
        items.push(Item::action(SETTINGS, tr("Wi‑Fi 设置…")));
    }
    items.push(Item::action(NETWORK, tr("网络设置…")));
    SHOWN.with(|s| *s.borrow_mut() = nets);
    items
}

/// Wi-Fi menu, like macOS's: a Wi-Fi switch, the wired connection, known networks (join
/// directly) and other ones (Windows' own flyout asks for their password), and the settings.
/// Flipping the switch keeps the menu open and updates it in place; so do finished scans
/// (`wake` is posted, see `scanned`).
pub fn wifi_menu(owner: HWND, anchor: POINT, wake: (isize, u32)) {
    use crate::menu::{HAlign, VAlign};
    use std::sync::atomic::Ordering;
    if let Ok(mut w) = WAKE.lock() {
        *w = wake;
    }
    unsafe {
        let _ = SetForegroundWindow(owner);
    }
    MENU_OPEN.store(true, Ordering::SeqCst);
    // Scan again now and then while the menu stays open (it updates in place).
    std::thread::spawn(|| {
        let mut waited = 0;
        while MENU_OPEN.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_secs(1));
            waited += 1;
            if waited >= RESCAN_SECS && MENU_OPEN.load(Ordering::SeqCst) && !SCAN_WANTED.load(Ordering::SeqCst) && Wlan::open().and_then(|w| w.any_radio_on()) == Some(true) {
                waited = 0;
                work_then_wake(None);
            }
        }
    });
    let cmd = crate::menu::track_live(owner, wifi_items(), anchor, HAlign::Center, VAlign::Top, &mut |id| {
        if id == REFRESH {
            if !SCAN_WANTED.load(Ordering::SeqCst) {
                work_then_wake(None);
            }
            return Some(wifi_items());
        }
        if id != TOGGLE {
            return None;
        }
        let on = Wlan::open().and_then(|w| w.any_radio_on()) == Some(true);
        work_then_wake(Some(!on));
        Some(wifi_items())
    });
    MENU_OPEN.store(false, Ordering::SeqCst);
    // Closed: finished work no longer has a menu to fill.
    SCAN_WANTED.store(false, Ordering::SeqCst);
    let nets = SHOWN.with(|s| std::mem::take(&mut *s.borrow_mut()));
    match cmd {
        SETTINGS => super::launch_target("ms-settings:network-wifi"),
        NETWORK => super::launch_target("ms-settings:network"),
        MORE => super::launch_target("ms-availablenetworks:"),
        c if c >= BASE => {
            let Some(n) = nets.get(c - BASE) else { return };
            if n.connected {
                return;
            }
            match (&n.profile, Wlan::open()) {
                (Some(profile), Some(wlan)) => {
                    let name = crate::util::wide(profile);
                    let params = WLAN_CONNECTION_PARAMETERS { wlanConnectionMode: wlan_connection_mode_profile, strProfile: PCWSTR(name.as_ptr()), ..Default::default() };
                    unsafe {
                        WlanConnect(wlan.0, &n.iface, &params, None);
                    }
                }
                // A new network: ask for its password here (personal / open networks);
                // Windows' own flyout for the rest (enterprise sign-in).
                (None, Some(wlan)) => {
                    if !join_new(&wlan, n) {
                        super::launch_target("ms-availablenetworks:");
                    }
                }
                _ => super::launch_target("ms-availablenetworks:"),
            }
        }
        _ => {}
    }
}

/// Join a network without a profile: ask for its password in a glass prompt, save a profile
/// and connect. False: not a kind this can join (Windows' flyout should). A wrong password
/// leaves no profile behind, so the next try asks again.
fn join_new(wlan: &Wlan, n: &Network) -> bool {
    // DOT11_AUTH_ALGORITHM: 1 open, 4 WPA-PSK, 7 WPA2-PSK (RSNA PSK), 9 WPA3-SAE.
    let auth = match (n.secured, n.auth) {
        (false, 1) => "open",
        (true, 4) => "WPAPSK",
        (true, 7) => "WPA2PSK",
        (true, 9) => "WPA3SAE",
        _ => return false,
    };
    // DOT11_CIPHER_ALGORITHM: 0 none, 2 TKIP, 4 CCMP (AES).
    let cipher = match (auth, n.cipher) {
        ("open", _) => "none",
        (_, 2) => "TKIP",
        _ => "AES",
    };
    let key = if auth == "open" {
        String::new()
    } else {
        // WPA passphrases are 8 to 63 characters (or 64 hex digits): ask again when shorter.
        let mut title = crate::i18n::fill(crate::i18n::tr("输入「{}」的密码"), &[&n.ssid]);
        let pass = loop {
            let Some(pass) = crate::menu::prompt_secret(&title) else { return true };
            if pass.chars().count() >= 8 {
                break pass;
            }
            title = crate::i18n::tr("密码至少要 8 个字符").to_string();
        };
        format!("<sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>", xml_escape(&pass))
    };
    let name = xml_escape(&n.ssid);
    let xml = format!(
        "<?xml version=\"1.0\"?><WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\"><name>{name}</name>\
         <SSIDConfig><SSID><name>{name}</name></SSID></SSIDConfig><connectionType>ESS</connectionType><connectionMode>auto</connectionMode>\
         <MSM><security><authEncryption><authentication>{auth}</authentication><encryption>{cipher}</encryption><useOneX>false</useOneX></authEncryption>{key}</security></MSM></WLANProfile>"
    );
    let xml_w = crate::util::wide(&xml);
    let profile_w = crate::util::wide(&n.ssid);
    let mut reason = 0u32;
    unsafe {
        if WlanSetProfile(wlan.0, &n.iface, 0, PCWSTR(xml_w.as_ptr()), PCWSTR::null(), true, None, &mut reason) != 0 {
            return false;
        }
        let params = WLAN_CONNECTION_PARAMETERS { wlanConnectionMode: wlan_connection_mode_profile, strProfile: PCWSTR(profile_w.as_ptr()), ..Default::default() };
        WlanConnect(wlan.0, &n.iface, &params, None);
    }
    // Not connected after a while (a wrong password): drop the profile, so the next
    // click asks for the password again.
    let (ssid, iface) = (n.ssid.clone(), n.iface);
    std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Some(w) = Wlan::open() else { return };
            if w.connection(&iface).is_some_and(|(s, _)| s == ssid) {
                return;
            }
        }
        if let Some(w) = Wlan::open() {
            let name = crate::util::wide(&ssid);
            unsafe {
                WlanDeleteProfile(w.0, &iface, PCWSTR(name.as_ptr()), None);
            }
        }
    });
    true
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// Battery menu: charge, power source and time left, and the battery settings.
pub fn battery_menu(owner: HWND, anchor: POINT) {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    const SETTINGS: usize = 1;
    let mut st = SYSTEM_POWER_STATUS::default();
    unsafe {
        if GetSystemPowerStatus(&mut st).is_err() {
            return;
        }
    }
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let grey = |text: String| {
            let w = crate::util::wide(text);
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(w.as_ptr()));
        };
        grey(crate::i18n::fill(crate::i18n::tr("电池 {}%"), &[&st.BatteryLifePercent.min(100)]));
        let source = if st.ACLineStatus == 1 { crate::i18n::tr("电源：电源适配器") } else { crate::i18n::tr("电源：电池") };
        grey(source.to_string());
        // Seconds left, or u32::MAX when unknown (always while charging).
        if st.ACLineStatus != 1 && st.BatteryLifeTime != u32::MAX {
            let mins = st.BatteryLifeTime / 60;
            grey(crate::i18n::fill(crate::i18n::tr("剩余 {}:{}"), &[&(mins / 60), &format!("{:02}", mins % 60)]));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, &crate::i18n::h("电池设置…"));
        let _ = SetForegroundWindow(owner);
        let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_TOPALIGN | TPM_CENTERALIGN, anchor.x, anchor.y, 0, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    if cmd == SETTINGS {
        super::launch_target("ms-settings:batterysaver");
    }
}
