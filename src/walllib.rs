//! The Wallpaper Engine library: a glass popup with every downloaded wallpaper as a preview
//! card (title + what MyDock does with it). Clicking one sets it as wallpaper. Hovering a
//! card that can move (▶) plays it: its animated preview, or the video itself.
//!
//! Scene wallpapers show their full-size still (see `we_scene`) once it has been made; stills
//! that are missing are made in the background when the library opens.

use std::path::PathBuf;

use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;

use crate::gfx::Gfx;
use crate::popup::Popup;
use crate::wallpreview::{Player, Source};
use crate::we::{Item, Kind};

/// Popup timer that advances the hovered card's preview and hover transitions.
pub const TIMER_PREVIEW: usize = 21;
/// Hover highlight / enlargement ease in (and out on the card left).
const HOVER_MS: f32 = 200.0;
/// The mouse rests this long on a card before its preview starts (passing over cards doesn't
/// start decoding).
const DWELL_MS: u128 = 150;
/// The moving preview fades in over the still.
const FADE_MS: f32 = 350.0;

/// Ease-out cubic of `t` (clamped to 0..1).
fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

const W: f32 = 780.0;
const H: f32 = 620.0;
const PAD: f32 = 20.0;
const HEADER: f32 = 70.0;
const COLS: usize = 3;
const CELL_H: f32 = 196.0;
/// Thumbnail pixel size (16:9).
const TW: u32 = 448;
const TH: u32 = 252;

pub fn radius() -> f32 {
    22.0
}

/// Centered on `monitor`.
pub fn rect_for(monitor: RECT, s: f32) -> RECT {
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    let left = monitor.left + ((monitor.right - monitor.left) - w) / 2;
    let top = monitor.top + ((monitor.bottom - monitor.top) - h) / 2;
    RECT { left, top, right: left + w, bottom: top + h }
}

pub enum Action {
    Nothing,
    Redraw,
    Close,
    Pick(PathBuf),
}

pub struct WallLib {
    pub popup: Popup,
    items: Vec<Item>,
    thumbs: Vec<Option<ID2D1Bitmap>>,
    /// What can move per card (▶).
    sources: Vec<Option<Source>>,
    /// The hovered card's playing preview.
    playing: Option<(usize, Player)>,
    hover: Option<usize>,
    /// The card the mouse just left (eases back).
    prev_hover: Option<usize>,
    hover_at: std::time::Instant,
    /// The hovered card's preview is due to start (after DWELL_MS).
    pending: bool,
    /// When the preview's first picture arrived (fade-in).
    live_at: Option<std::time::Instant>,
    scroll: f32,
    /// The wallpaper set right now (marked in the grid).
    current: Option<PathBuf>,
}

impl WallLib {
    pub fn new(popup: Popup, gfx: &Gfx, items: Vec<Item>, current: Option<PathBuf>) -> Self {
        // Make the scene stills that are missing, in the background (next time the cards are
        // sharp, and picking them is instant).
        let missing: Vec<PathBuf> = items.iter().filter(|i| i.kind == Kind::Scene && crate::we_scene::cached(&i.dir).is_none()).map(|i| i.dir.clone()).collect();
        if !missing.is_empty() {
            std::thread::spawn(move || {
                unsafe {
                    let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                }
                for dir in missing {
                    crate::we_scene::ensure(&dir);
                }
            });
        }
        let sources = items
            .iter()
            .map(|it| crate::wallpreview::source_for(it.preview.as_deref(), if it.kind == Kind::Video { it.file.as_deref() } else { None }))
            .collect();
        let thumbs = items
            .iter()
            .map(|it| {
                let still = if it.kind == Kind::Scene { crate::we_scene::cached(&it.dir) } else { None };
                let p = still.as_ref().or(it.preview.as_ref())?;
                unsafe {
                    let src = gfx.load_cover(p, TW, TH).ok()?;
                    let mut px = vec![0u8; (TW * TH * 4) as usize];
                    src.CopyPixels(std::ptr::null(), TW * 4, &mut px).ok()?;
                    gfx.bitmap_from_pixels(&px, TW, TH)
                }
            })
            .collect();
        Self { popup, items, thumbs, sources, playing: None, hover: None, prev_hover: None, hover_at: std::time::Instant::now(), pending: false, live_at: None, scroll: 0.0, current }
    }

    fn s(&self) -> f32 {
        self.popup.s
    }

    /// The grid area (popup pixels).
    fn viewport(&self) -> D2D_RECT_F {
        let s = self.s();
        D2D_RECT_F { left: PAD * s, top: HEADER * s, right: (W - PAD) * s, bottom: (H - PAD * 0.5) * s }
    }

    fn cell(&self, k: usize) -> D2D_RECT_F {
        let s = self.s();
        let v = self.viewport();
        let cw = (v.right - v.left) / COLS as f32;
        let (row, col) = (k / COLS, k % COLS);
        let left = v.left + col as f32 * cw;
        let top = v.top + row as f32 * CELL_H * s - self.scroll;
        D2D_RECT_F { left, top, right: left + cw, bottom: top + CELL_H * s }
    }

    fn max_scroll(&self) -> f32 {
        let v = self.viewport();
        let rows = self.items.len().div_ceil(COLS);
        (rows as f32 * CELL_H * self.s() - (v.bottom - v.top)).max(0.0)
    }

    fn at(&self, x: f32, y: f32) -> Option<usize> {
        let v = self.viewport();
        if x < v.left || x >= v.right || y < v.top || y >= v.bottom {
            return None;
        }
        (0..self.items.len()).find(|&k| {
            let r = self.cell(k);
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
    }

    pub fn on_mouse_move(&mut self, _gfx: &Gfx, x: f32, y: f32) -> Action {
        let h = self.at(x, y);
        if h == self.hover {
            return Action::Nothing;
        }
        self.prev_hover = self.hover;
        self.hover = h;
        self.hover_at = std::time::Instant::now();
        self.playing = None;
        self.live_at = None;
        self.pending = h.is_some_and(|k| self.sources.get(k).is_some_and(|s| s.is_some()));
        // The timer drives the transitions (and the preview once it plays).
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetTimer(self.popup.hwnd, TIMER_PREVIEW, 15, None);
        }
        Action::Redraw
    }

    /// Timer: start the preview after the dwell, advance it, run the transitions.
    pub fn tick(&mut self, gfx: &Gfx) -> Action {
        let mut redraw = false;
        if self.pending && self.hover_at.elapsed().as_millis() >= DWELL_MS {
            self.pending = false;
            if let Some(k) = self.hover {
                if let Some(Some(source)) = self.sources.get(k) {
                    self.playing = Player::start(gfx, source, (TW, TH)).map(|p| (k, p));
                }
            }
        }
        if let Some((_, p)) = &mut self.playing {
            redraw |= p.tick(gfx);
            if self.live_at.is_none() && p.picture().is_some() {
                self.live_at = Some(std::time::Instant::now());
                redraw = true;
            }
        }
        let hovering = self.hover_at.elapsed().as_secs_f32() * 1000.0 < HOVER_MS + 30.0;
        let fading = self.live_at.is_some_and(|t| t.elapsed().as_secs_f32() * 1000.0 < FADE_MS + 30.0);
        redraw |= hovering || fading;
        if !hovering && !fading && self.playing.is_none() && !self.pending {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.popup.hwnd, TIMER_PREVIEW);
            }
        }
        if redraw {
            Action::Redraw
        } else {
            Action::Nothing
        }
    }

    pub fn on_wheel(&mut self, delta: i16) -> Action {
        let next = (self.scroll - delta as f32 / 120.0 * 90.0 * self.s()).clamp(0.0, self.max_scroll());
        if (next - self.scroll).abs() < 0.5 {
            return Action::Nothing;
        }
        self.scroll = next;
        self.hover = None;
        self.prev_hover = None;
        self.playing = None;
        self.pending = false;
        self.live_at = None;
        Action::Redraw
    }

    pub fn on_click(&self, x: f32, y: f32) -> Action {
        let Some(k) = self.at(x, y) else { return Action::Nothing };
        let item = &self.items[k];
        // A scene: its full-size still (made now if the background pass hasn't yet).
        if item.kind == Kind::Scene {
            if let Some(p) = crate::we_scene::ensure(&item.dir) {
                return Action::Pick(p);
            }
        }
        match item.wallpaper_path() {
            Some(p) => Action::Pick(p),
            None => Action::Nothing,
        }
    }

    pub fn draw(&self, gfx: &Gfx) {
        let s = self.s();
        let v = self.viewport();
        let cells: Vec<D2D_RECT_F> = (0..self.items.len()).map(|k| self.cell(k)).collect();
        let animated = self.items.iter().filter(|i| i.kind.animated()).count();
        let hp = ease(self.hover_at.elapsed().as_secs_f32() * 1000.0 / HOVER_MS);
        let live_p = self.live_at.map(|t| ease(t.elapsed().as_secs_f32() * 1000.0 / FADE_MS)).unwrap_or(0.0);
        let card_p = |k: usize| {
            if self.hover == Some(k) {
                hp
            } else if self.prev_hover == Some(k) {
                1.0 - hp
            } else {
                0.0
            }
        };
        let _ = self.popup.redraw(|dc| unsafe {
            let brush = |a: f32| dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a }, None).ok();
            let fmt = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| {
                let f = gfx.text_format("Segoe UI Variable Text", size * s, weight, align, false)?;
                if let Ok(sign) = gfx.dwrite.CreateEllipsisTrimmingSign(&f) {
                    let t = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                    let _ = f.SetTrimming(&t, &sign);
                }
                let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                Some(f)
            };
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, a: f32| {
                if let (Some(f), Some(b)) = (f, brush(a)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };

            // Header.
            text(crate::i18n::tr("Wallpaper Engine 壁纸库"), &fmt(18.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING), D2D_RECT_F { left: PAD * s, top: 14.0 * s, right: (W - PAD) * s, bottom: 40.0 * s }, 0.98);
            let sub = if self.items.is_empty() {
                crate::i18n::tr("没有找到 Wallpaper Engine 的壁纸（Steam 创意工坊下载的内容）").to_string()
            } else {
                crate::i18n::fill(crate::i18n::tr("{} 个壁纸 · {} 个可动态播放（视频、网页），场景壁纸用高清静态图 · 鼠标移到 ▶ 卡片上预览动态"), &[&self.items.len(), &animated])
            };
            text(&sub, &fmt(12.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING), D2D_RECT_F { left: PAD * s, top: 40.0 * s, right: (W - PAD) * s, bottom: 60.0 * s }, 0.62);

            dc.PushAxisAlignedClip(&v, D2D1_ANTIALIAS_MODE_ALIASED);
            let title_f = fmt(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
            let badge_f = fmt(10.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER);
            for (k, c) in cells.iter().enumerate() {
                if c.bottom < v.top || c.top > v.bottom {
                    continue;
                }
                let item = &self.items[k];
                let inset = 6.0 * s;
                let card = D2D_RECT_F { left: c.left + inset, top: c.top + inset, right: c.right - inset, bottom: c.bottom - inset };
                // Hover eases in (and out on the card just left): highlight + slight lift.
                let p = card_p(k);
                if p > 0.0 {
                    if let Some(b) = brush(0.10 * p) {
                        dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: card, radiusX: 14.0 * s, radiusY: 14.0 * s }, &b);
                    }
                }
                let pad = 8.0 * s;
                let tw = card.right - card.left - 2.0 * pad;
                let grow = 3.0 * s * p;
                let thumb = D2D_RECT_F { left: card.left + pad - grow, top: card.top + pad - grow, right: card.left + pad + tw + grow, bottom: card.top + pad + tw * 9.0 / 16.0 + grow };
                let rr = D2D1_ROUNDED_RECT { rect: thumb, radiusX: 10.0 * s, radiusY: 10.0 * s };
                let mut drawn = false;
                // Cover-fit a picture (previews are often square) into the thumbnail.
                let fill = |bmp: &ID2D1Bitmap, (pw, ph): (u32, u32), opacity: f32| -> bool {
                    let Ok(bb) = dc.CreateBitmapBrush(bmp, None, None) else { return false };
                    let (tw, th) = (thumb.right - thumb.left, thumb.bottom - thumb.top);
                    let k2 = (tw / pw as f32).max(th / ph as f32);
                    let (ox, oy) = (thumb.left + (tw - pw as f32 * k2) / 2.0, thumb.top + (th - ph as f32 * k2) / 2.0);
                    bb.SetTransform(&Matrix3x2 { M11: k2, M12: 0.0, M21: 0.0, M22: k2, M31: ox, M32: oy });
                    bb.SetInterpolationMode(D2D1_BITMAP_INTERPOLATION_MODE_LINEAR);
                    bb.SetOpacity(opacity);
                    dc.FillRoundedRectangle(&rr, &bb);
                    true
                };
                if let Some(bmp) = self.thumbs.get(k).and_then(|t| t.as_ref()) {
                    drawn = fill(bmp, (TW, TH), 1.0);
                }
                // The hovered card's preview crossfades in over the still.
                let live = self.playing.as_ref().filter(|(pk, _)| *pk == k).and_then(|(_, p)| p.picture());
                let live_alpha = if live.is_some() { live_p } else { 0.0 };
                if let Some((bmp, size)) = live {
                    drawn |= fill(bmp, size, live_alpha);
                }
                // Can move on hover: a small ▶ in the corner (fades once it plays).
                if self.sources.get(k).is_some_and(|s| s.is_some()) && live_alpha < 0.99 {
                    let d = 22.0 * s;
                    let mark = D2D_RECT_F { left: thumb.right - d - 8.0 * s, top: thumb.top + 8.0 * s, right: thumb.right - 8.0 * s, bottom: thumb.top + 8.0 * s + d };
                    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.55 }, None) {
                        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: (mark.left + mark.right) / 2.0, y: (mark.top + mark.bottom) / 2.0 }, radiusX: d / 2.0, radiusY: d / 2.0 }, &b);
                    }
                    if let (Some(f), Some(b)) = (gfx.text_format("Segoe Fluent Icons", 9.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false), brush(0.95)) {
                        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                        let t: Vec<u16> = "\u{E768}".encode_utf16().collect();
                        dc.DrawText(&t, &f, &mark, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                }
                if !drawn {
                    if let Some(b) = brush(0.12) {
                        dc.FillRoundedRectangle(&rr, &b);
                    }
                }
                // The wallpaper in use.
                let is_current = self.current.is_some() && item.wallpaper_path() == self.current;
                if is_current {
                    if let Some(b) = brush(0.95) {
                        dc.DrawRoundedRectangle(&rr, &b, 2.5 * s, None);
                    }
                }
                // Type badge.
                let kind_label = if item.kind == Kind::Scene && crate::we_scene::cached(&item.dir).is_some() { crate::i18n::tr("场景 · 高清静态") } else { item.kind.label() };
                let label = if is_current { crate::i18n::fill(crate::i18n::tr("使用中 · {}"), &[&kind_label]) } else { kind_label.to_string() };
                let bw = (label.chars().count() as f32 * 11.0 + 16.0) * s;
                let badge = D2D_RECT_F { left: thumb.left + 8.0 * s, top: thumb.top + 8.0 * s, right: thumb.left + 8.0 * s + bw, bottom: thumb.top + 28.0 * s };
                if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.55 }, None) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: badge, radiusX: 10.0 * s, radiusY: 10.0 * s }, &b);
                }
                text(&label, &badge_f, badge, if item.kind.animated() { 0.98 } else { 0.8 });
                text(&item.title, &title_f, D2D_RECT_F { left: thumb.left + 2.0 * s, top: thumb.bottom + 6.0 * s, right: thumb.right, bottom: card.bottom - 2.0 * s }, 0.95);
            }
            dc.PopAxisAlignedClip();
        });
    }
}
