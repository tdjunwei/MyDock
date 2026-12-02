//! MyDock's start menu: liquid-glass panel laid out like Windows 11's — search, "Pinned"
//! (the user's own Windows pins) with an "All apps" toggle, and a power button. "All apps" is
//! laid out like macOS 26's Apps: category chips over the grid, and with "All" chosen a row
//! of the apps started last above every app.
//!
//! Smooth scrolling: the app grid is one tall drawing surface inside a clipped viewport; the
//! wheel only changes the content's Offset, which the compositor animates (ease-out), so the
//! motion never waits on the UI thread. Rows are drawn lazily (one per timer tick) as they
//! scroll into view, so opening is instant and icon loading never blocks scrolling.

use std::rc::Rc;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};
use windows::UI::Composition::*;

use crate::apps::{AppEntry, Catalog, Category};
use crate::comp::{self, v2, v3, Comp};
use crate::gfx::Gfx;
use crate::popup::Popup;

// Layout in DIPs.
const W: f32 = 640.0;
const H: f32 = 700.0;
const PAD: f32 = 28.0;
const SEARCH_H: f32 = 40.0;
const HEADER_H: f32 = 36.0;
const COLS: usize = 6;
const CELL_H: f32 = 100.0;
const ICON: f32 = 44.0;
const FOOT: f32 = 68.0;
/// The category chips' row (All apps view) and a section title in the grid.
const CHIPS_H: f32 = 40.0;
const SECTION_H: f32 = 32.0;
const UI_FONT: &str = "Segoe UI Variable Text";
const ICON_FONT: &str = "Segoe Fluent Icons";
/// Timer (on the popup window) that draws pending grid rows.
pub const TIMER_ROWS: usize = 7;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Pinned,
    All,
    Search,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    /// The search field.
    Search,
    Cell(usize),
    Toggle,
    Power,
    /// A category chip (index into `chips`).
    Chip(usize),
}

/// A row of the grid: a section title, or app cells (`entries[start..start + count]`).
#[derive(Clone)]
enum RowKind {
    Title(String),
    Cells(usize, usize),
}

#[derive(Clone)]
struct Row {
    top: f32,
    h: f32,
    kind: RowKind,
}

pub enum Action {
    Nothing,
    /// Redraw the chrome (search box, header, footer).
    Redraw,
    Close,
    PowerMenu,
    AppMenu(AppEntry),
}

pub struct StartMenu {
    pub popup: Popup,
    comp: Rc<Comp>,
    view: View,
    home: View,
    query: String,
    entries: Vec<AppEntry>,
    /// The grid's rows (titles and cells), top to bottom.
    grid: Vec<Row>,
    /// All apps view: the category chips (None = all) and the one chosen.
    chips: Vec<(Option<Category>, String)>,
    category: Option<Category>,
    scroll: f32,
    viewport: ContainerVisual,
    content: ContainerVisual,
    highlight: SpriteVisual,
    /// One sprite (with its own fully drawn surface) per grid row, created on demand.
    row_visuals: Vec<Option<SpriteVisual>>,
    /// Rows drawn while some of their icons were still loading.
    row_incomplete: Vec<bool>,
    hover: Option<Target>,
    user: String,
    /// Blinking text caret of the search field (blinks on the compositor).
    caret: SpriteVisual,
}

/// Where the menu goes: centered above the bar.
pub fn rect_for(bar: RECT, s: f32) -> RECT {
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    let left = bar.left + ((bar.right - bar.left) - w) / 2;
    let top = bar.top - h - (12.0 * s) as i32;
    RECT { left, top, right: left + w, bottom: top + h }
}

pub fn radius() -> f32 {
    22.0
}

impl StartMenu {
    pub fn new(popup: Popup, comp: Rc<Comp>, catalog: &mut Catalog) -> Result<Self> {
        let s = popup.s;
        let c = &comp.compositor;
        let viewport = c.CreateContainerVisual()?;
        let content = c.CreateContainerVisual()?;
        let highlight = comp.sprite_with_color(comp::color(60, 255, 255, 255))?;
        comp.round_clip(&highlight.cast()?, 14.0 * s)?;
        highlight.SetIsVisible(false)?;
        content.Children()?.InsertAtTop(&highlight)?;
        viewport.Children()?.InsertAtTop(&content)?;
        // Clip the scrolling content to the viewport (geometric clip follows its Size).
        comp.round_clip(&viewport.cast()?, 0.0)?;
        content.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], 280)?)?;
        highlight.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], 140)?)?;
        popup.add(&viewport.cast()?)?;
        let caret = comp.sprite_with_color(comp::color(240, 255, 255, 255))?;
        caret.SetSize(v2((1.5 * s).max(1.0).round(), (18.0 * s).round()))?;
        popup.add(&caret.cast()?)?;

        let home = if catalog.has_pins() { View::Pinned } else { View::All };
        let mut menu = Self {
            popup,
            comp,
            view: home,
            home,
            query: String::new(),
            entries: Vec::new(),
            grid: Vec::new(),
            chips: Vec::new(),
            category: None,
            scroll: 0.0,
            viewport,
            content,
            highlight,
            row_visuals: Vec::new(),
            row_incomplete: Vec::new(),
            hover: None,
            user: std::env::var("USERNAME").unwrap_or_default(),
            caret,
        };
        menu.blink();
        menu.load_entries(catalog);
        Ok(menu)
    }

    fn s(&self) -> f32 {
        self.popup.s
    }

    /// Switch to the Apps view (all apps by category), as the Apps icons open it.
    pub fn show_apps(&mut self, catalog: &mut Catalog) {
        self.view = View::All;
        self.category = None;
        self.load_entries(catalog);
    }

    /// Grid viewport in popup pixels: (x, y, w, h).
    fn viewport_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.s();
        let x = PAD * s;
        let chips = if self.view == View::All { CHIPS_H } else { 0.0 };
        let y = (PAD + SEARCH_H + 12.0 + HEADER_H + 8.0 + chips) * s;
        let w = self.popup.w - 2.0 * PAD * s;
        let h = self.popup.h - FOOT * s - y - 6.0 * s;
        (x, y, w.round(), h.round())
    }

    fn cell_size(&self) -> (f32, f32) {
        let (_, _, vw, _) = self.viewport_rect();
        (vw / COLS as f32, (CELL_H * self.s()).round())
    }

    fn rows(&self) -> usize {
        self.grid.len()
    }

    fn max_scroll(&self) -> f32 {
        let (_, _, _, vh) = self.viewport_rect();
        (self.grid.last().map_or(0.0, |r| r.top + r.h) - vh).max(0.0)
    }

    /// Fill `entries` for the current view and rebuild the grid surface.
    fn load_entries(&mut self, catalog: &mut Catalog) {
        let (_, ch) = self.cell_size();
        let s = self.s();
        let mut grid = Vec::new();
        let mut entries: Vec<AppEntry> = Vec::new();
        let mut top = 0.0;
        // Append a section: an optional title, then rows of cells.
        let mut section = |title: Option<String>, apps: Vec<AppEntry>, grid: &mut Vec<Row>, entries: &mut Vec<AppEntry>| {
            if let Some(t) = title {
                let h = (SECTION_H * s).round();
                grid.push(Row { top, h, kind: RowKind::Title(t) });
                top += h;
            }
            for chunk in apps.chunks(COLS) {
                grid.push(Row { top, h: ch, kind: RowKind::Cells(entries.len(), chunk.len()) });
                entries.extend_from_slice(chunk);
                top += ch;
            }
        };
        match self.view {
            View::Pinned => section(None, catalog.pinned.clone(), &mut grid, &mut entries),
            View::Search => section(None, catalog.search(&self.query), &mut grid, &mut entries),
            View::All => {
                let all = catalog.search("");
                // Chips for the categories that have apps.
                let mut chips: Vec<(Option<Category>, String)> = vec![(None, crate::i18n::tr("全部").to_string())];
                for c in Category::ALL {
                    if all.iter().any(|a| a.category() == c) {
                        chips.push((Some(c), crate::i18n::tr(c.label()).to_string()));
                    }
                }
                if !chips.iter().any(|(c, _)| *c == self.category) {
                    self.category = None;
                }
                self.chips = chips;
                match self.category {
                    None => {
                        let mut recent = catalog.recent();
                        recent.truncate(COLS);
                        if !recent.is_empty() {
                            section(Some(crate::i18n::tr("最近使用").to_string()), recent, &mut grid, &mut entries);
                            section(Some(crate::i18n::tr("所有应用").to_string()), all, &mut grid, &mut entries);
                        } else {
                            section(None, all, &mut grid, &mut entries);
                        }
                    }
                    Some(c) => section(None, all.into_iter().filter(|a| a.category() == c).collect(), &mut grid, &mut entries),
                }
            }
        }
        self.entries = entries;
        self.grid = grid;
        let _ = self.rebuild_grid();
    }

    fn rebuild_grid(&mut self) -> Result<()> {
        let children = self.content.Children()?;
        for v in self.row_visuals.drain(..).flatten() {
            let _ = children.Remove(&v);
        }
        self.row_visuals = vec![None; self.rows()];
        self.row_incomplete = vec![false; self.rows()];
        self.scroll = 0.0;
        self.content.SetOffset(v3(0.0, 0.0, 0.0))?;
        self.hover = None;
        self.highlight.SetIsVisible(false)?;
        // The All view's chips push the grid down.
        let (vx, vy, vw, vh) = self.viewport_rect();
        self.viewport.SetOffset(v3(vx, vy, 0.0))?;
        self.viewport.SetSize(v2(vw, vh))?;
        self.schedule_rows();
        Ok(())
    }

    fn schedule_rows(&self) {
        unsafe {
            SetTimer(self.popup.hwnd, TIMER_ROWS, 1, None);
        }
    }

    /// Draw one pending row (visible rows first, then a few ahead). False when done.
    pub fn tick(&mut self, gfx: &Gfx, catalog: &mut Catalog) -> bool {
        let (_, _, _, vh) = self.viewport_rect();
        let (_, ch) = self.cell_size();
        // Rows in view first, then a few below.
        let (from, to) = (self.scroll, self.scroll + vh + 3.0 * ch);
        let pending = (0..self.rows()).find(|&r| self.row_visuals[r].is_none() && self.grid[r].top + self.grid[r].h > from && self.grid[r].top < to);
        match pending {
            Some(r) => {
                let result = self.draw_row(gfx, catalog, r);
                self.row_incomplete[r] = result.as_ref().map(|(_, done)| !done).unwrap_or(false);
                self.row_visuals[r] = result.ok().map(|(v, _)| v);
                if self.row_visuals[r].is_none() {
                    // Don't retry a failing row forever.
                    self.row_visuals[r] = self.comp.compositor.CreateSpriteVisual().ok();
                }
                true
            }
            None => {
                unsafe {
                    let _ = KillTimer(self.popup.hwnd, TIMER_ROWS);
                }
                false
            }
        }
    }

    /// Draw a row; returns its sprite and whether all its icons were available.
    fn draw_row(&self, gfx: &Gfx, catalog: &mut Catalog, row: usize) -> Result<(SpriteVisual, bool)> {
        let s = self.s();
        let (_, _, vw, _) = self.viewport_rect();
        let (cw, _) = self.cell_size();
        let Row { top, h: ch, kind } = self.grid[row].clone();
        let surface = self.comp.surface(vw, ch)?;
        let (start, count) = match kind {
            RowKind::Title(title) => {
                let heading = gfx.text_format(UI_FONT, 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, false);
                comp::draw(&surface, |dc| unsafe {
                    if let (Some(f), Ok(b)) = (&heading, dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.6 }, None)) {
                        let t: Vec<u16> = title.encode_utf16().collect();
                        dc.DrawText(&t, f, &D2D_RECT_F { left: 10.0 * s, top: 0.0, right: vw, bottom: ch }, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                })?;
                let sprite = self.comp.sprite_with_surface(&surface)?;
                sprite.SetSize(v2(vw, ch))?;
                sprite.SetOffset(v3(0.0, top, 0.0))?;
                self.content.Children()?.InsertAtTop(&sprite)?;
                return Ok((sprite, true));
            }
            RowKind::Cells(start, count) => (start, count),
        };
        let label = gfx.text_format(UI_FONT, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, true);
        let entries = &self.entries[start..start + count];
        let icons: Vec<Option<ID2D1Bitmap>> = entries.iter().map(|a| catalog.icon(a)).collect();
        let complete = entries.iter().all(|a| catalog.icon_settled(a));
        comp::draw(&surface, |dc| unsafe {
            let white = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None).ok();
            let shade = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.35 }, None).ok();
            for col in 0..COLS {
                let Some(app) = entries.get(col) else { break };
                let left = col as f32 * cw;
                let size = ICON * s;
                let ix = left + (cw - size) / 2.0;
                let iy = 12.0 * s;
                if let Some(bmp) = &icons[col] {
                    let dst = D2D_RECT_F { left: ix, top: iy, right: ix + size, bottom: iy + size };
                    dc.DrawBitmap(bmp, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                }
                if let (Some(f), Some(w), Some(sh)) = (&label, &white, &shade) {
                    let t: Vec<u16> = app.name.encode_utf16().collect();
                    let r = D2D_RECT_F { left: left + 6.0 * s, top: iy + size + 8.0 * s, right: left + cw - 6.0 * s, bottom: ch - 2.0 * s };
                    let d = D2D_RECT_F { top: r.top + s, bottom: r.bottom + s, ..r };
                    dc.DrawText(&t, f, &d, sh, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    dc.DrawText(&t, f, &r, w, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            }
        })?;
        let sprite = self.comp.sprite_with_surface(&surface)?;
        sprite.SetSize(v2(vw, ch))?;
        sprite.SetOffset(v3(0.0, top, 0.0))?;
        self.content.Children()?.InsertAtTop(&sprite)?;
        Ok((sprite, complete))
    }

    /// New icons arrived: redraw rows that were drawn without them.
    pub fn icons_arrived(&mut self) {
        let children = self.content.Children().ok();
        let mut any = false;
        for r in 0..self.row_visuals.len() {
            if self.row_incomplete[r] {
                if let (Some(v), Some(c)) = (self.row_visuals[r].take(), &children) {
                    let _ = c.Remove(&v);
                }
                self.row_incomplete[r] = false;
                any = true;
            }
        }
        if any {
            self.schedule_rows();
        }
    }

    fn toggle_rect(&self) -> D2D_RECT_F {
        let s = self.s();
        let top = (PAD + SEARCH_H + 12.0) * s;
        let right = self.popup.w - PAD * s;
        D2D_RECT_F { left: right - 112.0 * s, top, right, bottom: top + 30.0 * s }
    }

    /// Where each category chip sits (All apps view), widths from their labels.
    fn chip_rects(&self) -> Vec<D2D_RECT_F> {
        let s = self.s();
        let top = (PAD + SEARCH_H + 12.0 + HEADER_H + 4.0) * s;
        let mut x = PAD * s;
        let size = 12.5 * s;
        self.chips
            .iter()
            .map(|(_, label)| {
                // CJK characters take about a font size each, others a little over half.
                let text: f32 = label.chars().map(|c| if (c as u32) >= 0x2E80 { size } else { size * 0.58 }).sum();
                let w = (text + 26.0 * s).round();
                let r = D2D_RECT_F { left: x, top, right: x + w, bottom: top + 28.0 * s };
                x += w + 8.0 * s;
                r
            })
            .collect()
    }

    fn power_rect(&self) -> D2D_RECT_F {
        let s = self.s();
        let size = 40.0 * s;
        let cy = self.popup.h - FOOT * s / 2.0;
        let right = self.popup.w - PAD * s;
        D2D_RECT_F { left: right - size, top: cy - size / 2.0, right, bottom: cy + size / 2.0 }
    }

    fn search_rect(&self) -> D2D_RECT_F {
        let s = self.s();
        D2D_RECT_F { left: PAD * s, top: PAD * s, right: self.popup.w - PAD * s, bottom: (PAD + SEARCH_H) * s }
    }

    /// (Re)start the caret blink: visible right away, then on/off every ~0.53 s.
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

    /// Whether the pointer is over the search field (text cursor there).
    pub fn wants_text_cursor(&self, x: f32, y: f32) -> bool {
        self.target_at(x, y) == Some(Target::Search)
    }

    fn target_at(&self, x: f32, y: f32) -> Option<Target> {
        let inside = |r: &D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if inside(&self.search_rect()) {
            return Some(Target::Search);
        }
        if inside(&self.power_rect()) {
            return Some(Target::Power);
        }
        if self.view != View::Search && inside(&self.toggle_rect()) {
            return Some(Target::Toggle);
        }
        if self.view == View::All {
            if let Some(k) = self.chip_rects().iter().position(inside) {
                return Some(Target::Chip(k));
            }
        }
        let (vx, vy, vw, vh) = self.viewport_rect();
        if x < vx || x >= vx + vw || y < vy || y >= vy + vh {
            return None;
        }
        let (cw, _) = self.cell_size();
        let col = (((x - vx) / cw) as usize).min(COLS - 1);
        let cy = y - vy + self.scroll;
        let row = self.grid.iter().find(|r| cy >= r.top && cy < r.top + r.h)?;
        match row.kind {
            RowKind::Cells(start, count) if col < count => Some(Target::Cell(start + col)),
            _ => None,
        }
    }

    fn set_hover(&mut self, t: Option<Target>) -> bool {
        if t == self.hover {
            return false;
        }
        self.hover = t;
        // Grid highlight: a rounded tile that glides to the hovered cell.
        let cell = match t {
            Some(Target::Cell(i)) => self.grid.iter().find_map(|r| match r.kind {
                RowKind::Cells(start, count) if i >= start && i < start + count => Some((r.top, r.h, i - start)),
                _ => None,
            }),
            _ => None,
        };
        if let Some((top, ch, col)) = cell {
            let s = self.s();
            let (cw, _) = self.cell_size();
            let _ = self.highlight.SetSize(v2(cw - 8.0 * s, ch - 4.0 * s));
            let _ = self.highlight.SetOffset(v3(col as f32 * cw + 4.0 * s, top + 2.0 * s, 0.0));
            let _ = self.highlight.SetIsVisible(true);
        } else {
            let _ = self.highlight.SetIsVisible(false);
        }
        true
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> Action {
        let t = self.target_at(x, y);
        let chrome = matches!(t, Some(Target::Toggle | Target::Power | Target::Search | Target::Chip(_))) || matches!(self.hover, Some(Target::Toggle | Target::Power | Target::Search | Target::Chip(_)));
        if self.set_hover(t) && chrome {
            Action::Redraw
        } else {
            Action::Nothing
        }
    }

    pub fn on_click(&mut self, x: f32, y: f32, catalog: &mut Catalog) -> Action {
        match self.target_at(x, y) {
            Some(Target::Cell(i)) => {
                if let Some(app) = self.entries.get(i) {
                    app.launch();
                }
                Action::Close
            }
            Some(Target::Toggle) => {
                self.view = if self.view == View::Pinned { View::All } else { View::Pinned };
                if self.view == View::Pinned && !catalog.has_pins() {
                    self.view = View::All;
                }
                self.load_entries(catalog);
                Action::Redraw
            }
            Some(Target::Chip(k)) => {
                let pick = self.chips.get(k).and_then(|c| c.0);
                if pick != self.category {
                    self.category = pick;
                    self.load_entries(catalog);
                }
                Action::Redraw
            }
            Some(Target::Power) => Action::PowerMenu,
            Some(Target::Search) => {
                self.blink();
                Action::Nothing
            }
            None => Action::Nothing,
        }
    }

    pub fn on_right_click(&mut self, x: f32, y: f32) -> Action {
        match self.target_at(x, y) {
            Some(Target::Cell(i)) => self.entries.get(i).cloned().map(Action::AppMenu).unwrap_or(Action::Nothing),
            _ => Action::Nothing,
        }
    }

    pub fn on_wheel(&mut self, delta: i16) -> Action {
        let (_, ch) = self.cell_size();
        let next = (self.scroll - delta as f32 / 120.0 * ch).clamp(0.0, self.max_scroll());
        if (next - self.scroll).abs() > 0.5 {
            self.scroll = next;
            let _ = self.content.SetOffset(v3(0.0, -next, 0.0));
            let _ = self.set_hover(None);
            self.schedule_rows();
        }
        Action::Nothing
    }

    pub fn on_char(&mut self, ch: char, catalog: &mut Catalog) -> Action {
        match ch {
            '\u{8}' => {
                self.query.pop();
            }
            // Ctrl+Backspace: clear.
            '\u{7f}' => self.query.clear(),
            '\r' => {
                if let Some(app) = self.entries.first() {
                    app.launch();
                    return Action::Close;
                }
                return Action::Nothing;
            }
            '\u{1b}' => return Action::Close,
            c if !c.is_control() => self.query.push(c),
            _ => return Action::Nothing,
        }
        self.view = if self.query.is_empty() { self.home } else { View::Search };
        self.load_entries(catalog);
        self.blink();
        Action::Redraw
    }

    /// Draw the static parts: search field, section header, footer.
    pub fn draw(&self, gfx: &Gfx) {
        let s = self.s();
        let (w, h) = (self.popup.w, self.popup.h);
        let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
        let wash = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
        let hover = self.hover;
        let toggle = self.toggle_rect();
        let power = self.power_rect();
        let (title, button) = match self.view {
            View::Pinned => (crate::i18n::tr("已固定").to_string(), Some(crate::i18n::tr("所有应用  \u{203A}"))),
            View::All => (crate::i18n::tr("所有应用").to_string(), Some(crate::i18n::tr("\u{2039}  返回"))),
            View::Search => (crate::i18n::fill(crate::i18n::tr("搜索结果 · {}"), &[&self.entries.len()]), None),
        };
        let query = self.query.clone();
        let user = self.user.clone();
        let chips: Vec<(D2D_RECT_F, String, bool)> = if self.view == View::All {
            self.chip_rects().into_iter().zip(&self.chips).map(|(r, (c, label))| (r, label.clone(), *c == self.category)).collect()
        } else {
            Vec::new()
        };
        let caret = self.caret.clone();

        let _ = self.popup.redraw(|dc| unsafe {
            let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
            let shade = brush(D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.35 });
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
                if let (Some(f), Some(b)) = (f, brush(c)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    if let Some(sh) = &shade {
                        let d = D2D_RECT_F { top: r.top + s, bottom: r.bottom + s, ..r };
                        dc.DrawText(&t, f, &d, sh, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            let rounded = |r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F| {
                if let Some(b) = brush(c) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b);
                }
            };

            // Search field: always focused while the menu is open (typing goes there).
            let field = D2D_RECT_F { left: PAD * s, top: PAD * s, right: w - PAD * s, bottom: (PAD + SEARCH_H) * s };
            let hovered = hover == Some(Target::Search);
            rounded(field, SEARCH_H * s / 2.0, wash(if hovered { 0.34 } else { 0.26 }));
            if let Some(b) = brush(ink(if hovered { 0.55 } else { 0.38 })) {
                let stroke = (1.0 * s).max(1.0);
                let r = D2D_RECT_F { left: field.left + stroke / 2.0, top: field.top + stroke / 2.0, right: field.right - stroke / 2.0, bottom: field.bottom - stroke / 2.0 };
                dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: SEARCH_H * s / 2.0, radiusY: SEARCH_H * s / 2.0 }, &b, stroke, None);
            }
            let glyph = gfx.text_format(ICON_FONT, 15.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            text("\u{E721}", &glyph, D2D_RECT_F { right: field.left + 44.0 * s, ..field }, ink(0.75));
            let body = gfx.text_format(UI_FONT, 14.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, false);
            let field_text = D2D_RECT_F { left: field.left + 44.0 * s, right: field.right - 16.0 * s, ..field };
            if query.is_empty() {
                text(crate::i18n::tr("搜索应用、设置和文档"), &body, field_text, ink(0.6));
            } else {
                text(&query, &body, field_text, ink(0.95));
            }
            // The caret sits after the typed text (before the placeholder when empty).
            let typed = if query.is_empty() { 0.0 } else { text_width(gfx, &query, &body, field_text.right - field_text.left) };
            let caret_h = (18.0 * s).round();
            let cx = (field_text.left + typed + 1.0 * s).min(field_text.right).round();
            let cy = ((field.top + field.bottom) / 2.0 - caret_h / 2.0).round();
            let _ = caret.SetOffset(v3(cx, cy, 0.0));

            // Section header + view toggle (like Windows: "Pinned" … "All apps >").
            let heading = gfx.text_format(UI_FONT, 14.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, false);
            let header = D2D_RECT_F { left: PAD * s + 8.0 * s, top: toggle.top, right: toggle.left, bottom: toggle.bottom };
            text(&title, &heading, header, ink(0.95));
            if let Some(label) = button {
                rounded(toggle, 8.0 * s, wash(if hover == Some(Target::Toggle) { 0.30 } else { 0.16 }));
                let small = gfx.text_format(UI_FONT, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
                text(label, &small, toggle, ink(0.95));
            }

            // Category chips: the chosen one filled, the hovered one lit.
            let chip_font = gfx.text_format(UI_FONT, 12.5 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            for (k, (r, label, on)) in chips.iter().enumerate() {
                let lit = hover == Some(Target::Chip(k));
                rounded(*r, 14.0 * s, wash(if *on { 0.92 } else if lit { 0.26 } else { 0.14 }));
                let c = if *on { D2D1_COLOR_F { r: 0.08, g: 0.08, b: 0.1, a: 1.0 } } else { ink(0.92) };
                if let (Some(f), Some(b)) = (&chip_font, brush(c)) {
                    let t: Vec<u16> = label.encode_utf16().collect();
                    dc.DrawText(&t, f, r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            }

            // Footer: divider, user, power.
            let fy = h - FOOT * s;
            rounded(D2D_RECT_F { left: PAD * s, top: fy, right: w - PAD * s, bottom: fy + s.max(1.0) }, 0.0, ink(0.15));
            let cy = fy + FOOT * s / 2.0;
            let avatar = 32.0 * s;
            if let Some(b) = brush(D2D1_COLOR_F { r: 0.38, g: 0.62, b: 1.0, a: 1.0 }) {
                dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: PAD * s + avatar / 2.0, y: cy }, radiusX: avatar / 2.0, radiusY: avatar / 2.0 }, &b);
            }
            let initial = user.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
            let center = gfx.text_format(UI_FONT, 14.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            text(&initial, &center, D2D_RECT_F { left: PAD * s, top: cy - avatar / 2.0, right: PAD * s + avatar, bottom: cy + avatar / 2.0 }, ink(1.0));
            text(&user, &body, D2D_RECT_F { left: PAD * s + avatar + 12.0 * s, top: cy - 14.0 * s, right: w / 2.0, bottom: cy + 14.0 * s }, ink(0.95));
            if hover == Some(Target::Power) {
                rounded(power, 10.0 * s, wash(0.25));
            }
            let pglyph = gfx.text_format(ICON_FONT, 16.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false);
            text("\u{E7E8}", &pglyph, power, ink(0.9));
        });
    }
}

/// Width of `text` laid out in `format` (for placing the caret).
fn text_width(gfx: &Gfx, text: &str, format: &Option<IDWriteTextFormat>, max: f32) -> f32 {
    let Some(f) = format else { return 0.0 };
    let t: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let Ok(layout) = gfx.dwrite.CreateTextLayout(&t, f, max, 100.0) else { return 0.0 };
        let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
        if layout.GetMetrics(&mut m).is_ok() {
            m.widthIncludingTrailingWhitespace
        } else {
            0.0
        }
    }
}
