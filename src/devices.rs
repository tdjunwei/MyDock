//! Battery levels of wireless input devices (mouse, keyboard, headset, gamepad), any brand.
//!
//! Four best-effort sources, each read on the calling thread (call `read_all` off the UI thread):
//! - **Windows' own Bluetooth battery** — the per-devnode property Settings › Bluetooth shows,
//!   read with SetupAPI and grouped by container (one physical device has several devnodes).
//! - **XInput** pads (Xbox controllers and anything that emulates one).
//! - **Standard HID**: a Battery Strength / State of Charge value in an input or feature report.
//! - **Logitech HID++ 2.0** over the vendor collections (receivers and direct devices): the
//!   Unified Battery, Battery Status or Battery Voltage feature, plus the device's name and type.
//!   G HUB talks on the same collections, so replies are matched by device / feature / software id.
//!
//! Every failure just skips that source or device; nothing here panics.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::UI::Input::XboxController::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind { Mouse, Keyboard, Headset, Gamepad, Other }

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// Stable key for this device across reads (e.g. "bt:<instance id>", "hidpp:<path>:<slot>", "xinput:0").
    pub key: String,
    /// Display name ("MX Master 3", "Xbox Controller"…).
    pub name: String,
    pub kind: DeviceKind,
    /// 0..=100, None when the device is connected but reports no level (e.g. some XInput pads).
    pub level: Option<u8>,
    pub charging: bool,
    /// Asleep / unreachable right now; `level` is the last one seen.
    pub asleep: bool,
}

const MAX_DEVICES: usize = 8;
const LOGITECH_VID: u16 = 0x046D;
/// Total time HID++ may spend across all receivers / devices.
const HIDPP_BUDGET: Duration = Duration::from_millis(1600);
/// Time to wait for one HID++ reply.
const HIDPP_REPLY: Duration = Duration::from_millis(400);

/// Read every wireless device's battery now (blocking, can take up to ~2 s: call it off the UI thread).
/// `previous` is the last result, used to keep the last level of a device that went to sleep.
pub fn read_all(previous: &[Device]) -> Vec<Device> {
    let mut out = hidpp_devices(previous);
    out.extend(hid_devices());
    // Windows often knows the same Bluetooth device the protocols above already found.
    for d in bluetooth_devices() {
        if !out.iter().any(|o| o.name.eq_ignore_ascii_case(&d.name)) {
            out.push(d);
        }
    }
    out.extend(xinput_devices());
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| seen.insert(d.key.clone()));
    out.sort_by(|a, b| a.asleep.cmp(&b.asleep).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out.truncate(MAX_DEVICES);
    out
}

/// Guess the kind from a name, if it says.
fn kind_from_name(name: &str) -> Option<DeviceKind> {
    let n = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&["mouse", "trackball", "mx master", "mx anywhere"]) {
        Some(DeviceKind::Mouse)
    } else if has(&["keyboard", "keys"]) {
        Some(DeviceKind::Keyboard)
    } else if has(&["headset", "headphone", "buds", "earbuds", "airpods", "earphone"]) {
        Some(DeviceKind::Headset)
    } else if has(&["controller", "gamepad", "joy-con", "dualsense", "dualshock"]) {
        Some(DeviceKind::Gamepad)
    } else {
        None
    }
}

// ---------------------------------------------------------------- SetupAPI helpers

/// An open device information set, destroyed on drop.
struct DevInfo(HDEVINFO);

impl Drop for DevInfo {
    fn drop(&mut self) {
        unsafe { let _ = SetupDiDestroyDeviceInfoList(self.0); }
    }
}

/// A kernel handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { let _ = CloseHandle(self.0); }
        }
    }
}

fn prop_raw(set: HDEVINFO, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<(DEVPROPTYPE, Vec<u8>)> {
    unsafe {
        let mut ty = DEVPROPTYPE(0);
        let mut size = 0u32;
        let _ = SetupDiGetDevicePropertyW(set, data, key, &mut ty, None, Some(&mut size), 0);
        if size == 0 || size > 4096 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        SetupDiGetDevicePropertyW(set, data, key, &mut ty, Some(&mut buf), None, 0).ok()?;
        Some((ty, buf))
    }
}

fn prop_string(set: HDEVINFO, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<String> {
    let (ty, buf) = prop_raw(set, data, key)?;
    if ty != DEVPROP_TYPE_STRING {
        return None;
    }
    let wide: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let s = from_wide(&wide);
    (!s.is_empty()).then_some(s)
}

fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end]).trim().to_string()
}

fn device_id(devinst: u32) -> Option<String> {
    let mut buf = [0u16; 512];
    let r = unsafe { CM_Get_Device_IDW(devinst, &mut buf, 0) };
    (r == CR_SUCCESS).then(|| from_wide(&buf))
}

// ---------------------------------------------------------------- 1. Windows Bluetooth battery

/// `{104EA319-6EE2-4701-BD47-8DDBF425BBE5}, 2`: battery percent Windows keeps for Bluetooth devices.
const DEVPKEY_BLUETOOTH_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5),
    pid: 2,
};

/// Container id meaning "no container".
const NULL_CONTAINER: &str = "00000000-0000-0000-ffff-ffffffffffff";

#[derive(Default)]
struct Container {
    level: Option<u8>,
    battery_name: Option<String>,
    /// Name of the main BTHENUM\DEV_ / BTHLE\DEV_ node: exactly the device's name.
    main_name: Option<String>,
    classes: Vec<String>,
}

/// Bluetooth devices whose battery level Windows knows.
fn bluetooth_devices() -> Vec<Device> {
    let Ok(set) = (unsafe { SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES | DIGCF_PRESENT) }) else {
        return Vec::new();
    };
    let set = DevInfo(set);
    let mut containers: HashMap<String, Container> = HashMap::new();
    let mut order = Vec::new();
    let mut i = 0;
    loop {
        let mut data = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut data) }.is_err() {
            break;
        }
        i += 1;
        let level = prop_raw(set.0, &data, &DEVPKEY_BLUETOOTH_BATTERY)
            .filter(|(ty, b)| *ty == DEVPROP_TYPE_BYTE && !b.is_empty())
            .map(|(_, b)| b[0].min(100));
        let name = || {
            prop_string(set.0, &data, &DEVPKEY_Device_FriendlyName)
                .or_else(|| prop_string(set.0, &data, &DEVPKEY_NAME))
                .or_else(|| prop_string(set.0, &data, &DEVPKEY_Device_DeviceDesc))
        };
        let container = prop_raw(set.0, &data, &DEVPKEY_Device_ContainerId)
            .filter(|(ty, b)| *ty == DEVPROP_TYPE_GUID && b.len() == 16)
            .map(|(_, b)| guid_string(&b))
            .filter(|g| g != NULL_CONTAINER);
        let key = match (container, level) {
            (Some(c), _) => c,
            // No container: only a node with a level counts, keyed by its name.
            (None, Some(_)) => match name() {
                Some(n) => format!("name:{n}"),
                None => continue,
            },
            (None, None) => continue,
        };
        // Every container is collected: its main node may come before the one with the level.
        let entry = containers.entry(key.clone()).or_insert_with(|| { order.push(key.clone()); Container::default() });
        if let Some(l) = level {
            entry.level = Some(l);
            if entry.battery_name.is_none() {
                entry.battery_name = name();
            }
        }
        let id = device_id(data.DevInst).unwrap_or_default().to_uppercase();
        if entry.main_name.is_none() && (id.starts_with("BTHENUM\\DEV_") || id.starts_with("BTHLE\\DEV_")) {
            entry.main_name = name();
        }
        if let Some(c) = prop_string(set.0, &data, &DEVPKEY_Device_Class) {
            entry.classes.push(c.to_lowercase());
        }
    }
    let mut out = Vec::new();
    for key in order {
        let Some(c) = containers.remove(&key) else { continue };
        let Some(level) = c.level else { continue };
        let Some(name) = c.main_name.or(c.battery_name) else { continue };
        let has = |s: &str| c.classes.iter().any(|k| k == s);
        let kind = kind_from_name(&name).unwrap_or(if has("audioendpoint") || has("media") {
            DeviceKind::Headset
        } else if has("mouse") {
            DeviceKind::Mouse
        } else if has("keyboard") {
            DeviceKind::Keyboard
        } else {
            DeviceKind::Other
        });
        out.push(Device { key: format!("bt:{key}"), name, kind, level: Some(level), charging: false, asleep: false });
    }
    out
}

fn guid_string(b: &[u8]) -> String {
    let d1 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let d2 = u16::from_le_bytes([b[4], b[5]]);
    let d3 = u16::from_le_bytes([b[6], b[7]]);
    let tail: String = b[10..16].iter().map(|x| format!("{x:02x}")).collect();
    format!("{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{tail}", b[8], b[9])
}

// ---------------------------------------------------------------- 2. XInput

fn xinput_devices() -> Vec<Device> {
    let mut out = Vec::new();
    for i in 0..4u32 {
        let mut state = XINPUT_STATE::default();
        if unsafe { XInputGetState(i, &mut state) } != 0 {
            continue;
        }
        let mut info = XINPUT_BATTERY_INFORMATION::default();
        if unsafe { XInputGetBatteryInformation(i, BATTERY_DEVTYPE_GAMEPAD, &mut info) } != 0 {
            continue;
        }
        if info.BatteryType == BATTERY_TYPE_WIRED {
            continue;
        }
        let level = if info.BatteryType == BATTERY_TYPE_UNKNOWN || info.BatteryType == BATTERY_TYPE_DISCONNECTED {
            None
        } else {
            Some(match info.BatteryLevel {
                BATTERY_LEVEL_EMPTY => 5,
                BATTERY_LEVEL_LOW => 25,
                BATTERY_LEVEL_MEDIUM => 60,
                _ => 100,
            })
        };
        let name = if i == 0 { "Xbox Controller".to_string() } else { format!("Xbox Controller {}", i + 1) };
        out.push(Device { key: format!("xinput:{i}"), name, kind: DeviceKind::Gamepad, level, charging: false, asleep: false });
    }
    out
}

// ---------------------------------------------------------------- HID enumeration

struct HidIf {
    /// Null-terminated device path.
    path: Vec<u16>,
    /// Instance id of the parent devnode: shared by all collections of one interface.
    parent: String,
}

fn hid_interfaces() -> Vec<HidIf> {
    let guid = unsafe { HidD_GetHidGuid() };
    let Ok(set) = (unsafe { SetupDiGetClassDevsW(Some(&guid), PCWSTR::null(), None, DIGCF_DEVICEINTERFACE | DIGCF_PRESENT) }) else {
        return Vec::new();
    };
    let set = DevInfo(set);
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let mut ifd = SP_DEVICE_INTERFACE_DATA { cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
        if unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &guid, i, &mut ifd) }.is_err() {
            break;
        }
        i += 1;
        let mut size = 0u32;
        unsafe { let _ = SetupDiGetDeviceInterfaceDetailW(set.0, &ifd, None, 0, Some(&mut size), None); }
        if size < 8 || size > 8192 {
            continue;
        }
        // u64 storage keeps the detail struct aligned.
        let mut buf = vec![0u64; (size as usize + 7) / 8];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        let mut data = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        let ok = unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(set.0, &ifd, Some(detail), size, None, Some(&mut data)).is_ok()
        };
        if !ok {
            continue;
        }
        let chars = (size as usize - 4) / 2;
        let wide = unsafe { std::slice::from_raw_parts((detail as *const u8).add(4) as *const u16, chars) };
        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let mut path = wide[..end].to_vec();
        path.push(0);
        let mut parent = 0u32;
        let parent = if unsafe { CM_Get_Parent(&mut parent, data.DevInst, 0) } == CR_SUCCESS {
            device_id(parent).unwrap_or_default()
        } else {
            String::new()
        };
        let parent = if parent.is_empty() { from_wide(&path) } else { parent };
        out.push(HidIf { path, parent });
    }
    out
}

fn open_hid(path: &[u16], overlapped: bool) -> Option<Owned> {
    let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { FILE_FLAGS_AND_ATTRIBUTES(0) };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    for access in [GENERIC_READ.0 | GENERIC_WRITE.0, 0] {
        if let Ok(h) = unsafe { CreateFileW(PCWSTR(path.as_ptr()), access, share, None, OPEN_EXISTING, flags, None) } {
            return Some(Owned(h));
        }
    }
    None
}

/// Preparsed data, freed on drop.
struct Preparsed(PHIDP_PREPARSED_DATA);

impl Drop for Preparsed {
    fn drop(&mut self) {
        unsafe { let _ = HidD_FreePreparsedData(self.0); }
    }
}

/// Vendor / product id, top-level caps and preparsed data of an open HID handle.
fn hid_info(h: HANDLE) -> Option<(HIDD_ATTRIBUTES, HIDP_CAPS, Preparsed)> {
    unsafe {
        let mut attr = HIDD_ATTRIBUTES { Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
        if !HidD_GetAttributes(h, &mut attr).as_bool() {
            return None;
        }
        let mut pp = PHIDP_PREPARSED_DATA::default();
        if !HidD_GetPreparsedData(h, &mut pp).as_bool() {
            return None;
        }
        let pp = Preparsed(pp);
        let mut caps = HIDP_CAPS::default();
        if HidP_GetCaps(pp.0, &mut caps) != HIDP_STATUS_SUCCESS {
            return None;
        }
        Some((attr, caps, pp))
    }
}

fn product_string(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 128];
    let ok = unsafe { HidD_GetProductString(h, buf.as_mut_ptr() as *mut _, (buf.len() * 2) as u32) };
    let s = from_wide(&buf);
    (ok.as_bool() && !s.is_empty()).then_some(s)
}

// ---------------------------------------------------------------- 3. Standard HID battery

/// Devices (other than Logitech) that expose a battery value in their HID reports.
fn hid_devices() -> Vec<Device> {
    struct Found { name: Option<String>, level: Option<u8>, kind: Option<DeviceKind> }
    let mut groups: HashMap<String, Found> = HashMap::new();
    let mut order = Vec::new();
    for itf in hid_interfaces() {
        let Some(h) = open_hid(&itf.path, false) else { continue };
        let Some((attr, caps, pp)) = hid_info(h.0) else { continue };
        if attr.VendorID == LOGITECH_VID || caps.UsagePage == 0x84 || caps.UsagePage == 0x85 {
            continue;
        }
        let g = groups.entry(itf.parent.clone()).or_insert_with(|| {
            order.push(itf.parent.clone());
            Found { name: None, level: None, kind: None }
        });
        let top_kind = match (caps.UsagePage, caps.Usage) {
            (0x01, 0x02) => Some(DeviceKind::Mouse),
            (0x01, 0x06) => Some(DeviceKind::Keyboard),
            (0x01, 0x04) | (0x01, 0x05) => Some(DeviceKind::Gamepad),
            (0x0B, 0x05) => Some(DeviceKind::Headset),
            _ => None,
        };
        // Mouse wins over the keyboard collection many mice also have.
        if g.kind.is_none() || top_kind == Some(DeviceKind::Mouse) {
            g.kind = top_kind.or(g.kind);
        }
        if g.level.is_none() {
            g.level = hid_battery(h.0, &caps, &pp);
        }
        if g.name.is_none() {
            g.name = product_string(h.0);
        }
    }
    order.into_iter().filter_map(|key| {
        let g = groups.remove(&key)?;
        let level = g.level?;
        let name = g.name.unwrap_or_else(|| "Wireless device".to_string());
        let kind = kind_from_name(&name).or(g.kind).unwrap_or(DeviceKind::Other);
        Some(Device { key: format!("hid:{key}"), name, kind, level: Some(level), charging: false, asleep: false })
    }).collect()
}

/// Look for a battery usage among the input and feature values and read it.
fn hid_battery(h: HANDLE, caps: &HIDP_CAPS, pp: &Preparsed) -> Option<u8> {
    for (ty, count, len) in [
        (HidP_Feature, caps.NumberFeatureValueCaps, caps.FeatureReportByteLength),
        (HidP_Input, caps.NumberInputValueCaps, caps.InputReportByteLength),
    ] {
        if count == 0 || len == 0 {
            continue;
        }
        let mut vcaps = vec![HIDP_VALUE_CAPS::default(); count as usize];
        let mut n = count;
        if unsafe { HidP_GetValueCaps(ty, vcaps.as_mut_ptr(), &mut n, pp.0) } != HIDP_STATUS_SUCCESS {
            continue;
        }
        for vc in vcaps.iter().take(n as usize) {
            let usage = unsafe {
                if vc.IsRange.as_bool() { vc.Anonymous.Range.UsageMin } else { vc.Anonymous.NotRange.Usage }
            };
            let wanted = matches!((vc.UsagePage, usage), (0x06, 0x20) | (0x85, 0x66) | (0x85, 0x65));
            if !wanted {
                continue;
            }
            let mut report = vec![0u8; len as usize];
            report[0] = vc.ReportID;
            let got = unsafe {
                if ty == HidP_Feature {
                    HidD_GetFeature(h, report.as_mut_ptr() as *mut _, len as u32)
                } else {
                    HidD_GetInputReport(h, report.as_mut_ptr() as *mut _, len as u32)
                }
            };
            if !got.as_bool() {
                continue;
            }
            let mut value = 0u32;
            let st = unsafe { HidP_GetUsageValue(ty, vc.UsagePage, vc.LinkCollection, usage, &mut value, pp.0, &report) };
            if st != HIDP_STATUS_SUCCESS {
                continue;
            }
            let (min, max) = (vc.LogicalMin as i64, vc.LogicalMax as i64);
            let v = value as i64;
            let pct = if max > min { (v - min) * 100 / (max - min) } else { v };
            return Some(pct.clamp(0, 100) as u8);
        }
    }
    None
}

// ---------------------------------------------------------------- 4. Logitech HID++ 2.0

/// Receivers whose paired devices sit at indexes 1..=6.
const RECEIVERS: [u16; 10] = [0xC52B, 0xC532, 0xC534, 0xC539, 0xC53A, 0xC53F, 0xC547, 0xC548, 0xC541, 0xC545];
const SW_ID: u8 = 0x0B;

#[derive(Debug)]
enum Fail {
    /// HID++ error code (1.0 or 2.0).
    Error(u8),
    Timeout,
}

/// One HID collection with an overlapped read kept in flight.
struct Chan {
    h: Owned,
    ev: Owned,
    ov: OVERLAPPED,
    buf: Vec<u8>,
    pending: bool,
}

impl Chan {
    fn open(path: &[u16]) -> Option<Box<Chan>> {
        let h = open_hid(path, true)?;
        let (_, caps, _) = hid_info(h.0)?;
        let ev = Owned(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?);
        let len = (caps.InputReportByteLength as usize).max(20);
        Some(Box::new(Chan { h, ev, ov: OVERLAPPED::default(), buf: vec![0; len], pending: false }))
    }

    /// Make sure a read is in flight.
    fn post(&mut self) -> bool {
        if self.pending {
            return true;
        }
        self.ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
        let r = unsafe { ReadFile(self.h.0, Some(&mut self.buf), None, Some(&mut self.ov)) };
        // Finished at once or pending: either way the event gets signalled.
        self.pending = r.is_ok() || r.as_ref().err().is_some_and(|e| e.code() == ERROR_IO_PENDING.to_hresult());
        self.pending
    }

    /// The finished read's report (call once the event is signalled).
    fn take(&mut self) -> Option<Vec<u8>> {
        self.pending = false;
        let mut n = 0u32;
        unsafe { GetOverlappedResult(self.h.0, &self.ov, &mut n, false) }.ok()?;
        Some(self.buf[..(n as usize).min(self.buf.len())].to_vec())
    }
}

impl Drop for Chan {
    fn drop(&mut self) {
        if self.pending {
            // The buffer must outlive the read: cancel and wait for it to finish.
            unsafe {
                let _ = CancelIo(self.h.0);
                let mut n = 0u32;
                let _ = GetOverlappedResult(self.h.0, &self.ov, &mut n, true);
            }
        }
    }
}

/// HID++ link to one receiver or device: writes on the long collection (short if there's none),
/// reads from both since 1.0 errors come back short.
struct Hidpp {
    chans: Vec<Box<Chan>>,
    long: bool,
    out_len: usize,
    deadline: Instant,
}

impl Hidpp {
    fn request(&mut self, dev: u8, feat: u8, func: u8, params: &[u8]) -> Result<[u8; 16], Fail> {
        let fsw = (func << 4) | SW_ID;
        let mut msg = vec![0u8; self.out_len];
        msg[0] = if self.long { 0x11 } else { 0x10 };
        msg[1] = dev;
        msg[2] = feat;
        msg[3] = fsw;
        for (i, p) in params.iter().enumerate() {
            if let Some(b) = msg.get_mut(4 + i) {
                *b = *p;
            }
        }
        let now = Instant::now();
        if now >= self.deadline {
            return Err(Fail::Timeout);
        }
        let until = (now + HIDPP_REPLY).min(self.deadline);
        for c in self.chans.iter_mut() {
            c.post();
        }
        if !self.write(&msg) {
            return Err(Fail::Timeout);
        }
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::Timeout);
            }
            let events: Vec<HANDLE> = self.chans.iter().filter(|c| c.pending).map(|c| c.ev.0).collect();
            if events.is_empty() {
                return Err(Fail::Timeout);
            }
            let w = unsafe { WaitForMultipleObjects(&events, false, left.as_millis() as u32) };
            let idx = w.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
            if idx >= events.len() {
                return Err(Fail::Timeout);
            }
            let Some(chan) = self.chans.iter_mut().filter(|c| c.pending).nth(idx) else {
                return Err(Fail::Timeout);
            };
            let report = chan.take();
            chan.post();
            let Some(r) = report else { continue };
            if r.len() < 7 || r[1] != dev {
                continue;
            }
            if (r[2] == 0xFF || r[2] == 0x8F) && r[3] == feat && r[4] == fsw {
                return Err(Fail::Error(r[5]));
            }
            if r[2] == feat && r[3] == fsw {
                let mut out = [0u8; 16];
                for (o, b) in out.iter_mut().zip(&r[4..]) {
                    *o = *b;
                }
                return Ok(out);
            }
        }
    }

    fn write(&mut self, msg: &[u8]) -> bool {
        let Some(chan) = self.chans.first() else { return false };
        let Ok(ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else { return false };
        let ev = Owned(ev);
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let h = chan.h.0;
        unsafe {
            let r = WriteFile(h, Some(msg), None, Some(&mut ov));
            if let Err(e) = r {
                if e.code() != ERROR_IO_PENDING.to_hresult() {
                    return false;
                }
            }
            if WaitForSingleObject(ev.0, 300) != WAIT_OBJECT_0 {
                let _ = CancelIo(h);
            }
            let mut n = 0u32;
            GetOverlappedResult(h, &ov, &mut n, true).is_ok()
        }
    }

    /// Index of a feature, None when the device lacks it.
    fn feature(&mut self, dev: u8, id: u16) -> Result<Option<u8>, Fail> {
        let r = self.request(dev, 0x00, 0, &[(id >> 8) as u8, id as u8])?;
        Ok((r[0] != 0).then_some(r[0]))
    }
}

/// Logitech devices on every receiver / direct HID++ link.
fn hidpp_devices(previous: &[Device]) -> Vec<Device> {
    // Group the vendor collections by interface: (long path, short path, product id).
    let mut groups: HashMap<String, (Option<Vec<u16>>, Option<Vec<u16>>, u16)> = HashMap::new();
    let mut order = Vec::new();
    for itf in hid_interfaces() {
        let Some(h) = open_hid(&itf.path, false) else { continue };
        let Some((attr, caps, _)) = hid_info(h.0) else { continue };
        if attr.VendorID != LOGITECH_VID || !(caps.UsagePage == 0xFF00 || caps.UsagePage == 0xFF43) {
            continue;
        }
        let g = groups.entry(itf.parent.clone()).or_insert_with(|| {
            order.push(itf.parent.clone());
            (None, None, attr.ProductID)
        });
        match caps.Usage & 0xFF {
            0x02 => g.0 = Some(itf.path),
            0x01 => g.1 = Some(itf.path),
            _ => {}
        }
    }
    let deadline = Instant::now() + HIDPP_BUDGET;
    let mut out = Vec::new();
    for parent in order {
        let Some((long, short, pid)) = groups.remove(&parent) else { continue };
        // The write channel goes first: long when it opens, else short.
        let long = long.and_then(|p| Chan::open(&p));
        let is_long = long.is_some();
        let chans: Vec<Box<Chan>> = long.into_iter().chain(short.and_then(|p| Chan::open(&p))).collect();
        if chans.is_empty() {
            continue;
        }
        let mut link = Hidpp { chans, long: is_long, out_len: if is_long { 20 } else { 7 }, deadline };
        let direct = hidpp_slot(&mut link, 0xFF, &parent, previous, &mut out);
        if !direct || RECEIVERS.contains(&pid) {
            for dev in 1..=6u8 {
                hidpp_slot(&mut link, dev, &parent, previous, &mut out);
            }
        }
    }
    out
}

/// Read one device index; returns whether something answered there.
fn hidpp_slot(link: &mut Hidpp, dev: u8, parent: &str, previous: &[Device], out: &mut Vec<Device>) -> bool {
    let key = format!("hidpp:{parent}:{dev}");
    match hidpp_read(link, dev) {
        Ok(Some((name, kind, level, charging))) => {
            out.push(Device { key, name, kind, level: Some(level), charging, asleep: false });
            true
        }
        Ok(None) => true,
        // 0x08: nothing paired in this slot any more.
        Err(Fail::Error(0x08)) => false,
        Err(_) => {
            if let Some(p) = previous.iter().find(|p| p.key == key) {
                out.push(Device { asleep: true, charging: false, ..p.clone() });
            }
            false
        }
    }
}

/// Name, kind, level and charging of a HID++ 2.0 device; None for one without a battery.
fn hidpp_read(link: &mut Hidpp, dev: u8) -> Result<Option<(String, DeviceKind, u8, bool)>, Fail> {
    // Ping (root getProtocolVersion): HID++ 1.0 devices answer with an error.
    let v = link.request(dev, 0x00, 1, &[0, 0, 0x5A])?;
    if v[0] < 2 {
        return Ok(None);
    }
    let battery = if let Some(i) = link.feature(dev, 0x1004)? {
        let r = link.request(dev, i, 1, &[])?;
        let level = if r[0] > 0 {
            r[0]
        } else if r[1] & 0x08 != 0 {
            100
        } else if r[1] & 0x04 != 0 {
            60
        } else if r[1] & 0x02 != 0 {
            20
        } else {
            5
        };
        Some((level.min(100), matches!(r[2], 1 | 2)))
    } else if let Some(i) = link.feature(dev, 0x1000)? {
        let r = link.request(dev, i, 0, &[])?;
        Some((r[0].min(100), matches!(r[2], 1 | 2 | 4)))
    } else if let Some(i) = link.feature(dev, 0x1001)? {
        let r = link.request(dev, i, 0, &[])?;
        let mv = u16::from_be_bytes([r[0], r[1]]);
        Some((voltage_percent(mv), r[2] & 0x80 != 0))
    } else {
        None
    };
    let Some((level, charging)) = battery else { return Ok(None) };
    let (mut name, mut kind) = (String::new(), None);
    if let Ok(Some(i)) = link.feature(dev, 0x0005) {
        if let Ok(r) = link.request(dev, i, 0, &[]) {
            let len = r[0].min(64) as usize;
            let mut bytes = Vec::new();
            while bytes.len() < len {
                let Ok(r) = link.request(dev, i, 1, &[bytes.len() as u8]) else { break };
                let chunk = if link.long { 16 } else { 3 };
                let take = chunk.min(len - bytes.len());
                if r[..take].iter().all(|&b| b == 0) {
                    break;
                }
                bytes.extend_from_slice(&r[..take]);
            }
            name = String::from_utf8_lossy(&bytes).trim_matches(char::from(0)).trim().to_string();
        }
        if let Ok(r) = link.request(dev, i, 2, &[]) {
            kind = match r[0] {
                0 => Some(DeviceKind::Keyboard),
                3 | 4 | 5 => Some(DeviceKind::Mouse),
                8 => Some(DeviceKind::Headset),
                _ => None,
            };
        }
    }
    if name.is_empty() {
        name = "Logitech device".to_string();
    }
    let kind = kind.or_else(|| kind_from_name(&name)).unwrap_or(DeviceKind::Other);
    Ok(Some((name, kind, level, charging)))
}

/// Typical Li-ion discharge curve: millivolts to percent.
fn voltage_percent(mv: u16) -> u8 {
    const CURVE: [(u16, u8); 11] = [
        (4186, 100), (4067, 90), (3989, 80), (3922, 70), (3859, 60), (3811, 50),
        (3778, 40), (3751, 30), (3717, 20), (3671, 10), (3500, 0),
    ];
    if mv >= CURVE[0].0 {
        return 100;
    }
    for w in CURVE.windows(2) {
        let ((hi_mv, hi_pct), (lo_mv, lo_pct)) = (w[0], w[1]);
        if mv >= lo_mv {
            let span = (hi_mv - lo_mv) as u32;
            let pos = (mv - lo_mv) as u32;
            return lo_pct + ((hi_pct - lo_pct) as u32 * pos / span.max(1)) as u8;
        }
    }
    0
}
