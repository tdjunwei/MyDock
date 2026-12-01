//! System notifications on the dynamic island.
//!
//! A background thread reads the toasts in Windows' notification center
//! (`UserNotificationListener`, polled once a second) and hands new ones to the island.
//!
//! Windows' own popups can't be hidden from outside (per-app `ShowBanner` is only read when the
//! notification service starts, and restarting that service cuts Explorer off from it). With
//! "Do not disturb" on, Windows skips its popups and sounds but still files every toast in the
//! notification center, so the island (with its own sound) then fully replaces them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::Interface;
use windows::Foundation::Size;
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};

use crate::util::log;

/// One notification for the island.
#[derive(Clone, Default)]
pub struct Notice {
    pub id: u32,
    /// The sender's AppUserModelID.
    pub app_id: String,
    pub app: String,
    pub title: String,
    pub body: String,
    /// ART_PX² premultiplied BGRA app logo.
    pub icon: Option<Vec<u8>>,
}

enum Cmd {
    /// Remove a notification from the notification center.
    Remove(u32),
}

pub struct Watcher {
    tx: Sender<Cmd>,
    pub queue: Arc<Mutex<VecDeque<Notice>>>,
    stop: Arc<AtomicBool>,
}

/// Only notifications this recent are shown (older ones are history, e.g. re-listed after
/// the notification service restarted).
const FRESH: Duration = Duration::from_secs(60);

impl Watcher {
    /// Start watching; `notify` runs (on the watcher thread) whenever `queue` got new items.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = channel::<Cmd>();
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (q, flag) = (queue.clone(), stop.clone());
        std::thread::spawn(move || unsafe {
            // STA: shell icon extraction (desktop apps' icons) expects it.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let wic: Option<IWICImagingFactory> = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
            let mut icons: HashMap<String, Option<Vec<u8>>> = HashMap::new();
            let Ok(listener) = UserNotificationListener::Current() else { return };
            if listener.GetAccessStatus().ok() != Some(UserNotificationListenerAccessStatus::Allowed) {
                match listener.RequestAccessAsync().and_then(|op| op.get()) {
                    Ok(UserNotificationListenerAccessStatus::Allowed) => {}
                    other => {
                        log!("notification access not allowed: {:?}", other.map(|s| s.0));
                        return;
                    }
                }
            }
            let mut seen: HashSet<u32> = current(&listener).iter().filter_map(|n| n.Id().ok()).collect();
            while !flag.load(Ordering::Relaxed) {
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        Cmd::Remove(id) => {
                            let _ = listener.RemoveNotification(id);
                        }
                    }
                }
                let now = windows_now();
                let list = current(&listener);
                let mut fresh: Vec<(i64, Notice)> = Vec::new();
                let mut ids = HashSet::new();
                for n in &list {
                    let Ok(id) = n.Id() else { continue };
                    ids.insert(id);
                    if seen.contains(&id) {
                        continue;
                    }
                    let when = n.CreationTime().map(|t| t.UniversalTime).unwrap_or(0);
                    if now - when > FRESH.as_nanos() as i64 / 100 {
                        continue;
                    }
                    if let Some(mut notice) = read(n, id) {
                        // Desktop apps have no logo in their AppInfo: use their Start-menu icon.
                        if notice.icon.is_none() && !notice.app_id.is_empty() {
                            notice.icon = icons
                                .entry(notice.app_id.clone())
                                .or_insert_with(|| {
                                    let wic = wic.as_ref()?;
                                    let src = crate::iconloader::Source::Shell(format!("shell:AppsFolder\\{}", notice.app_id));
                                    crate::iconloader::pixels(wic, &src, crate::media::ART_PX).ok()
                                })
                                .clone();
                        }
                        fresh.push((when, notice));
                    }
                }
                seen = ids;
                if !fresh.is_empty() {
                    fresh.sort_by_key(|(t, _)| *t);
                    if let Ok(mut q) = q.lock() {
                        q.extend(fresh.into_iter().map(|(_, n)| n));
                        // Never pile up: a burst only shows the latest few.
                        while q.len() > 5 {
                            q.pop_front();
                        }
                    }
                    notify();
                }
                std::thread::sleep(Duration::from_millis(1000));
            }
        });
        Self { tx, queue, stop }
    }

    /// Dismiss a notification (also from the notification center).
    pub fn remove(&self, id: u32) {
        let _ = self.tx.send(Cmd::Remove(id));
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Now as a Windows DateTime (100 ns ticks since 1601).
fn windows_now() -> i64 {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64 / 100).unwrap_or(0);
    unix + 116_444_736_000_000_000
}

fn current(listener: &UserNotificationListener) -> Vec<UserNotification> {
    listener
        .GetNotificationsAsync(NotificationKinds::Toast)
        .and_then(|op| op.get())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default()
}

fn read(n: &UserNotification, id: u32) -> Option<Notice> {
    let info = n.AppInfo().ok();
    let app_id = info.as_ref().and_then(|i| i.AppUserModelId().ok()).map(|h| h.to_string()).unwrap_or_default();
    let display = info.as_ref().and_then(|i| i.DisplayInfo().ok());
    let app = display.as_ref().and_then(|d| d.DisplayName().ok()).map(|h| h.to_string()).unwrap_or_default();
    let binding = n.Notification().ok()?.Visual().ok()?.GetBinding(&KnownNotificationBindings::ToastGeneric().ok()?).ok()?;
    let texts: Vec<String> = binding
        .GetTextElements()
        .ok()?
        .into_iter()
        .filter_map(|t| t.Text().ok().map(|h| h.to_string()))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if texts.is_empty() {
        return None;
    }
    let title = texts[0].clone();
    let body = texts[1..].join(" · ");
    let icon = display
        .and_then(|d| d.GetLogo(Size { Width: 256.0, Height: 256.0 }).ok())
        .and_then(|logo| logo.cast::<windows::Storage::Streams::IRandomAccessStreamReference>().ok())
        .and_then(|logo| crate::media::decode_art(&logo).ok())
        .map(|(px, _)| px);
    Some(Notice { id, app_id, app: if app.is_empty() { title.clone() } else { app }, title, body, icon })
}
