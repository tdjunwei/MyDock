//! Wi-Fi and battery for the menu bar: the Wi-Fi signal (WLAN API), a Wi-Fi menu that lists
//! nearby networks and joins known ones, and a battery menu.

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

/// The Wi-Fi state for the menu bar: None = no wireless adapter, Some(None) = not connected,
/// Some(Some(bars 0..=4)).
pub fn wifi_status() -> Option<Option<u8>> {
    let wlan = Wlan::open()?;
    let ifaces = wlan.interfaces();
    if ifaces.is_empty() {
        return None;
    }
    Some(ifaces.iter().find_map(|g| wlan.connection(g)).map(|(_, q)| bars(q)))
}

struct Network {
    ssid: String,
    quality: u32,
    secured: bool,
    connected: bool,
    profile: Option<String>,
    iface: GUID,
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

/// Wi-Fi menu: the connected network, nearby ones (known ones join directly; others open
/// Windows' network flyout, which asks for the password), and the Wi-Fi settings.
pub fn wifi_menu(owner: HWND, anchor: POINT) {
    const SETTINGS: usize = 1;
    const MORE: usize = 2;
    const BASE: usize = 100;
    let Some(wlan) = Wlan::open() else {
        super::launch_target("ms-settings:network-wifi");
        return;
    };
    let nets = networks(&wlan);
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let header = crate::util::wide(crate::i18n::tr("Wi‑Fi"));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(header.as_ptr()));
        if nets.is_empty() {
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &crate::i18n::h("没有找到网络"));
        }
        for (k, n) in nets.iter().enumerate() {
            let lock = if n.secured { "  🔒" } else { "" };
            let signal = ["▂", "▂▄", "▂▄▆", "▂▄▆█", "▂▄▆█"][bars(n.quality) as usize];
            let label = crate::util::wide(format!("{}{lock}\t{signal}", n.ssid.replace('&', "&&")));
            let flags = if n.connected { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, BASE + k, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MORE, &crate::i18n::h("其他网络…"));
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, &crate::i18n::h("Wi‑Fi 设置…"));
        let _ = SetForegroundWindow(owner);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_TOPALIGN | TPM_CENTERALIGN, anchor.x, anchor.y, 0, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    match cmd {
        SETTINGS => super::launch_target("ms-settings:network-wifi"),
        MORE => super::launch_target("ms-availablenetworks:"),
        c if c >= BASE => {
            let Some(n) = nets.get(c - BASE) else { return };
            if n.connected {
                return;
            }
            match &n.profile {
                Some(profile) => {
                    let name = crate::util::wide(profile);
                    let params = WLAN_CONNECTION_PARAMETERS { wlanConnectionMode: wlan_connection_mode_profile, strProfile: PCWSTR(name.as_ptr()), ..Default::default() };
                    unsafe {
                        WlanConnect(wlan.0, &n.iface, &params, None);
                    }
                }
                // A new network needs its password: Windows' own flyout asks for it.
                None => super::launch_target("ms-availablenetworks:"),
            }
        }
        _ => {}
    }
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
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_TOPALIGN | TPM_CENTERALIGN, anchor.x, anchor.y, 0, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    if cmd == SETTINGS {
        super::launch_target("ms-settings:batterysaver");
    }
}
