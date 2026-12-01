//! Shared GPU objects: one D3D11 device, one D2D device, one DirectComposition device,
//! WIC and DirectWrite factories. Every module renders through `Layer`, a DComp surface
//! attached to a window: content is retained by DWM, so nothing is drawn while idle.

use std::path::Path;

use windows::core::{Interface, Result, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::{DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::HICON;

use crate::util::wide;

pub struct Gfx {
    /// The D3D11 device (video-capable and multithread-protected: the video wallpaper's
    /// Media Engine decodes on its own threads with it).
    pub d3d: ID3D11Device,
    pub d2d: ID2D1Device,
    /// A device context used only to create shareable bitmaps (e.g. from decoded pixels).
    resource_dc: ID2D1DeviceContext,
    pub dcomp: IDCompositionDesktopDevice,
    pub wic: IWICImagingFactory,
    pub dwrite: IDWriteFactory,
}

fn create_d3d(driver: D3D_DRIVER_TYPE, video: bool) -> Result<ID3D11Device> {
    let mut device = None;
    let flags = if video { D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT } else { D3D11_CREATE_DEVICE_BGRA_SUPPORT };
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    device.ok_or_else(|| E_FAIL.into())
}

impl Gfx {
    pub fn new() -> Result<Self> {
        unsafe {
            let d3d = create_d3d(D3D_DRIVER_TYPE_HARDWARE, true)
                .or_else(|_| create_d3d(D3D_DRIVER_TYPE_HARDWARE, false))
                .or_else(|_| create_d3d(D3D_DRIVER_TYPE_WARP, false))?;
            if let Ok(mt) = d3d.cast::<windows::Win32::Graphics::Direct3D11::ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let dxgi: IDXGIDevice = d3d.cast()?;
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = factory.CreateDevice(&dxgi)?;
            // Creating DComp from a D2D device lets surfaces hand out ID2D1DeviceContext.
            let dcomp: IDCompositionDesktopDevice = DCompositionCreateDevice3(&d2d).or_else(|_| DCompositionCreateDevice2(&d2d))?;
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let resource_dc = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            Ok(Self { d3d, d2d, resource_dc, dcomp, wic, dwrite })
        }
    }

    fn to_pbgra(&self, src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
        unsafe {
            let converter = self.wic.CreateFormatConverter()?;
            converter.Initialize(
                src,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )?;
            converter.cast()
        }
    }

    /// Crop away transparent borders (square, centered on the content). Many apps' "large"
    /// icons are a small glyph sitting in a big empty canvas; trimming lets every icon fill its
    /// slot the same way, which is most of what makes a dock look cohesive.
    fn trim(&self, src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
        unsafe {
            let (mut w, mut h) = (0u32, 0u32);
            src.GetSize(&mut w, &mut h)?;
            if w == 0 || h == 0 {
                return Ok(src.clone());
            }
            let mut px = vec![0u8; (w * h * 4) as usize];
            src.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
            let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u32, 0u32);
            for y in 0..h {
                for x in 0..w {
                    if px[((y * w + x) * 4 + 3) as usize] > 16 {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x);
                        y1 = y1.max(y);
                    }
                }
            }
            if x1 < x0 || y1 < y0 {
                return Ok(src.clone());
            }
            let side = (x1 - x0 + 1).max(y1 - y0 + 1);
            if side as f32 >= w.min(h) as f32 * 0.92 {
                return Ok(src.clone());
            }
            let cx = (x0 + x1) / 2;
            let cy = (y0 + y1) / 2;
            let left = cx.saturating_sub(side / 2).min(w - side.min(w));
            let top = cy.saturating_sub(side / 2).min(h - side.min(h));
            let clip = self.wic.CreateBitmapClipper()?;
            let rect = WICRect { X: left as i32, Y: top as i32, Width: side.min(w) as i32, Height: side.min(h) as i32 };
            clip.Initialize(src, &rect)?;
            clip.cast()
        }
    }

    /// Decode `path`, scale it to cover `w`×`h` and center-crop.
    pub fn load_cover(&self, path: &Path, w: u32, h: u32) -> Result<IWICBitmapSource> {
        unsafe {
            let name = wide(path);
            let decoder = self.wic.CreateDecoderFromFilename(
                PCWSTR(name.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let (mut iw, mut ih) = (0u32, 0u32);
            frame.GetSize(&mut iw, &mut ih)?;

            let scale = f64::max(w as f64 / iw as f64, h as f64 / ih as f64);
            let sw = ((iw as f64 * scale).ceil() as u32).max(w);
            let sh = ((ih as f64 * scale).ceil() as u32).max(h);

            let scaler = self.wic.CreateBitmapScaler()?;
            scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeHighQualityCubic)?;

            let clipper = self.wic.CreateBitmapClipper()?;
            let crop = WICRect {
                X: ((sw - w) / 2) as i32,
                Y: ((sh - h) / 2) as i32,
                Width: w as i32,
                Height: h as i32,
            };
            clipper.Initialize(&scaler, &crop)?;
            self.to_pbgra(&clipper.cast()?)
        }
    }

    /// A D2D bitmap from premultiplied BGRA pixels (usable in any context of our device).
    pub fn bitmap_from_pixels(&self, px: &[u8], w: u32, h: u32) -> Option<ID2D1Bitmap> {
        use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_SIZE_U};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        unsafe {
            self.resource_dc
                .CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as *const _), w * 4, &props)
                .ok()?
                .cast()
                .ok()
        }
    }

    /// A DirectWrite text format. `family` e.g. "Segoe UI Variable Text" or "Segoe Fluent Icons".
    pub fn text_format(
        &self,
        family: &str,
        size: f32,
        weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
        align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
        wrap: bool,
    ) -> Option<windows::Win32::Graphics::DirectWrite::IDWriteTextFormat> {
        use windows::Win32::Graphics::DirectWrite::*;
        unsafe {
            let family = windows::core::HSTRING::from(family);
            let f = self
                .dwrite
                .CreateTextFormat(&family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, crate::i18n::font_locale())
                .ok()?;
            let _ = f.SetTextAlignment(align);
            let _ = f.SetParagraphAlignment(if wrap { DWRITE_PARAGRAPH_ALIGNMENT_NEAR } else { DWRITE_PARAGRAPH_ALIGNMENT_CENTER });
            let _ = f.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP });
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = f.SetTrimming(&trimming, None);
            Some(f)
        }
    }

    /// An image file (e.g. a package logo PNG), trimmed of transparent borders.
    pub fn file_image(&self, dc: &ID2D1DeviceContext, path: &std::path::Path) -> Option<ID2D1Bitmap> {
        unsafe {
            let name = wide(path);
            let decoder = self
                .wic
                .CreateDecoderFromFilename(PCWSTR(name.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let src = self.trim(&self.to_pbgra(&frame.cast().ok()?).ok()?).ok()?;
            dc.CreateBitmapFromWicBitmap(&src, None).ok()?.cast().ok()
        }
    }

    /// Convert an HICON into a D2D bitmap usable by any context of our D2D device.
    pub fn icon_bitmap(&self, dc: &ID2D1DeviceContext, icon: HICON) -> Result<ID2D1Bitmap> {
        unsafe {
            let bmp = self.wic.CreateBitmapFromHICON(icon)?;
            let src = self.trim(&self.to_pbgra(&bmp.cast()?)?)?;
            dc.CreateBitmapFromWicBitmap(&src, None)?.cast()
        }
    }
}

/// A DirectComposition surface shown in a window. Redraws only when `draw` is called.
pub struct Layer {
    _target: IDCompositionTarget,
    visual: IDCompositionVisual2,
    surface: Option<IDCompositionSurface>,
    size: (u32, u32),
    alpha: DXGI_ALPHA_MODE,
}

impl Layer {
    pub fn new(gfx: &Gfx, hwnd: HWND, alpha: DXGI_ALPHA_MODE) -> Result<Self> {
        unsafe {
            let target = gfx.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = gfx.dcomp.CreateVisual()?;
            target.SetRoot(&visual)?;
            Ok(Self { _target: target, visual, surface: None, size: (0, 0), alpha })
        }
    }

    /// The visual showing the layer's content (children render above it).
    pub fn visual(&self) -> &IDCompositionVisual2 {
        &self.visual
    }

    /// The drawn surface, once drawn (can be shown by other visuals too).
    pub fn surface(&self) -> Option<&IDCompositionSurface> {
        self.surface.as_ref()
    }

    /// Redraw the whole surface (`w`×`h` physical pixels). `f` draws in local pixel coordinates.
    pub fn draw(&mut self, gfx: &Gfx, w: u32, h: u32, f: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
        if w == 0 || h == 0 {
            return Ok(());
        }
        unsafe {
            if self.surface.is_none() || self.size != (w, h) {
                let s = gfx.dcomp.CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, self.alpha)?;
                self.visual.SetContent(&s)?;
                self.surface = Some(s);
                self.size = (w, h);
            }
            let surface = self.surface.as_ref().unwrap();
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = surface.BeginDraw(None, &mut offset)?;
            dc.SetDpi(96.0, 96.0); // 1 DIP == 1 physical pixel
            dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
            f(&dc);
            drop(dc);
            surface.EndDraw()?;
            gfx.dcomp.Commit()
        }
    }
}
