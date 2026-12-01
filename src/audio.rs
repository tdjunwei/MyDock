//! Live spectrum of whatever is playing (WASAPI loopback capture + FFT), on a background
//! thread. The island and the desktop visualizer read the latest `Spectrum` snapshot.
//!
//! Loopback capture delivers no packets while nothing plays, so the thread then just sleeps
//! (checking ten times a second) and the snapshot decays to silence.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

use crate::util::log;

/// Frequency bands (log-spaced 40 Hz … 16 kHz).
pub const BANDS: usize = 24;
const FFT: usize = 1024;

#[derive(Clone, Copy, Default)]
pub struct Spectrum {
    /// 0..1 per band, smoothed (fast attack, slower decay).
    pub bands: [f32; BANDS],
    /// Low-frequency energy 0..1 (kick / bass), with a little extra punch on beats.
    pub bass: f32,
    /// Overall loudness 0..1.
    pub level: f32,
    /// Sound is playing right now.
    pub active: bool,
}

pub struct Analyzer {
    pub latest: Arc<Mutex<Spectrum>>,
    stop: Arc<AtomicBool>,
}

impl Analyzer {
    pub fn start() -> Self {
        let latest = Arc::new(Mutex::new(Spectrum::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (out, quit) = (latest.clone(), stop.clone());
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            while !quit.load(Ordering::Relaxed) {
                // (Re)open the default output; on failure (no device, device switched) retry.
                if let Err(e) = capture(&out, &quit) {
                    log!("loopback capture: {e}");
                }
                if let Ok(mut s) = out.lock() {
                    *s = Spectrum::default();
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        Self { latest, stop }
    }

    pub fn snapshot(&self) -> Spectrum {
        self.latest.lock().map(|s| *s).unwrap_or_default()
    }
}

impl Drop for Analyzer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

unsafe fn capture(out: &Arc<Mutex<Spectrum>>, quit: &Arc<AtomicBool>) -> Result<()> {
    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
    let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let device_id = device.GetId()?.to_string().unwrap_or_default();
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let format = client.GetMixFormat()?;
    let (channels, rate, bits) = ((*format).nChannels as usize, (*format).nSamplesPerSec as f32, (*format).wBitsPerSample);
    let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, format, None);
    CoTaskMemFree(Some(format as *const _));
    init?;
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;

    let mut ring = vec![0f32; FFT];
    let mut pos = 0usize;
    let mut last_sound = Instant::now() - Duration::from_secs(10);
    let mut last_fft = Instant::now();
    let mut gain = 1e-3f32; // running loudness reference (auto gain)
    let mut state = Spectrum::default();
    let mut bass_avg = 0f32;
    let mut checked_device = Instant::now();
    let window: Vec<f32> = (0..FFT).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (FFT - 1) as f32).cos()).collect();
    let edges = band_edges(rate);

    while !quit.load(Ordering::Relaxed) {
        let idle = last_sound.elapsed() > Duration::from_secs(1);
        std::thread::sleep(Duration::from_millis(if idle { 100 } else { 12 }));
        // Follow the default device (headphones plugged in…).
        if checked_device.elapsed() > Duration::from_secs(3) {
            checked_device = Instant::now();
            let now = devices.GetDefaultAudioEndpoint(eRender, eConsole).ok().and_then(|d| d.GetId().ok()).and_then(|p| p.to_string().ok()).unwrap_or_default();
            if now != device_id {
                let _ = client.Stop();
                return Ok(());
            }
        }
        loop {
            let packet = capture.GetNextPacketSize()?;
            if packet == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let mut loud = false;
            for f in 0..frames as usize {
                let mut sum = 0f32;
                if !silent {
                    for c in 0..channels {
                        let idx = f * channels + c;
                        sum += match bits {
                            32 => *(data as *const f32).add(idx),
                            16 => *(data as *const i16).add(idx) as f32 / 32768.0,
                            _ => 0.0,
                        };
                    }
                }
                let v = sum / channels.max(1) as f32;
                loud |= v.abs() > 1e-4;
                ring[pos] = v;
                pos = (pos + 1) % FFT;
            }
            capture.ReleaseBuffer(frames)?;
            if loud {
                last_sound = Instant::now();
            }
        }

        if last_fft.elapsed() < Duration::from_millis(30) {
            continue;
        }
        last_fft = Instant::now();
        let active = last_sound.elapsed() < Duration::from_millis(700);
        if active {
            // Hann-windowed FFT of the latest FFT samples.
            let mut re: Vec<f32> = (0..FFT).map(|i| ring[(pos + i) % FFT] * window[i]).collect();
            let mut im = vec![0f32; FFT];
            fft(&mut re, &mut im);
            let mut raw = [0f32; BANDS];
            for (b, w) in edges.windows(2).enumerate() {
                let (lo, hi) = (w[0], w[1].max(w[0] + 1));
                let mut m = 0f32;
                for k in lo..hi {
                    m = m.max((re[k] * re[k] + im[k] * im[k]).sqrt());
                }
                // Treble carries less energy: tilt so the spectrum looks even.
                raw[b] = m * (1.0 + b as f32 * 0.05);
            }
            let peak = raw.iter().copied().fold(0f32, f32::max);
            gain = (gain * 0.995).max(peak).max(1e-3);
            for b in 0..BANDS {
                let v = (raw[b] / gain).clamp(0.0, 1.0).powf(0.7);
                let cur = state.bands[b];
                state.bands[b] = if v > cur { cur + (v - cur) * 0.6 } else { cur * 0.82 + v * 0.18 };
            }
            let bass = state.bands[..7].iter().copied().fold(0f32, f32::max);
            bass_avg = bass_avg * 0.92 + bass * 0.08;
            let beat = bass > bass_avg * 1.35 && bass > 0.25;
            state.bass = (if beat { (bass * 1.25).min(1.0) } else { bass }).max(state.bass * 0.85);
            state.level = (state.bands.iter().sum::<f32>() / BANDS as f32 * 1.6).min(1.0);
        } else {
            for b in state.bands.iter_mut() {
                *b *= 0.8;
            }
            state.bass *= 0.8;
            state.level *= 0.8;
        }
        state.active = active;
        if let Ok(mut s) = out.lock() {
            *s = state;
        }
    }
    let _ = client.Stop();
    Ok(())
}

/// FFT bin edges of the bands (log-spaced 40 Hz … 16 kHz).
fn band_edges(rate: f32) -> Vec<usize> {
    let (lo, hi) = (40f32, 16000f32.min(rate / 2.0 - 1.0));
    (0..=BANDS)
        .map(|i| {
            let f = lo * (hi / lo).powf(i as f32 / BANDS as f32);
            ((f / rate * FFT as f32).round() as usize).clamp(1, FFT / 2)
        })
        .collect()
}

/// In-place iterative radix-2 FFT.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1f32, 0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let nr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = nr;
            }
        }
        len <<= 1;
    }
}

