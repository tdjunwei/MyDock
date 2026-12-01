//! High-resolution still images of Wallpaper Engine `scene` wallpapers.
//!
//! A scene is a package (`scene.pkg`) of JSON (the scene, its models and materials) and
//! textures (`.tex`). We composite the scene's visible image layers in order — background,
//! character, overlays — at the scene's own size and save that as a JPEG in
//! `%LOCALAPPDATA%\MyDock\scene-cache\<workshop id>.jpg`. Particles, shaders and puppet
//! animation are Wallpaper Engine's renderer and are left out; the picture itself is full
//! resolution (often 4K), unlike the tiny preview GIFs.
//!
//! Formats (as documented by the open-source RePKG tool):
//! * pkg: `i32 len + "PKGVxxxx"`, `i32 count`, entries `{ i32 len + name, i32 offset, i32 size }`,
//!   then the data (offsets relative to its start).
//! * tex: `"TEXVxxxx\0" "TEXIxxxx\0"`, header (format, flags, texture w/h, image w/h, unk),
//!   `"TEXBxxxx\0"`, image count, [image format (FreeImage id, -1 = raw)], [is-mp4], then per
//!   image its mipmaps `{ w, h, [lz4, decompressed size], size, bytes }`. With an image format
//!   the bytes are a whole JPEG/PNG file; raw data we read is RGBA8888 (often LZ4 block).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use windows::core::{Interface, Result, GUID, HSTRING};
use windows::Win32::Foundation::{E_FAIL, GENERIC_WRITE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::util::log;

/// Largest side of the saved image (the scene is scaled down beyond that).
const MAX_SIDE: f32 = 3840.0;

/// Where the still of the scene in `dir` is (or will be) cached.
pub fn cache_path(dir: &Path) -> Option<PathBuf> {
    let id = dir.file_name()?.to_string_lossy().into_owned();
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("MyDock").join("scene-cache").join(format!("{id}.jpg")))
}

/// The cached still, if it was already made.
pub fn cached(dir: &Path) -> Option<PathBuf> {
    cache_path(dir).filter(|p| p.is_file())
}

/// Make (if needed) the still of the scene in `dir`; returns its path. Needs COM on the
/// calling thread. Several threads may race on the same scene: each writes a temp file and
/// renames it into place.
pub fn ensure(dir: &Path) -> Option<PathBuf> {
    if let Some(p) = cached(dir) {
        return Some(p);
    }
    let out = cache_path(dir)?;
    match unsafe { render(dir, &out) } {
        Ok(()) => Some(out),
        Err(e) => {
            log!("scene still for {:?} failed: {e}", dir);
            None
        }
    }
}

// ---- pkg ---------------------------------------------------------------------------------

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn i32(&mut self) -> Option<i32> {
        let v = i32::from_le_bytes(self.b.get(self.p..self.p + 4)?.try_into().ok()?);
        self.p += 4;
        Some(v)
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let v = self.b.get(self.p..self.p + n)?;
        self.p += n;
        Some(v)
    }
    /// i32 length + bytes.
    fn string(&mut self) -> Option<String> {
        let n = self.i32()?;
        Some(String::from_utf8_lossy(self.bytes(usize::try_from(n).ok()?)?).into_owned())
    }
    /// NUL-terminated.
    fn cstr(&mut self) -> Option<String> {
        let rest = self.b.get(self.p..)?;
        let end = rest.iter().position(|&c| c == 0)?;
        self.p += end + 1;
        Some(String::from_utf8_lossy(&rest[..end]).into_owned())
    }
}

fn read_pkg(data: &[u8]) -> Option<HashMap<String, &[u8]>> {
    let mut r = Reader { b: data, p: 0 };
    let magic = r.string()?;
    if !magic.starts_with("PKGV") {
        return None;
    }
    let count = r.i32()?;
    let mut entries = Vec::new();
    for _ in 0..count.max(0) {
        let name = r.string()?;
        let off = usize::try_from(r.i32()?).ok()?;
        let len = usize::try_from(r.i32()?).ok()?;
        entries.push((name, off, len));
    }
    let base = r.p;
    let mut out = HashMap::new();
    for (name, off, len) in entries {
        if let Some(b) = data.get(base + off..base + off + len) {
            out.insert(name.replace('\\', "/"), b);
        }
    }
    Some(out)
}

// ---- tex ---------------------------------------------------------------------------------

/// A texture's main image: an encoded file, or raw RGBA (w × h, already cropped).
enum TexImage {
    Encoded(Vec<u8>),
    Rgba { w: u32, h: u32, px: Vec<u8> },
}

fn read_tex(data: &[u8]) -> Option<TexImage> {
    let mut r = Reader { b: data, p: 0 };
    if !r.cstr()?.starts_with("TEXV") || !r.cstr()?.starts_with("TEXI") {
        return None;
    }
    let format = r.i32()?;
    let _flags = r.i32()?;
    let (_tw, _th) = (r.i32()?, r.i32()?);
    let (iw, ih) = (r.i32()?, r.i32()?);
    let _unk = r.i32()?;
    let container = r.cstr()?;
    let version: u32 = container.strip_prefix("TEXB")?.parse().ok()?;
    let images = r.i32()?;
    if images < 1 {
        return None;
    }
    let mut image_format = -1;
    if version >= 3 {
        image_format = r.i32()?;
    }
    if version >= 4 && r.i32()? != 0 {
        return None; // an mp4 inside a texture
    }
    let _mips = r.i32()?;
    let (w, h) = (r.i32()?, r.i32()?);
    let (lz4, decompressed, size) = if version >= 2 { (r.i32()? != 0, r.i32()?, r.i32()?) } else { (false, 0, r.i32()?) };
    let raw = r.bytes(usize::try_from(size).ok()?)?;
    let bytes = if lz4 { lz4_block(raw, usize::try_from(decompressed).ok()?)? } else { raw.to_vec() };
    if image_format != -1 {
        return Some(TexImage::Encoded(bytes));
    }
    // Raw pixels: RGBA8888 (0) or DXT5 / DXT3 / DXT1 (4 / 6 / 7). The one/two-channel
    // formats (R8, RG88) are masks, not pictures.
    let (w, h) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
    let bytes = match format {
        0 => bytes,
        4 | 6 | 7 => dxt(&bytes, w, h, format)?,
        _ => return None,
    };
    if bytes.len() < (w * h * 4) as usize {
        return None;
    }
    // The picture sits in the top-left of a power-of-two texture.
    let (cw, ch) = ((iw.max(1) as u32).min(w), (ih.max(1) as u32).min(h));
    let mut px = Vec::with_capacity((cw * ch * 4) as usize);
    for y in 0..ch {
        let row = (y * w * 4) as usize;
        px.extend_from_slice(&bytes[row..row + (cw * 4) as usize]);
    }
    Some(TexImage::Rgba { w: cw, h: ch, px })
}

/// Decode DXT1 (7), DXT3 (6) or DXT5 (4) blocks into RGBA8888.
fn dxt(src: &[u8], w: u32, h: u32, format: i32) -> Option<Vec<u8>> {
    let block = if format == 7 { 8 } else { 16 };
    let (bw, bh) = (w.div_ceil(4) as usize, h.div_ceil(4) as usize);
    if src.len() < bw * bh * block {
        return None;
    }
    let mut out = vec![0u8; (w * h * 4) as usize];
    let rgb = |c: u16| -> [u8; 3] {
        let (r, g, b) = ((c >> 11) & 31, (c >> 5) & 63, c & 31);
        [((r << 3) | (r >> 2)) as u8, ((g << 2) | (g >> 4)) as u8, ((b << 3) | (b >> 2)) as u8]
    };
    for by in 0..bh {
        for bx in 0..bw {
            let b = &src[(by * bw + bx) * block..][..block];
            let (alpha_part, color) = if format == 7 { (&b[0..0], &b[0..8]) } else { (&b[0..8], &b[8..16]) };
            let (c0, c1) = (u16::from_le_bytes([color[0], color[1]]), u16::from_le_bytes([color[2], color[3]]));
            let (p0, p1) = (rgb(c0), rgb(c1));
            let mut pal = [[0u8; 4]; 4];
            pal[0] = [p0[0], p0[1], p0[2], 255];
            pal[1] = [p1[0], p1[1], p1[2], 255];
            let mix = |a: u8, b: u8, wa: u16, wb: u16| ((a as u16 * wa + b as u16 * wb) / (wa + wb)) as u8;
            if c0 > c1 || format != 7 {
                for k in 0..3 {
                    pal[2][k] = mix(p0[k], p1[k], 2, 1);
                    pal[3][k] = mix(p0[k], p1[k], 1, 2);
                }
                pal[2][3] = 255;
                pal[3][3] = 255;
            } else {
                for k in 0..3 {
                    pal[2][k] = mix(p0[k], p1[k], 1, 1);
                }
                pal[2][3] = 255;
                pal[3] = [0, 0, 0, 0];
            }
            let idx = u32::from_le_bytes([color[4], color[5], color[6], color[7]]);
            // DXT5 alpha: two endpoints + 3-bit indices.
            let mut apal = [255u8; 8];
            let mut abits = 0u64;
            if format == 4 {
                let (a0, a1) = (alpha_part[0] as u16, alpha_part[1] as u16);
                apal[0] = a0 as u8;
                apal[1] = a1 as u8;
                if a0 > a1 {
                    for k in 1..7u16 {
                        apal[(k + 1) as usize] = (((7 - k) * a0 + k * a1) / 7) as u8;
                    }
                } else {
                    for k in 1..5u16 {
                        apal[(k + 1) as usize] = (((5 - k) * a0 + k * a1) / 5) as u8;
                    }
                    apal[6] = 0;
                    apal[7] = 255;
                }
                for (k, byte) in alpha_part[2..8].iter().enumerate() {
                    abits |= (*byte as u64) << (8 * k);
                }
            }
            for py in 0..4 {
                for px in 0..4 {
                    let (x, y) = (bx as u32 * 4 + px, by as u32 * 4 + py);
                    if x >= w || y >= h {
                        continue;
                    }
                    let i = (py * 4 + px) as usize;
                    let mut c = pal[((idx >> (2 * i)) & 3) as usize];
                    match format {
                        4 => c[3] = apal[((abits >> (3 * i)) & 7) as usize],
                        6 => {
                            let nib = (alpha_part[i / 2] >> (4 * (i % 2))) & 15;
                            c[3] = nib * 17;
                        }
                        _ => {}
                    }
                    let o = ((y * w + x) * 4) as usize;
                    out[o..o + 4].copy_from_slice(&c);
                }
            }
        }
    }
    Some(out)
}

/// LZ4 block format (no frame header).
fn lz4_block(src: &[u8], out_len: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(out_len);
    let mut i = 0;
    let more = |i: &mut usize, mut n: usize| -> Option<usize> {
        loop {
            let b = *src.get(*i)?;
            *i += 1;
            n += b as usize;
            if b != 255 {
                return Some(n);
            }
        }
    };
    while i < src.len() {
        let token = src[i];
        i += 1;
        let mut lit = (token >> 4) as usize;
        if lit == 15 {
            lit = more(&mut i, lit)?;
        }
        out.extend_from_slice(src.get(i..i + lit)?);
        i += lit;
        if i >= src.len() {
            break;
        }
        let off = u16::from_le_bytes([*src.get(i)?, *src.get(i + 1)?]) as usize;
        i += 2;
        let mut len = (token & 15) as usize;
        if len == 15 {
            len = more(&mut i, len)?;
        }
        len += 4;
        if off == 0 || off > out.len() {
            return None;
        }
        let start = out.len() - off;
        for k in 0..len {
            let b = out[start + k];
            out.push(b);
        }
    }
    Some(out)
}

// ---- scene -------------------------------------------------------------------------------

/// "1.0 2.0 3.0" → [1, 2, 3]
fn floats(v: Option<&Value>) -> Vec<f32> {
    match v {
        Some(Value::String(s)) => s.split_whitespace().filter_map(|t| t.parse().ok()).collect(),
        Some(Value::Object(o)) => floats(o.get("value")),
        Some(Value::Number(n)) => vec![n.as_f64().unwrap_or(0.0) as f32],
        _ => Vec::new(),
    }
}

/// A user-bindable value (`x` or `{ "value": x, "user": ... }`).
fn value(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(Value::Object(o)) if o.contains_key("value") => o.get("value"),
        other => other,
    }
}

struct Layer {
    image: TexImage,
    /// Center (scene units, y up) and size.
    center: (f32, f32),
    size: Option<(f32, f32)>,
    alpha: f32,
}

fn json<'a>(files: &HashMap<String, &'a [u8]>, name: &str) -> Option<Value> {
    let b = files.get(name)?;
    let s = String::from_utf8_lossy(b);
    serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()
}

/// The visible image layers of the scene, bottom to top, and the scene size.
fn layers(files: &HashMap<String, &[u8]>) -> Option<((f32, f32), (f32, f32, f32), Vec<Layer>)> {
    let scene = json(files, "scene.json")?;
    let general = scene.get("general");
    let clear = floats(general.and_then(|g| g.get("clearcolor")));
    let clear = (clear.first().copied().unwrap_or(0.0), clear.get(1).copied().unwrap_or(0.0), clear.get(2).copied().unwrap_or(0.0));
    let ortho = general.and_then(|g| g.get("orthogonalprojection"));
    let mut size = ortho
        .and_then(|o| Some((o.get("width")?.as_f64()? as f32, o.get("height")?.as_f64()? as f32)))
        .filter(|(w, h)| *w > 0.0 && *h > 0.0);
    let mut out = Vec::new();
    for obj in scene.get("objects")?.as_array()? {
        let Some(model_name) = obj.get("image").and_then(Value::as_str) else { continue };
        // Shared helper layers (compose / fullscreen effect layers) are not pictures.
        if model_name.starts_with("models/util/") {
            continue;
        }
        if value(obj.get("visible")).and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let alpha = value(obj.get("alpha")).and_then(Value::as_f64).unwrap_or(1.0) as f32;
        if alpha <= 0.01 {
            continue;
        }
        let Some(model) = json(files, model_name) else { continue };
        let Some(material_name) = model.get("material").and_then(Value::as_str) else { continue };
        let Some(material) = json(files, material_name) else { continue };
        let texture = material
            .get("passes")
            .and_then(|p| p.as_array())
            .and_then(|p| p.first())
            .and_then(|p| p.get("textures"))
            .and_then(|t| t.as_array())
            .and_then(|t| t.first())
            .and_then(Value::as_str);
        let Some(texture) = texture else { continue };
        let Some(tex) = files.get(&format!("materials/{texture}.tex")) else { continue };
        let Some(image) = read_tex(tex) else { continue };
        let origin = floats(obj.get("origin"));
        let scale = floats(obj.get("scale"));
        let sz = floats(obj.get("size"));
        let (sx, sy) = (scale.first().copied().unwrap_or(1.0), scale.get(1).copied().unwrap_or(1.0));
        let layer_size = (sz.len() >= 2).then(|| (sz[0] * sx, sz[1] * sy));
        if size.is_none() {
            size = layer_size;
        }
        let center = (origin.first().copied().unwrap_or(0.0), origin.get(1).copied().unwrap_or(0.0));
        out.push(Layer { image, center, size: layer_size, alpha });
    }
    Some((size?, clear, out))
}

// ---- render ------------------------------------------------------------------------------

unsafe fn decode(wic: &IWICImagingFactory, image: &TexImage) -> Result<IWICBitmapSource> {
    let src: IWICBitmapSource = match image {
        TexImage::Encoded(bytes) => {
            let stream = wic.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            let decoder = wic.CreateDecoderFromStream(&stream, &GUID::zeroed(), WICDecodeMetadataCacheOnLoad)?;
            // Materialize while `bytes` is alive.
            let frame = decoder.GetFrame(0)?;
            wic.CreateBitmapFromSource(&frame, WICBitmapCacheOnLoad)?.cast()?
        }
        TexImage::Rgba { w, h, px } => wic.CreateBitmapFromMemory(*w, *h, &GUID_WICPixelFormat32bppRGBA, w * 4, px)?.cast()?,
    };
    let conv = wic.CreateFormatConverter()?;
    conv.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
    conv.cast()
}

unsafe fn render(dir: &Path, out: &Path) -> Result<()> {
    let data = std::fs::read(dir.join("scene.pkg")).map_err(|_| windows::core::Error::from(E_FAIL))?;
    let files = read_pkg(&data).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    let ((sw, sh), clear, layers) = layers(&files).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    if layers.is_empty() {
        return Err(E_FAIL.into());
    }
    let k = (MAX_SIDE / sw.max(sh)).min(1.0);
    let (w, h) = ((sw * k).round().max(1.0) as u32, (sh * k).round().max(1.0) as u32);

    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let canvas = wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let rt = factory.CreateWicBitmapRenderTarget(&canvas, &props)?;
    rt.BeginDraw();
    rt.Clear(Some(&D2D1_COLOR_F { r: clear.0, g: clear.1, b: clear.2, a: 1.0 }));
    let mut drawn = 0;
    for layer in &layers {
        let Ok(src) = decode(&wic, &layer.image) else { continue };
        let Ok(bmp) = rt.CreateBitmapFromWicBitmap(&src, None) else { continue };
        let natural = bmp.GetSize();
        let (lw, lh) = layer.size.unwrap_or((natural.width, natural.height));
        // Scene coordinates have y pointing up.
        let (cx, cy) = (layer.center.0 * k, (sh - layer.center.1) * k);
        let rect = D2D_RECT_F { left: cx - lw * k / 2.0, top: cy - lh * k / 2.0, right: cx + lw * k / 2.0, bottom: cy + lh * k / 2.0 };
        rt.DrawBitmap(&bmp, Some(&rect), layer.alpha.clamp(0.0, 1.0), D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        drawn += 1;
    }
    rt.EndDraw(None, None)?;
    if drawn == 0 {
        return Err(E_FAIL.into());
    }

    save_jpeg(&wic, &canvas.cast()?, w, h, out)?;
    log!("scene still {:?}: {w}x{h}, {drawn} layer(s)", out);
    Ok(())
}

/// Save `src` (w × h) as a JPEG at `out`, via a temp file so a half-written image is never
/// picked up.
pub unsafe fn save_jpeg(wic: &IWICImagingFactory, src: &IWICBitmapSource, w: u32, h: u32, out: &Path) -> Result<()> {
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = out.with_extension(format!("{}.tmp", std::process::id()));
    {
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(tmp.as_os_str()), GENERIC_WRITE.0)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatJpeg, &GUID::zeroed())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(src, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        frame.WriteSource(&conv, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    std::fs::rename(&tmp, out).map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        windows::core::Error::from(E_FAIL)
    })
}

#[cfg(test)]
mod tests {
    /// Render every scene wallpaper found: cargo test scene_stills -- --ignored --nocapture
    #[test]
    #[ignore]
    fn scene_stills() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        for item in crate::we::scan().into_iter().filter(|i| i.kind == crate::we::Kind::Scene) {
            let t = std::time::Instant::now();
            let r = super::ensure(&item.dir);
            println!("{:>6} ms  {:<60} {:?}", t.elapsed().as_millis(), item.title, r);
        }
    }
}
