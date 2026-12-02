//! Spotlight (Alt+Space): a glass search bar in the upper part of the screen that grows into
//! results as you type — apps first, then a web search for the text. Up / Down pick a row,
//! Enter opens it, Esc (or clicking elsewhere) closes.

use std::rc::Rc;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;

use crate::apps::{AppEntry, Catalog};
use crate::comp::{self, v2, v3, Comp};
use crate::gfx::Gfx;
use crate::popup::Popup;

// Layout in DIPs.
const W: f32 = 640.0;
const FIELD: f32 = 56.0;
const ROW: f32 = 46.0;
const PAD: f32 = 8.0;
const MAX_APPS: usize = 7;
const UI_FONT: &str = "Segoe UI Variable Text";
const ICON_FONT: &str = "Segoe Fluent Icons";

pub enum Action {
    Nothing,
    Redraw,
    Close,
}

pub struct Spotlight {
    pub popup: Popup,
    comp: Rc<Comp>,
    query: String,
    results: Vec<AppEntry>,
    sel: usize,
    caret: windows::UI::Composition::SpriteVisual,
    /// The cursor's screen position at the last move that counted (see `on_mouse_move`).
    cursor: windows::Win32::Foundation::POINT,
    /// The caret's x in the field, where an IME composes (see `place_ime`).
    caret_x: std::cell::Cell<f32>,
}

/// Where it opens: centered, a fifth of the way down the monitor (just the field at first).
pub fn rect_for(monitor: RECT, s: f32) -> RECT {
    let w = (W * s).round() as i32;
    let left = monitor.left + ((monitor.right - monitor.left) - w) / 2;
    let top = monitor.top + ((monitor.bottom - monitor.top) as f32 * 0.2) as i32;
    RECT { left, top, right: left + w, bottom: top + (FIELD * s).round() as i32 }
}

pub fn radius() -> f32 {
    18.0
}

impl Spotlight {
    pub fn new(popup: Popup, comp: Rc<Comp>) -> Result<Self> {
        let s = popup.s;
        let caret = comp.sprite_with_color(comp::color(240, 255, 255, 255))?;
        caret.SetSize(v2((1.5 * s).max(1.0).round(), (22.0 * s).round()))?;
        popup.add(&caret.cast()?)?;
        let me = Self { popup, comp, query: String::new(), results: Vec::new(), sel: 0, caret, cursor: screen_cursor(), caret_x: std::cell::Cell::new(56.0 * s) };
        me.blink();
        Ok(me)
    }

    fn s(&self) -> f32 {
        self.popup.s
    }

    /// Result rows: the apps, then "search the web" (none while the field is empty).
    fn rows(&self) -> usize {
        if self.query.trim().is_empty() {
            0
        } else {
            self.results.len() + 1
        }
    }

    fn row_rect(&self, i: usize) -> D2D_RECT_F {
        let s = self.s();
        let top = (FIELD + 1.0 + PAD / 2.0) * s + i as f32 * ROW * s;
        D2D_RECT_F { left: PAD * s, top, right: self.popup.w - PAD * s, bottom: top + ROW * s }
    }

    fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        (0..self.rows()).find(|&i| {
            let r = self.row_rect(i);
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
    }

    fn blink(&self) {
        let c = &self.comp.compositor;
        let Ok(anim) = c.CreateScalarKeyFrameAnimation() else { return };
        for (t, v) in [(0.0, 1.0), (0.46, 1.0), (0.5, 0.0), (0.96, 0.0), (1.0, 1.0)] {
            let _ = anim.InsertKeyFrame(t, v);
        }
        let _ = anim.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(1060)));
        let _ = anim.SetIterationBehavior(windows::UI::Composition::AnimationIterationBehavior::Forever);
        let _ = self.caret.StartAnimation(windows::core::h!("Opacity"), &anim);
    }

    /// New text: search again and grow / shrink to fit the results.
    fn requery(&mut self, catalog: &mut Catalog) {
        let q = self.query.trim().to_lowercase();
        self.results = if q.is_empty() {
            Vec::new()
        } else {
            let mut found = catalog.search(&q);
            // Names starting with the text first, then words starting with it, then the rest.
            found.sort_by_key(|e| {
                let name = e.name.to_lowercase();
                let rank = if name.starts_with(&q) {
                    0
                } else if name.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(&q)) {
                    1
                } else {
                    2
                };
                (rank, name.len())
            });
            found.truncate(MAX_APPS);
            found
        };
        self.sel = 0;
        let s = self.s();
        let rows = self.rows();
        let h = if rows == 0 { FIELD * s } else { (FIELD + 1.0 + PAD) * s + rows as f32 * ROW * s };
        let comp = self.comp.clone();
        let _ = self.popup.resize(&comp, h);
    }

    /// Put an IME's composition and candidate windows at the caret (Chinese, Japanese input...);
    /// the text it commits comes back as WM_CHAR.
    pub fn place_ime(&self) {
        use windows::Win32::UI::Input::Ime::*;
        let s = self.s();
        let x = self.caret_x.get() as i32;
        let hwnd = self.popup.hwnd;
        unsafe {
            let himc = ImmGetContext(hwnd);
            if himc.is_invalid() {
                return;
            }
            let at = |y: f32| windows::Win32::Foundation::POINT { x, y: y as i32 };
            let comp = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: at((FIELD * s - 26.0 * s) / 2.0), ..Default::default() };
            let _ = ImmSetCompositionWindow(himc, &comp);
            let cand = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_CANDIDATEPOS, ptCurrentPos: at(FIELD * s), ..Default::default() };
            let _ = ImmSetCandidateWindow(himc, &cand);
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }

    pub fn on_char(&mut self, ch: char, catalog: &mut Catalog) -> Action {
        match ch {
            '\u{8}' => {
                self.query.pop();
            }
            '\u{7f}' => self.query.clear(),
            '\r' => return self.open(self.sel),
            '\u{1b}' => return Action::Close,
            c if !c.is_control() => self.query.push(c),
            _ => return Action::Nothing,
        }
        self.requery(catalog);
        self.blink();
        Action::Redraw
    }

    /// Up / Down move the selection, Esc closes.
    pub fn on_key(&mut self, vk: u16) -> Action {
        let rows = self.rows();
        match vk {
            0x1B => Action::Close,
            0x26 if rows > 0 => {
                self.sel = (self.sel + rows - 1) % rows;
                Action::Redraw
            }
            0x28 if rows > 0 => {
                self.sel = (self.sel + 1) % rows;
                Action::Redraw
            }
            _ => Action::Nothing,
        }
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> Action {
        // Growing under a resting cursor also sends moves: only a real one selects.
        let p = screen_cursor();
        if p == self.cursor {
            return Action::Nothing;
        }
        self.cursor = p;
        match self.row_at(x, y) {
            Some(i) if i != self.sel => {
                self.sel = i;
                Action::Redraw
            }
            _ => Action::Nothing,
        }
    }

    pub fn on_click(&mut self, x: f32, y: f32) -> Action {
        match self.row_at(x, y) {
            Some(i) => self.open(i),
            None => Action::Nothing,
        }
    }

    /// Open row `i`: an app, or the web search.
    fn open(&self, i: usize) -> Action {
        if self.rows() == 0 {
            return Action::Nothing;
        }
        match self.results.get(i) {
            Some(app) => app.launch(),
            None => crate::bar::launch_target(&format!("https://www.bing.com/search?q={}", url_encode(self.query.trim()))),
        }
        Action::Close
    }

    pub fn draw(&self, gfx: &Gfx, catalog: &mut Catalog) {
        let s = self.s();
        let w = self.popup.w;
        let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
        let icons: Vec<Option<ID2D1Bitmap>> = self.results.iter().map(|e| catalog.icon(e)).collect();
        let rows: Vec<D2D_RECT_F> = (0..self.rows()).map(|i| self.row_rect(i)).collect();
        let query = self.query.clone();
        let names: Vec<String> = self.results.iter().map(|e| e.name.clone()).collect();
        let sel = self.sel;
        let caret = self.caret.clone();
        let caret_x = &self.caret_x;
        let _ = self.popup.redraw(|dc| unsafe {
            dc.Clear(None);
            let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
                if let (Some(f), Some(b)) = (f, brush(c)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            // The field: magnifier, then the text (or a hint) and the caret.
            let field = D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: FIELD * s };
            let glyph = gfx.text_format(ICON_FONT, 20.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            text("\u{E721}", &glyph, D2D_RECT_F { right: 56.0 * s, ..field }, ink(0.75));
            let big = gfx.text_format(UI_FONT, 20.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, false);
            let typed_rect = D2D_RECT_F { left: 56.0 * s, right: w - 20.0 * s, ..field };
            if query.is_empty() {
                text(crate::i18n::tr("Spotlight 搜索"), &big, typed_rect, ink(0.5));
            } else {
                text(&query, &big, typed_rect, ink(0.96));
            }
            let typed = if query.is_empty() { 0.0 } else { text_width(gfx, &query, &big, typed_rect.right - typed_rect.left) };
            let ch = (22.0 * s).round();
            let cx = (typed_rect.left + typed + 1.0 * s).min(typed_rect.right).round();
            caret_x.set(cx);
            let _ = caret.SetOffset(v3(cx, ((FIELD * s - ch) / 2.0).round(), 0.0));
            if rows.is_empty() {
                return;
            }
            // Divider, then the rows.
            if let Some(b) = brush(ink(0.14)) {
                dc.FillRectangle(&D2D_RECT_F { left: 14.0 * s, top: FIELD * s, right: w - 14.0 * s, bottom: FIELD * s + s.max(1.0) }, &b);
            }
            let label = gfx.text_format(UI_FONT, 14.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, false);
            let small = gfx.text_format(ICON_FONT, 18.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            for (i, r) in rows.iter().enumerate() {
                if i == sel {
                    if let Some(b) = brush(D2D1_COLOR_F { r: 0.25, g: 0.5, b: 1.0, a: 0.55 }) {
                        dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: *r, radiusX: 10.0 * s, radiusY: 10.0 * s }, &b);
                    }
                }
                let icon = 30.0 * s;
                let ix = r.left + 10.0 * s;
                let iy = r.top + (ROW * s - icon) / 2.0;
                let name_rect = D2D_RECT_F { left: ix + icon + 12.0 * s, right: r.right - 12.0 * s, ..*r };
                match names.get(i) {
                    Some(name) => {
                        if let Some(Some(bmp)) = icons.get(i) {
                            let dst = D2D_RECT_F { left: ix, top: iy, right: ix + icon, bottom: iy + icon };
                            dc.DrawBitmap(bmp, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                        }
                        text(name, &label, name_rect, ink(0.95));
                    }
                    None => {
                        text("\u{E774}", &small, D2D_RECT_F { left: ix, top: iy, right: ix + icon, bottom: iy + icon }, ink(0.85));
                        let line = crate::i18n::fill(crate::i18n::tr("在网上搜索“{}”"), &[&query.trim()]);
                        text(&line, &label, name_rect, ink(0.95));
                    }
                }
            }
        });
    }
}

/// Width of `text` laid out in `format` (for placing the caret).
fn text_width(gfx: &Gfx, text: &str, format: &Option<IDWriteTextFormat>, max: f32) -> f32 {
    let Some(f) = format else { return 0.0 };
    let t: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let Ok(layout) = gfx.dwrite.CreateTextLayout(&t, f, max, 100.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        if layout.GetMetrics(&mut m).is_ok() {
            m.widthIncludingTrailingWhitespace
        } else {
            0.0
        }
    }
}

fn screen_cursor() -> windows::Win32::Foundation::POINT {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
    }
    p
}

/// Percent-encode a query for a URL.
fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes() {
        assert_eq!(super::url_encode("a b&c"), "a+b%26c");
        assert_eq!(super::url_encode("中"), "%E4%B8%AD");
    }
}
