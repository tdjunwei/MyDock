//! "Now playing" from Windows' media sessions (GlobalSystemMediaTransportControls), on a
//! background thread.
//!
//! The WinRT media APIs are asynchronous; blocking on them from the UI thread (an STA that
//! also pumps the compositor) deadlocks it. Everything here runs on a dedicated MTA thread;
//! the UI only reads the latest snapshot and sends commands.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

use windows::core::{Interface, Result, GUID};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::CreateStreamOverRandomAccessStream;

use crate::util::log;

/// Artwork size (square, premultiplied BGRA).
pub const ART_PX: u32 = 192;
/// The artwork shrunk to a few pixels; scaled up smoothly it becomes a soft color wash.
pub const GLOW_PX: u32 = 8;

#[derive(Clone)]
pub struct MediaInfo {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// ART_PX × ART_PX premultiplied BGRA pixels.
    pub art: Option<Arc<Vec<u8>>>,
    /// GLOW_PX × GLOW_PX premultiplied BGRA pixels of the artwork.
    pub glow: Option<Arc<Vec<u8>>>,
    /// Vivid dominant color of the artwork (RGB 0..1); white without artwork.
    pub accent: (f32, f32, f32),
    /// Playback position (s) at `stamp`, and track length (s; 0 = unknown).
    pub position: f64,
    pub duration: f64,
    pub stamp: std::time::Instant,
    /// The player's AppUserModelID (to bring it to the front).
    pub app: String,
    /// Hash of the artwork pixels (detects artwork changes).
    pub art_hash: u64,
}

impl Default for MediaInfo {
    fn default() -> Self {
        Self {
            title: String::new(),
            artist: String::new(),
            playing: false,
            art: None,
            glow: None,
            accent: (1.0, 1.0, 1.0),
            position: 0.0,
            duration: 0.0,
            stamp: std::time::Instant::now(),
            app: String::new(),
            art_hash: 0,
        }
    }
}

impl MediaInfo {
    /// Current position, extrapolated while playing.
    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.stamp.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.clamp(0.0, self.duration)
        } else {
            p.max(0.0)
        }
    }
}

pub enum Cmd {
    /// Re-read playback state and timeline.
    Refresh,
    /// Also re-read the artwork (media properties changed / session switched).
    RefreshArt,
    PlayPause,
    Next,
    Prev,
    /// Seek to this fraction of the track.
    Seek(f64),
    Quit,
}

pub struct MediaWorker {
    tx: Sender<Cmd>,
    pub latest: Arc<Mutex<MediaInfo>>,
}

impl MediaWorker {
    /// `notify` is called (on the worker thread) whenever `latest` changed.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = channel::<Cmd>();
        let latest = Arc::new(Mutex::new(MediaInfo::default()));
        let shared = latest.clone();
        let events = tx.clone();
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let manager = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.get()) {
                Ok(m) => m,
                Err(e) => {
                    log!("media sessions unavailable: {e}");
                    return;
                }
            };
            // Watch every session: Windows' "current" session is often not the one playing
            // (e.g. a paused YouTube tab next to YouTube Music).
            let tx_sessions = events.clone();
            let _ = manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
                let _ = tx_sessions.send(Cmd::RefreshArt);
                Ok(())
            }));
            let tx_current = events.clone();
            let _ = manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                let _ = tx_current.send(Cmd::RefreshArt);
                Ok(())
            }));
            let mut watched: Vec<GlobalSystemMediaTransportControlsSession> = Vec::new();
            let mut current: Option<GlobalSystemMediaTransportControlsSession> = None;
            let _ = events.send(Cmd::RefreshArt);

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    Cmd::Quit => break,
                    Cmd::Refresh | Cmd::RefreshArt => {
                        let mut reload_art = matches!(cmd, Cmd::RefreshArt);
                        let sessions: Vec<_> = manager.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                        for session in &sessions {
                            if watched.iter().any(|w| w.as_raw() == session.as_raw()) {
                                continue;
                            }
                            let t1 = events.clone();
                            let _ = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                let _ = t1.send(Cmd::RefreshArt);
                                Ok(())
                            }));
                            let t2 = events.clone();
                            let _ = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                                let _ = t2.send(Cmd::Refresh);
                                Ok(())
                            }));
                            let t3 = events.clone();
                            let _ = session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                let _ = t3.send(Cmd::Refresh);
                                Ok(())
                            }));
                        }
                        watched = sessions.clone();
                        // Prefer a session that is actually playing.
                        let playing = sessions.iter().find(|s| {
                            s.GetPlaybackInfo()
                                .and_then(|i| i.PlaybackStatus())
                                .is_ok_and(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                        });
                        let keep = current.as_ref().filter(|c| sessions.iter().any(|s| s.as_raw() == c.as_raw()));
                        let session = playing.cloned().or_else(|| keep.cloned()).or_else(|| manager.GetCurrentSession().ok());
                        let switched = match (&session, &current) {
                            (Some(a), Some(b)) => a.as_raw() != b.as_raw(),
                            (None, None) => false,
                            _ => true,
                        };
                        if switched {
                            reload_art = true;
                            current = session;
                        }
                        let previous = shared.lock().map(|m| m.clone()).unwrap_or_default();
                        let info = read(current.as_ref(), &previous, reload_art);
                        if info.title != previous.title {
                            // Browsers often publish the new title before the new artwork:
                            // look at the artwork again shortly.
                            let later = events.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(1500));
                                let _ = later.send(Cmd::RefreshArt);
                            });
                        }
                        // Timeline events arrive often; only a real jump (seek, new track) counts.
                        let changed = info.title != previous.title
                            || info.artist != previous.artist
                            || info.playing != previous.playing
                            || info.app != previous.app
                            || info.art_hash != previous.art_hash
                            || (info.duration - previous.duration).abs() > 0.5
                            || (info.now() - previous.now()).abs() > 2.0;
                        if changed {
                            if let Ok(mut m) = shared.lock() {
                                *m = info;
                            }
                            notify();
                        }
                    }
                    Cmd::Seek(frac) => {
                        if let Some(s) = &current {
                            if let Ok(t) = s.GetTimelineProperties() {
                                let start = t.StartTime().map(|d| d.Duration).unwrap_or(0);
                                let end = t.EndTime().map(|d| d.Duration).unwrap_or(0);
                                if end > start {
                                    let ticks = start + ((end - start) as f64 * frac.clamp(0.0, 1.0)) as i64;
                                    let _ = s.TryChangePlaybackPositionAsync(ticks);
                                }
                            }
                        }
                    }
                    Cmd::PlayPause | Cmd::Next | Cmd::Prev => {
                        if let Some(s) = &current {
                            let _ = match cmd {
                                Cmd::PlayPause => s.TryTogglePlayPauseAsync().map(|_| ()),
                                Cmd::Next => s.TrySkipNextAsync().map(|_| ()),
                                _ => s.TrySkipPreviousAsync().map(|_| ()),
                            };
                        }
                    }
                }
            }
        });
        Self { tx, latest }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

impl Drop for MediaWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
    }
}

fn read(session: Option<&GlobalSystemMediaTransportControlsSession>, previous: &MediaInfo, reload_art: bool) -> MediaInfo {
    let mut info = MediaInfo::default();
    let Some(s) = session else { return info };
    // Playback / timeline events only change state and position: skip the (cross-process)
    // media-properties query and keep what we know.
    let props = if reload_art || previous.title.is_empty() { s.TryGetMediaPropertiesAsync().and_then(|op| op.get()).ok() } else { None };
    if props.is_none() && !previous.title.is_empty() && !reload_art {
        info.title = previous.title.clone();
        info.artist = previous.artist.clone();
        info.art = previous.art.clone();
        info.glow = previous.glow.clone();
        info.accent = previous.accent;
        info.art_hash = previous.art_hash;
    }
    if let Some(props) = props {
        info.title = props.Title().map(|h| h.to_string()).unwrap_or_default();
        info.artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();
        let keep = |info: &mut MediaInfo| {
            info.art = previous.art.clone();
            info.glow = previous.glow.clone();
            info.accent = previous.accent;
            info.art_hash = previous.art_hash;
        };
        if !reload_art && info.title == previous.title {
            keep(&mut info);
        } else if let Some((art, glow)) = props.Thumbnail().ok().and_then(|t| decode_art(&t).ok()) {
            let hash = hash(&art);
            if hash == previous.art_hash {
                keep(&mut info);
            } else {
                info.accent = accent(&art);
                info.art = Some(Arc::new(art));
                info.glow = Some(Arc::new(glow));
                info.art_hash = hash;
            }
        }
    }
    info.app = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
    info.playing = s
        .GetPlaybackInfo()
        .and_then(|i| i.PlaybackStatus())
        .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false);
    if let Ok(t) = s.GetTimelineProperties() {
        const TICK: f64 = 1e-7;
        let start = t.StartTime().map(|d| d.Duration).unwrap_or(0);
        let end = t.EndTime().map(|d| d.Duration).unwrap_or(0);
        let pos = t.Position().map(|d| d.Duration).unwrap_or(0);
        info.duration = ((end - start) as f64 * TICK).max(0.0);
        info.position = ((pos - start) as f64 * TICK).max(0.0);
        // The position is as of LastUpdatedTime; add the time since while playing.
        let updated = t.LastUpdatedTime().map(|d| d.UniversalTime).unwrap_or(0);
        if info.playing && updated > 0 {
            let now = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
            let now = ((now.dwHighDateTime as i64) << 32) | now.dwLowDateTime as i64;
            info.position += ((now - updated) as f64 * TICK).clamp(0.0, 24.0 * 3600.0);
        }
        info.stamp = std::time::Instant::now();
    }
    info
}

fn hash(px: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    px.hash(&mut h);
    h.finish()
}

/// A vivid version of the artwork's dominant color (saturated pixels weigh more).
fn accent(px: &[u8]) -> (f32, f32, f32) {
    let (mut r, mut g, mut b, mut wsum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for p in px.chunks_exact(4).step_by(3) {
        let a = p[3] as f32 / 255.0;
        if a < 0.5 {
            continue;
        }
        let (pb, pg, pr) = (p[0] as f32 / 255.0 / a, p[1] as f32 / 255.0 / a, p[2] as f32 / 255.0 / a);
        let max = pr.max(pg).max(pb);
        let min = pr.min(pg).min(pb);
        let sat = if max > 0.0 { (max - min) / max } else { 0.0 };
        let w = sat * sat * max + 0.02;
        r += pr * w;
        g += pg * w;
        b += pb * w;
        wsum += w;
    }
    if wsum <= 0.0 {
        return (1.0, 1.0, 1.0);
    }
    let (r, g, b) = (r / wsum, g / wsum, b / wsum);
    let max = r.max(g).max(b).max(1e-3);
    // Full brightness, then a touch of white so it reads on black.
    let lift = |c: f32| (c / max) * 0.85 + 0.15;
    (lift(r), lift(g), lift(b))
}

/// Thumbnail stream → (ART_PX², GLOW_PX²) premultiplied BGRA pixels.
pub fn decode_art(thumb: &windows::Storage::Streams::IRandomAccessStreamReference) -> Result<(Vec<u8>, Vec<u8>)> {
    unsafe {
        let stream = thumb.OpenReadAsync()?.get()?;
        let istream: IStream = CreateStreamOverRandomAccessStream(&stream)?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = wic.CreateDecoderFromStream(&istream, &GUID::zeroed(), WICDecodeMetadataCacheOnLoad)?;
        let frame = decoder.GetFrame(0)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&frame, ART_PX, ART_PX, WICBitmapInterpolationModeHighQualityCubic)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        let mut pixels = vec![0u8; (ART_PX * ART_PX * 4) as usize];
        conv.CopyPixels(std::ptr::null(), ART_PX * 4, &mut pixels)?;
        let small = wic.CreateBitmapScaler()?;
        small.Initialize(&conv, GLOW_PX, GLOW_PX, WICBitmapInterpolationModeFant)?;
        let mut glow = vec![0u8; (GLOW_PX * GLOW_PX * 4) as usize];
        small.CopyPixels(std::ptr::null(), GLOW_PX * 4, &mut glow)?;
        Ok((pixels, glow))
    }
}
