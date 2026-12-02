//! Frame ticks paced by the display. Transitions drawn with D2D step once per screen refresh
//! (after each DwmFlush) instead of on a 15 ms timer, which runs at 64 Hz: it beats against a
//! 60 Hz screen (a doubled frame now and then) and wastes 120 / 144 Hz ones.
//!
//! `start(hwnd, id)` posts `WM_TIMER(id)` to the window once per frame until `stop`, so the
//! window's existing timer code runs the frames. A tick is posted again only after the last
//! one was taken (`took`), so a busy UI thread never piles them up.

use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_TIMER};

struct Entry {
    hwnd: isize,
    id: usize,
    /// A tick was posted and not taken yet.
    pending: bool,
}

struct Shared {
    entries: Mutex<Vec<Entry>>,
    wake: Condvar,
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| {
        std::thread::Builder::new()
            .name("frames".into())
            .spawn(run)
            .ok();
        Shared { entries: Mutex::new(Vec::new()), wake: Condvar::new() }
    })
}

/// Tick `id` on `hwnd` every frame (like `SetTimer(hwnd, id, 15, None)`).
pub fn start(hwnd: HWND, id: usize) {
    let s = shared();
    let mut list = s.entries.lock().unwrap_or_else(|e| e.into_inner());
    if !list.iter().any(|e| e.hwnd == hwnd.0 as isize && e.id == id) {
        list.push(Entry { hwnd: hwnd.0 as isize, id, pending: false });
    }
    s.wake.notify_all();
}

/// Stop ticking (like `KillTimer`).
pub fn stop(hwnd: HWND, id: usize) {
    let s = shared();
    s.entries.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| !(e.hwnd == hwnd.0 as isize && e.id == id));
}

/// The window handled a tick: the next frame may post another.
pub fn took(hwnd: HWND, id: usize) {
    let s = shared();
    if let Some(e) = s.entries.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|e| e.hwnd == hwnd.0 as isize && e.id == id) {
        e.pending = false;
    }
}

fn run() {
    let s = shared();
    loop {
        {
            let list = s.entries.lock().unwrap_or_else(|e| e.into_inner());
            // Nothing to animate: sleep until something starts.
            let _list = s.wake.wait_while(list, |l| l.is_empty()).unwrap_or_else(|e| e.into_inner());
        }
        // Wait for the next frame (no compositor: about one 60 Hz frame).
        if unsafe { DwmFlush() }.is_err() {
            std::thread::sleep(Duration::from_millis(16));
        }
        let mut list = s.entries.lock().unwrap_or_else(|e| e.into_inner());
        list.retain_mut(|e| {
            if e.pending {
                return true;
            }
            e.pending = true;
            // A window that is gone stops its ticks.
            unsafe { PostMessageW(HWND(e.hwnd as *mut _), WM_TIMER, WPARAM(e.id), LPARAM(0)) }.is_ok()
        });
    }
}
