//! Hang watch. When the UI thread stops answering for 2 seconds, write what it was doing (the
//! message being handled and its window) and where it was stuck (its call stack, as module +
//! offset) to `%APPDATA%\MyDock\hang.log`, so a freeze that Windows ends ("stopped
//! interacting with Windows") can be traced afterwards. A second line notes when it recovered.
//!
//! A thread of its own sends the host window an empty message once a second and waits up to
//! 2 s for the answer; that works whichever message loop the UI thread is in (menus run their
//! own). Nothing runs on the UI thread except noting each message as it is dispatched.

use std::io::Write;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;

/// How long the UI thread may not answer before it counts as stuck.
const STUCK_MS: u32 = 2000;
/// The log is started over (the old one kept as hang.old.log) past this size.
const MAX_LOG: u64 = 256 * 1024;
/// Call stack depth written to the log.
const FRAMES: usize = 32;

static UI_THREAD: AtomicU32 = AtomicU32::new(0);
static LAST_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_HWND: AtomicIsize = AtomicIsize::new(0);
static SINCE: AtomicU64 = AtomicU64::new(0);

/// Watch the calling (UI) thread through `host`, a window it owns.
pub fn start(host: HWND) {
    UI_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    let host = host.0 as isize;
    let _ = std::thread::Builder::new().name("hang-watch".into()).spawn(move || watch(HWND(host as *mut _)));
}

/// Note the message the UI thread is about to handle (cheap: three stores).
pub fn dispatching(msg: &MSG) {
    LAST_MSG.store(msg.message, Ordering::Relaxed);
    LAST_HWND.store(msg.hwnd.0 as isize, Ordering::Relaxed);
    SINCE.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
}

fn watch(host: HWND) {
    let mut stuck_since: Option<u64> = None;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if !unsafe { IsWindow(host).as_bool() } {
            return;
        }
        let mut result = 0usize;
        let answered = unsafe { SendMessageTimeoutW(host, WM_NULL, WPARAM(0), LPARAM(0), SMTO_NORMAL, STUCK_MS, Some(&mut result)) }.0 != 0;
        let now = unsafe { GetTickCount64() };
        match (answered, stuck_since) {
            (false, None) => {
                stuck_since = Some(now.saturating_sub(STUCK_MS as u64));
                report();
            }
            (true, Some(t)) => {
                stuck_since = None;
                write_log(&format!("{}  recovered after {:.1} s\n\n", timestamp(), (now - t) as f64 / 1000.0));
            }
            _ => {}
        }
    }
}

/// Write the stuck UI thread's message and call stack to the log.
fn report() {
    let msg = LAST_MSG.load(Ordering::Relaxed);
    let hwnd = HWND(LAST_HWND.load(Ordering::Relaxed) as *mut _);
    let busy_ms = unsafe { GetTickCount64() }.saturating_sub(SINCE.load(Ordering::Relaxed));
    let class = unsafe {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n])
    };
    let mut text = format!(
        "{}  MyDock {} stopped answering\n  handling message 0x{msg:04X} for window {:?} (class \"{class}\") for {} ms\n",
        timestamp(),
        env!("CARGO_PKG_VERSION"),
        hwnd.0,
        busy_ms
    );
    let frames = stack(UI_THREAD.load(Ordering::Relaxed));
    if frames.is_empty() {
        text.push_str("  (call stack not available)\n");
    } else {
        text.push_str("  call stack:\n");
        for f in frames {
            text.push_str(&format!("    {}\n", describe(f)));
        }
    }
    write_log(&text);
}

/// The return addresses on a thread's stack, innermost first (empty if it can't be read).
#[cfg(target_arch = "x86_64")]
fn stack(thread_id: u32) -> Vec<u64> {
    use windows::Win32::System::Diagnostics::Debug::*;
    use windows::Win32::System::Threading::*;
    let mut frames = [0u64; FRAMES];
    let mut count = 0usize;
    unsafe {
        let Ok(thread) = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, false, thread_id) else {
            return Vec::new();
        };
        // Nothing between suspending and resuming may allocate: the stuck thread could hold
        // the heap lock. The frames go into a fixed array.
        if SuspendThread(thread) != u32::MAX {
            let mut ctx = CONTEXT { ContextFlags: CONTEXT_FULL_AMD64, ..Default::default() };
            if GetThreadContext(thread, &mut ctx).is_ok() {
                while count < FRAMES && ctx.Rip != 0 {
                    frames[count] = ctx.Rip;
                    count += 1;
                    let mut base = 0u64;
                    let entry = RtlLookupFunctionEntry(ctx.Rip, &mut base, None);
                    if entry.is_null() {
                        // A leaf function: the return address is on top of the stack.
                        if ctx.Rsp == 0 {
                            break;
                        }
                        ctx.Rip = *(ctx.Rsp as *const u64);
                        ctx.Rsp += 8;
                    } else {
                        let mut handler_data: *mut core::ffi::c_void = std::ptr::null_mut();
                        let mut establisher = 0u64;
                        let _ = RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, ctx.Rip, entry, &mut ctx, &mut handler_data, &mut establisher, None);
                    }
                }
            }
            ResumeThread(thread);
        }
        let _ = CloseHandle(thread);
    }
    frames[..count].to_vec()
}

#[cfg(not(target_arch = "x86_64"))]
fn stack(_thread_id: u32) -> Vec<u64> {
    Vec::new()
}

/// "mydock.exe+0x1a2b3c" for an address.
fn describe(addr: u64) -> String {
    use windows::Win32::System::LibraryLoader::*;
    unsafe {
        let mut module = HMODULE::default();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if GetModuleHandleExW(flags, windows::core::PCWSTR(addr as *const u16), &mut module).is_err() {
            return format!("0x{addr:X}");
        }
        let mut buf = [0u16; 260];
        let n = GetModuleFileNameW(module, &mut buf) as usize;
        let path = String::from_utf16_lossy(&buf[..n]);
        let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
        format!("{name}+0x{:X}", addr - module.0 as u64)
    }
}

fn timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn write_log(text: &str) {
    let Some(dir) = std::env::var_os("APPDATA").map(|p| std::path::PathBuf::from(p).join("MyDock")) else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("hang.log");
    if std::fs::metadata(&path).map(|m| m.len() > MAX_LOG).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("hang.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(text.as_bytes());
    }
}
