//! Static image wallpaper drawn once into a DirectComposition layer.
//!
//! Why DirectComposition: on Win11 24H2 the wallpaper windows are children of `Progman`, which
//! is composed without a redirection bitmap, so classic HWND rendering only showed up in patches.
//! A DComp visual is handed straight to DWM and retained — no WM_PAINT work, zero idle CPU.

use std::path::Path;

use windows::core::Result;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
use windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE;

use crate::gfx::{Gfx, Layer};
use crate::util::log;

pub struct Surface {
    pub layer: Layer,
}

impl Surface {
    pub fn new(gfx: &Gfx, hwnd: HWND, w: u32, h: u32, path: &Path) -> Result<Self> {
        let mut layer = Layer::new(gfx, hwnd, DXGI_ALPHA_MODE_IGNORE)?;
        let image = gfx.load_cover(path, w, h);
        if let Err(e) = &image {
            log!("failed to load {path:?}: {e}");
        }
        layer.draw(gfx, w, h, |dc| unsafe {
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }));
            if let Ok(src) = &image {
                if let Ok(bitmap) = dc.CreateBitmapFromWicBitmap(src, None) {
                    let rect = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
                    dc.DrawBitmap(&bitmap, Some(&rect), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
                }
            }
        })?;
        Ok(Self { layer })
    }
}
