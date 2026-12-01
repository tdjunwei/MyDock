//! Desktop music visualizer: a mirrored spectrum with a soft reflection and a bass glow,
//! on the wallpaper layer (under every window, above the wallpaper) of one monitor.
//!
//! Bars are DirectComposition visuals sharing one pre-drawn gradient texture; each frame only
//! their transforms change (one commit), and nothing runs while it's silent.

use std::rc::Rc;

use windows::core::{Interface, Result};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM};

use crate::audio::{Spectrum, BANDS};
use crate::gfx::Gfx;
use crate::wallpaper::DeskScreen;

const BAR_W: f32 = 6.0;
const BAR_GAP: f32 = 4.0;
const MAX_H: f32 = 130.0;
/// Baseline above the bottom of the monitor (clears the dock).
const LIFT: f32 = 150.0;
const GLOW_W: f32 = 760.0;
const GLOW_H: f32 = 260.0;

pub struct Viz {
    gfx: Rc<Gfx>,
    s: f32,
    overlay: Option<IDCompositionVisual2>,
    root: Option<IDCompositionVisual2>,
    bars: Vec<(IDCompositionVisual2, IDCompositionVisual2)>,
    bar_surface: Option<IDCompositionSurface>,
    glow: Option<IDCompositionVisual2>,
    glow_surface: Option<IDCompositionSurface>,
    accent: (f32, f32, f32),
    shown: bool,
    smooth: Vec<f32>,
    /// Screen points along the spectrum band (to tell whether windows cover it).
    probes: Vec<POINT>,
    visible: bool,
    frames: u32,
}

impl Viz {
    pub fn new(gfx: Rc<Gfx>, s: f32) -> Self {
        Self { gfx, s, overlay: None, root: None, bars: Vec::new(), bar_surface: None, glow: None, glow_surface: None, accent: (1.0, 1.0, 1.0), shown: false, smooth: vec![0.0; BANDS * 2], probes: Vec::new(), visible: true, frames: 0 }
    }

    /// Attach to `screen` (the wallpaper window of the chosen monitor), or detach (None).
    /// Already showing on this screen (re-attaching would rebuild it: a visible flash).
    pub fn attached_to(&self, screen: Option<&DeskScreen>) -> bool {
        match (screen, &self.overlay) {
            (Some(sc), Some(o)) => windows::core::Interface::as_raw(&sc.overlay) == windows::core::Interface::as_raw(o),
            (None, None) => true,
            _ => false,
        }
    }

    pub fn attach(&mut self, screen: Option<&DeskScreen>) {
        self.detach();
        let Some(sc) = screen else { return };
        if let Err(e) = self.build(sc) {
            crate::util::log!("visualizer failed: {e}");
            self.detach();
        }
    }

    fn detach(&mut self) {
        if let (Some(o), Some(r)) = (&self.overlay, &self.root) {
            unsafe {
                let _ = o.RemoveVisual(r);
                let _ = self.gfx.dcomp.Commit();
            }
        }
        self.overlay = None;
        self.root = None;
        self.bars.clear();
        self.glow = None;
        self.shown = false;
    }

    fn build(&mut self, sc: &DeskScreen) -> Result<()> {
        let s = self.s;
        let dev = &self.gfx.dcomp;
        let (mw, mh) = ((sc.monitor.right - sc.monitor.left) as f32, (sc.monitor.bottom - sc.monitor.top) as f32);
        let base = mh - LIFT * s;
        let (bw, gap, max_h) = (BAR_W * s, BAR_GAP * s, MAX_H * s);
        let n = BANDS * 2;
        let total = n as f32 * (bw + gap) - gap;
        let left = (mw - total) / 2.0;
        unsafe {
            let root = dev.CreateVisual()?;
            if let Ok(v3) = root.cast::<IDCompositionVisual3>() {
                v3.SetOpacity2(0.0)?;
            }
            // Glow first (behind the bars).
            let glow = dev.CreateVisual()?;
            glow.SetOffsetX2(((mw - GLOW_W * s) / 2.0).round())?;
            glow.SetOffsetY2((base - GLOW_H * s * 0.5).round())?;
            root.AddVisual(&glow, false, None)?;
            let mut bars = Vec::new();
            for k in 0..n {
                let x = (left + k as f32 * (bw + gap)).round();
                let up = dev.CreateVisual()?;
                up.SetOffsetX2(x)?;
                up.SetOffsetY2((base - max_h).round())?;
                let down = dev.CreateVisual()?;
                down.SetOffsetX2(x)?;
                down.SetOffsetY2(base.round() + 2.0 * s)?;
                if let Ok(v3) = down.cast::<IDCompositionVisual3>() {
                    v3.SetOpacity2(0.28)?;
                }
                root.AddVisual(&up, false, None)?;
                root.AddVisual(&down, false, None)?;
                bars.push((up, down));
            }
            sc.overlay.AddVisual(&root, false, None)?;
            self.probes = (0..7)
                .map(|k| POINT { x: sc.monitor.left + (left + total * k as f32 / 6.0) as i32, y: sc.monitor.top + (base - max_h * 0.3) as i32 })
                .collect();
            self.overlay = Some(sc.overlay.clone());
            self.root = Some(root);
            self.glow = Some(glow);
            self.bars = bars;
        }
        self.paint()?;
        self.apply(&[0.0; BANDS * 2], 0.0);
        unsafe {
            self.gfx.dcomp.Commit()?;
        }
        Ok(())
    }

    /// Bar texture and glow in the current accent colour.
    fn paint(&mut self) -> Result<()> {
        let s = self.s;
        let (r, g, b) = self.accent;
        let dev = &self.gfx.dcomp;
        let (bw, max_h) = ((BAR_W * s).round() as u32, (MAX_H * s).round() as u32);
        let (gw, gh) = ((GLOW_W * s) as u32, (GLOW_H * s) as u32);
        unsafe {
            let bar = dev.CreateSurface(bw.max(1), max_h.max(1), DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
            draw(&bar, |dc| {
                let rt: &ID2D1RenderTarget = dc;
                let stops = [
                    D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 } },
                    D2D1_GRADIENT_STOP { position: 0.35, color: D2D1_COLOR_F { r, g, b, a: 0.9 } },
                    D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { r, g, b, a: 0.55 } },
                ];
                if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
                    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 }, endPoint: D2D_POINT_2F { x: 0.0, y: max_h as f32 } };
                    if let Ok(brush) = rt.CreateLinearGradientBrush(&props, None, &coll) {
                        let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: 0.0, top: 0.0, right: bw as f32, bottom: max_h as f32 }, radiusX: bw as f32 / 2.0, radiusY: bw as f32 / 2.0 };
                        dc.FillRoundedRectangle(&rr, &brush);
                    }
                }
            })?;
            for (up, down) in &self.bars {
                up.SetContent(&bar)?;
                down.SetContent(&bar)?;
            }
            self.bar_surface = Some(bar);

            let glow = dev.CreateSurface(gw.max(1), gh.max(1), DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
            draw(&glow, |dc| {
                let rt: &ID2D1RenderTarget = dc;
                let stops = [
                    D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { r, g, b, a: 0.55 } },
                    D2D1_GRADIENT_STOP { position: 0.5, color: D2D1_COLOR_F { r, g, b, a: 0.18 } },
                    D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { r, g, b, a: 0.0 } },
                ];
                if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
                    let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: D2D_POINT_2F { x: gw as f32 / 2.0, y: gh as f32 / 2.0 },
                        gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        radiusX: gw as f32 / 2.0,
                        radiusY: gh as f32 / 2.0,
                    };
                    if let Ok(brush) = rt.CreateRadialGradientBrush(&props, None, &coll) {
                        dc.FillRectangle(&D2D_RECT_F { left: 0.0, top: 0.0, right: gw as f32, bottom: gh as f32 }, &brush);
                    }
                }
            })?;
            if let Some(v) = &self.glow {
                v.SetContent(&glow)?;
            }
            self.glow_surface = Some(glow);
        }
        Ok(())
    }

    /// Follow the artwork colour (from the island).
    pub fn set_accent(&mut self, accent: (f32, f32, f32)) {
        let diff = (accent.0 - self.accent.0).abs() + (accent.1 - self.accent.1).abs() + (accent.2 - self.accent.2).abs();
        if diff < 0.02 || self.root.is_none() {
            self.accent = accent;
            return;
        }
        self.accent = accent;
        let _ = self.paint();
        unsafe {
            let _ = self.gfx.dcomp.Commit();
        }
    }

    /// One frame. Returns whether it is animating (call again soon) or idle.
    pub fn tick(&mut self, spec: &Spectrum) -> bool {
        if self.root.is_none() {
            return false;
        }
        // Nothing to animate if windows cover the band (checked about twice a second).
        self.frames = self.frames.wrapping_add(1);
        if self.frames % 15 == 1 || !self.visible {
            self.visible = self.probes.iter().any(|p| on_desktop(*p));
        }
        let active = spec.active && self.visible;
        if active != self.shown {
            self.shown = active;
            self.fade(active);
        }
        if !active {
            // Let the fade finish, then idle.
            return false;
        }
        // Mirror: highs on the outside, bass in the middle.
        let mut target = [0f32; BANDS * 2];
        for b in 0..BANDS {
            let v = spec.bands[b];
            target[BANDS - 1 - b] = v;
            target[BANDS + b] = v;
        }
        for (cur, t) in self.smooth.iter_mut().zip(target) {
            *cur = if t > *cur { *cur + (t - *cur) * 0.7 } else { *cur * 0.8 + t * 0.2 };
        }
        let levels: Vec<f32> = self.smooth.clone();
        self.apply(&levels, spec.bass);
        unsafe {
            let _ = self.gfx.dcomp.Commit();
        }
        true
    }

    fn apply(&self, levels: &[f32], bass: f32) {
        let max_h = (MAX_H * self.s).round();
        unsafe {
            for ((up, down), v) in self.bars.iter().zip(levels) {
                let hs = v.clamp(0.04, 1.0);
                let _ = up.SetTransform2(&Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: hs, M31: 0.0, M32: max_h * (1.0 - hs) });
                let r = 0.35 * hs;
                let _ = down.SetTransform2(&Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: -r, M31: 0.0, M32: max_h * r });
            }
            if let Some(g) = &self.glow {
                let (gw, gh) = (GLOW_W * self.s, GLOW_H * self.s);
                let k = 0.85 + 0.35 * bass;
                let _ = g.SetTransform2(&Matrix3x2 { M11: k, M12: 0.0, M21: 0.0, M22: k, M31: gw * (1.0 - k) / 2.0, M32: gh * (1.0 - k) / 2.0 });
                if let Ok(v3) = g.cast::<IDCompositionVisual3>() {
                    let _ = v3.SetOpacity2((0.25 + 0.75 * bass).min(1.0));
                }
            }
        }
    }

    fn fade(&self, show: bool) {
        let Some(root) = &self.root else { return };
        unsafe {
            let Ok(v3) = root.cast::<IDCompositionVisual3>() else { return };
            let Ok(a) = self.gfx.dcomp.CreateAnimation() else { return };
            let (from, to, t) = if show { (0.0f32, 1.0f32, 0.35f32) } else { (1.0, 0.0, 0.8) };
            let d = to - from;
            let _ = a.AddCubic(0.0, from, 3.0 * d / t, -3.0 * d / (t * t), d / (t * t * t));
            let _ = a.End(t as f64, to);
            let _ = v3.SetOpacity(&a);
        }
    }
}

impl Drop for Viz {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Whether the desktop itself (not a window) is at `pt`.
fn on_desktop(pt: POINT) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetClassNameW, WindowFromPoint, GA_ROOT};
    unsafe {
        let h = WindowFromPoint(pt);
        if h.0.is_null() {
            return false;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(GetAncestor(h, GA_ROOT), &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        class == "Progman" || class == "WorkerW"
    }
}

/// Fill a whole DComp surface with D2D.
unsafe fn draw(surface: &IDCompositionSurface, f: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
    let mut offset = POINT::default();
    let dc: ID2D1DeviceContext = surface.BeginDraw(None, &mut offset)?;
    dc.SetDpi(96.0, 96.0);
    dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
    dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
    f(&dc);
    drop(dc);
    surface.EndDraw()
}
