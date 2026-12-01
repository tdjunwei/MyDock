//! Moving previews for the wallpaper library (played only while a card is hovered):
//! * animated GIF previews, composited frame by frame (GIFs store partial frames),
//! * video wallpapers, decoded live at thumbnail size on a worker thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, GUID, HSTRING, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToUInt16;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::gfx::Gfx;

/// The longest GIF we keep in memory (frames).
const MAX_FRAMES: u32 = 150;

/// What can move for a library card.
#[derive(Clone)]
pub enum Source {
    Gif(PathBuf),
    Video(PathBuf),
}

/// The moving source of a wallpaper, if any: an animated GIF preview, else a video file.
pub fn source_for(preview: Option<&Path>, video: Option<&Path>) -> Option<Source> {
    if let Some(p) = preview.filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"))) {
        if gif_frame_count(p) > 1 {
            return Some(Source::Gif(p.to_path_buf()));
        }
    }
    video.filter(|v| v.is_file()).map(|v| Source::Video(v.to_path_buf()))
}

fn gif_frame_count(path: &Path) -> u32 {
    unsafe {
        let Ok(wic) = windows::Win32::System::Com::CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER) else { return 0 };
        wic.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .and_then(|d| d.GetFrameCount())
            .unwrap_or(0)
    }
}

/// A playing preview.
pub enum Player {
    Gif { frames: Vec<(ID2D1Bitmap, Duration)>, size: (u32, u32), current: usize, next: Instant },
    Video { latest: Arc<Mutex<Option<Vec<u8>>>>, stop: Arc<AtomicBool>, frame: Option<ID2D1Bitmap>, size: (u32, u32) },
}

impl Player {
    /// Start playing `source`; video frames come out at `size`.
    pub fn start(gfx: &Gfx, source: &Source, size: (u32, u32)) -> Option<Self> {
        match source {
            Source::Gif(p) => {
                let (frames, size) = unsafe { gif_frames(gfx, p)? };
                Some(Player::Gif { frames, size, current: 0, next: Instant::now() + Duration::from_millis(80) })
            }
            Source::Video(p) => {
                let latest = Arc::new(Mutex::new(None));
                let stop = Arc::new(AtomicBool::new(false));
                let (l, st, path) = (latest.clone(), stop.clone(), p.clone());
                std::thread::spawn(move || unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    if let Err(e) = decode_video(&path, size, &l, &st) {
                        crate::util::log!("preview video failed: {e}");
                    }
                });
                Some(Player::Video { latest, stop, frame: None, size })
            }
        }
    }

    /// Advance; true if the picture changed.
    pub fn tick(&mut self, gfx: &Gfx) -> bool {
        match self {
            Player::Gif { frames, current, next, .. } => {
                let now = Instant::now();
                if now < *next || frames.is_empty() {
                    return false;
                }
                *current = (*current + 1) % frames.len();
                *next = now + frames[*current].1;
                true
            }
            Player::Video { latest, frame, size, .. } => {
                let Some(px) = latest.lock().ok().and_then(|mut l| l.take()) else { return false };
                *frame = gfx.bitmap_from_pixels(&px, size.0, size.1);
                frame.is_some()
            }
        }
    }

    /// The picture to show now and its pixel size.
    pub fn picture(&self) -> Option<(&ID2D1Bitmap, (u32, u32))> {
        match self {
            Player::Gif { frames, size, current, .. } => frames.get(*current).map(|(b, _)| (b, *size)),
            Player::Video { frame, size, .. } => frame.as_ref().map(|b| (b, *size)),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Player::Video { stop, .. } = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

unsafe fn meta_u16(q: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u16> {
    let mut v = PROPVARIANT::default();
    q.GetMetadataByName(name, &mut v).ok()?;
    PropVariantToUInt16(&v).ok()
}

/// All frames of an animated GIF, composited (frames are partial; disposal honoured).
unsafe fn gif_frames(gfx: &Gfx, path: &Path) -> Option<(Vec<(ID2D1Bitmap, Duration)>, (u32, u32))> {
    let wic = &gfx.wic;
    let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad).ok()?;
    let count = dec.GetFrameCount().ok()?.min(MAX_FRAMES);
    if count < 2 {
        return None;
    }
    let q = dec.GetMetadataQueryReader().ok()?;
    let first = dec.GetFrame(0).ok()?;
    let (mut fw, mut fh) = (0u32, 0u32);
    first.GetSize(&mut fw, &mut fh).ok()?;
    let cw = meta_u16(&q, w!("/logscrdesc/Width")).map(u32::from).unwrap_or(fw).max(1);
    let ch = meta_u16(&q, w!("/logscrdesc/Height")).map(u32::from).unwrap_or(fh).max(1);
    let mut canvas = vec![0u8; (cw * ch * 4) as usize];
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Ok(frame) = dec.GetFrame(i) else { break };
        let fq = frame.GetMetadataQueryReader().ok();
        let get = |n: PCWSTR| fq.as_ref().and_then(|q| meta_u16(q, n));
        let (left, top) = (get(w!("/imgdesc/Left")).unwrap_or(0) as u32, get(w!("/imgdesc/Top")).unwrap_or(0) as u32);
        let delay = get(w!("/grctlext/Delay")).unwrap_or(10) as u64 * 10;
        let disposal = get(w!("/grctlext/Disposal")).unwrap_or(0);
        let (mut w, mut h) = (0u32, 0u32);
        let _ = frame.GetSize(&mut w, &mut h);
        let Ok(conv) = wic.CreateFormatConverter() else { break };
        if conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut).is_err() {
            break;
        }
        let mut px = vec![0u8; (w * h * 4) as usize];
        if conv.CopyPixels(std::ptr::null(), w * 4, &mut px).is_err() {
            break;
        }
        let before = (disposal == 3).then(|| canvas.clone());
        for y in 0..h {
            let cy = top + y;
            if cy >= ch {
                break;
            }
            for x in 0..w {
                let cx = left + x;
                if cx >= cw {
                    break;
                }
                let s = ((y * w + x) * 4) as usize;
                if px[s + 3] == 0 {
                    continue;
                }
                let d = ((cy * cw + cx) * 4) as usize;
                canvas[d..d + 4].copy_from_slice(&px[s..s + 4]);
            }
        }
        let bmp = gfx.bitmap_from_pixels(&canvas, cw, ch)?;
        // Browsers treat very short delays as 100 ms.
        let delay = if delay < 20 { 100 } else { delay };
        out.push((bmp, Duration::from_millis(delay)));
        match disposal {
            2 => {
                for y in top..(top + h).min(ch) {
                    for x in left..(left + w).min(cw) {
                        let d = ((y * cw + x) * 4) as usize;
                        canvas[d..d + 4].fill(0);
                    }
                }
            }
            3 => {
                if let Some(b) = before {
                    canvas = b;
                }
            }
            _ => {}
        }
    }
    (!out.is_empty()).then_some((out, (cw, ch)))
}

/// Save one frame of the video `path` (a fifth of the way in) at `size` as a JPEG. Runs on
/// any thread (initializes COM itself).
pub fn video_still(path: &Path, size: (u32, u32), out: &Path) -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let latest = Arc::new(Mutex::new(None));
        // One frame: stop as soon as it arrives.
        let stop = Arc::new(AtomicBool::new(false));
        let (l, st) = (latest.clone(), stop.clone());
        let p = path.to_path_buf();
        let worker = std::thread::spawn(move || {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = decode_video(&p, size, &l, &st);
        });
        let t = Instant::now();
        let px = loop {
            if let Some(px) = latest.lock().ok().and_then(|mut x| x.take()) {
                break Some(px);
            }
            if t.elapsed() > Duration::from_secs(10) || worker.is_finished() {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        stop.store(true, Ordering::Relaxed);
        let _ = worker.join();
        let Some(px) = px else { return false };
        let Ok(wic) = windows::Win32::System::Com::CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER) else { return false };
        let Ok(bmp) = wic.CreateBitmapFromMemory(size.0, size.1, &GUID_WICPixelFormat32bppBGRA, size.0 * 4, &px) else { return false };
        let Ok(src) = windows::core::Interface::cast::<IWICBitmapSource>(&bmp) else { return false };
        crate::we_scene::save_jpeg(&wic, &src, size.0, size.1, out).is_ok()
    }
}

/// Decode `path` at `size` (BGRA) in a loop until `stop`, pacing frames by their timestamps.
unsafe fn decode_video(path: &Path, size: (u32, u32), latest: &Arc<Mutex<Option<Vec<u8>>>>, stop: &Arc<AtomicBool>) -> windows::core::Result<()> {
    MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 2)?;
    let attrs = attrs.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)?;
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    reader.SetStreamSelection(stream, true)?;
    let mt = MFCreateMediaType()?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0 as u64) << 32) | size.1 as u64)?;
    reader.SetCurrentMediaType(stream, None, &mt)?;
    // Many videos open with a dark intro: start the preview a fifth of the way in.
    let mut skip = 0i64;
    if let Ok(d) = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) {
        let duration = u64::try_from(&d).unwrap_or(0) as i64;
        skip = (duration / 5).min(30 * 10_000_000);
        if skip > 0 {
            let _ = reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(skip));
        }
    }
    let start = Instant::now();
    let mut base: Option<i64> = None;
    let mut loop_offset = Duration::ZERO;
    let mut last_ts = 0i64;
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample = None;
        reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            // Loop.
            loop_offset += Duration::from_nanos(((last_ts - base.unwrap_or(0)).max(0) as u64) * 100);
            base = None;
            let pos = PROPVARIANT::from(skip);
            reader.SetCurrentPosition(&GUID::zeroed(), &pos)?;
            continue;
        }
        let Some(sample) = sample else { continue };
        let b = *base.get_or_insert(ts);
        last_ts = ts;
        // Pace to the video's own timing.
        let due = loop_offset + Duration::from_nanos(((ts - b).max(0) as u64) * 100);
        let now = start.elapsed();
        if due > now {
            std::thread::sleep((due - now).min(Duration::from_millis(200)));
        }
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let need = (size.0 * size.1 * 4) as usize;
        if !data.is_null() && len as usize >= need {
            let mut px = std::slice::from_raw_parts(data, need).to_vec();
            for p in px.chunks_exact_mut(4) {
                p[3] = 255; // RGB32 leaves alpha undefined
            }
            if let Ok(mut l) = latest.lock() {
                *l = Some(px);
            }
        }
        let _ = buffer.Unlock();
    }
    let _ = MFShutdown();
    Ok(())
}
