//! MyDock's own menus, drawn like the rest of MyDock (frosted glass, a rounded highlight that
//! glides from row to row) instead of Windows' classic menus.
//!
//! `track_live` works like `TrackPopupMenu(TPM_RETURNCMD)`: it runs a modal loop and returns the
//! chosen id (0 = nothing). `track_hmenu` shows an existing HMENU the same way (one built with
//! AppendMenuW, or a shell context menu). Without `init` (or if a popup can't be made) the
//! classic menu is used.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows::core::PWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::SpriteVisual;

use crate::comp::{self, v2, v3, Comp, Look};
use crate::gfx::Gfx;
use crate::popup::Popup;

const FONT: &str = "Segoe UI Variable Text";
const ICONS: &str = "Segoe Fluent Icons";
/// Space around the rows, and the highlight's inset from the sides (points).
const PAD: f32 = 5.0;
const ROW: f32 = 26.0;
const SEP: f32 = 9.0;
const HEAD: f32 = 24.0;
const BADGE: f32 = 38.0;
const SWITCH: f32 = 38.0;
const RADIUS: f32 = 10.0;
const MIN_W: f32 = 190.0;
const TEXT: f32 = 13.5;
const ACCENT: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.04, g: 0.52, b: 1.0, a: 1.0 };

/// What a row is.
#[derive(Clone)]
pub enum Kind {
    Action,
    Separator,
    /// A small grey section title.
    Header,
    /// A title with an on/off switch at the right (choosing it returns its id).
    Switch(bool),
    /// A row with a round badge holding a glyph (filled with the accent color when `active`)
    /// and an optional glyph at the right (a lock, …): networks.
    Badge { glyph: char, active: bool, trailing: Option<char> },
    /// Opens a submenu.
    Sub(Vec<Item>),
}

#[derive(Clone)]
pub struct Item {
    pub id: usize,
    pub text: String,
    /// Shortcut shown at the right ("Ctrl+S").
    pub keys: String,
    pub kind: Kind,
    pub enabled: bool,
    pub checked: bool,
    pub bold: bool,
    /// A submenu still in its HMENU (menu, position in its parent): read when it opens, so
    /// shell menus ("Send to", ...) only fill what is looked at.
    native: Option<(isize, u32)>,
    /// A switch row's refresh button left of the switch: the id it returns, and whether it
    /// spins (work under way).
    refresh: Option<(usize, bool)>,
}

impl Item {
    pub fn action(id: usize, text: impl Into<String>) -> Self {
        Self { id, text: text.into(), keys: String::new(), kind: Kind::Action, enabled: true, checked: false, bold: false, native: None, refresh: None }
    }
    pub fn separator() -> Self {
        Self { kind: Kind::Separator, enabled: false, ..Self::action(0, "") }
    }
    pub fn header(text: impl Into<String>) -> Self {
        Self { kind: Kind::Header, enabled: false, ..Self::action(0, text) }
    }
    /// A grey, unclickable line.
    pub fn note(text: impl Into<String>) -> Self {
        Self { enabled: false, ..Self::action(0, text) }
    }
    pub fn switch(id: usize, text: impl Into<String>, on: bool) -> Self {
        Self { kind: Kind::Switch(on), ..Self::action(id, text) }
    }
    pub fn badge(id: usize, text: impl Into<String>, glyph: char, active: bool, trailing: Option<char>) -> Self {
        Self { kind: Kind::Badge { glyph, active, trailing }, ..Self::action(id, text) }
    }
    pub fn sub(text: impl Into<String>, items: Vec<Item>) -> Self {
        Self { kind: Kind::Sub(items), ..Self::action(0, text) }
    }
    /// A refresh button on a switch row (see `refresh`).
    pub fn with_refresh(mut self, id: usize, spinning: bool) -> Self {
        self.refresh = Some((id, spinning));
        self
    }

    pub fn keys(mut self, keys: impl Into<String>) -> Self {
        self.keys = keys.into();
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    fn height(&self) -> f32 {
        match self.kind {
            Kind::Separator => SEP,
            Kind::Header => HEAD,
            Kind::Badge { .. } => BADGE,
            Kind::Switch(_) => SWITCH,
            _ => ROW,
        }
    }

    fn selectable(&self) -> bool {
        self.enabled && !matches!(self.kind, Kind::Separator | Kind::Header)
    }
}

/// Where the menu goes relative to the point it is shown at.
#[derive(Clone, Copy, PartialEq)]
pub enum HAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, PartialEq)]
pub enum VAlign {
    /// Below the point.
    Top,
    /// Above the point.
    Bottom,
}

struct Ctx {
    comp: Rc<Comp>,
    gfx: Rc<Gfx>,
    hinstance: HINSTANCE,
    look: Look,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static OPEN: Cell<bool> = const { Cell::new(false) };
    /// New items for the open menu (see `replace`).
    static PENDING: RefCell<Option<Vec<Item>>> = const { RefCell::new(None) };
    /// The menu bar's titles (screen rectangles) and which one this menu belongs to, for
    /// the next menu shown (see `switch_zones`).
    static ZONES: RefCell<(Vec<RECT>, usize)> = const { RefCell::new((Vec::new(), 0)) };
    /// The title the pointer or an arrow key moved to (see `take_switch`).
    static SWITCH_TO: Cell<Option<usize>> = const { Cell::new(None) };
}

/// The next menu belongs to a menu bar: resting on another of these titles (or Left /
/// Right) closes it and `take_switch` says which title to open, like macOS.
pub fn switch_zones(titles: Vec<RECT>, current: usize) {
    ZONES.with(|z| *z.borrow_mut() = (titles, current));
}

/// The title the last menu bar menu was left for, if any.
pub fn take_switch() -> Option<usize> {
    SWITCH_TO.with(|s| s.take())
}

/// The menu bar title under `p` that is not the open menu's.
fn zone_at(p: POINT) -> Option<usize> {
    ZONES.with(|z| {
        let (zones, current) = &*z.borrow();
        zones.iter().position(|r| p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom).filter(|j| j != current)
    })
}

/// The menu bar title `step` places from the open menu's.
fn zone_step(step: i32) -> Option<usize> {
    ZONES.with(|z| {
        let (zones, current) = &*z.borrow();
        let j = *current as i32 + step;
        (!zones.is_empty() && j >= 0 && (j as usize) < zones.len()).then_some(j as usize)
    })
}

/// Show new items in the open menu, in place (same window, resized; no flash).
pub fn replace(items: Vec<Item>) {
    if is_open() {
        PENDING.with(|p| *p.borrow_mut() = Some(items));
        unsafe {
            let _ = PostMessageW(HWND::default(), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

/// Make MyDock's menus available (until then the classic menus are used).
pub fn init(comp: Rc<Comp>, gfx: Rc<Gfx>, hinstance: HINSTANCE, look: Look) {
    CTX.with(|c| *c.borrow_mut() = Some(Ctx { comp, gfx, hinstance, look }));
}

/// Follow the bar's material.
pub fn set_look(look: Look) {
    CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            ctx.look = look;
        }
    });
}

/// A menu is open right now.
pub fn is_open() -> bool {
    OPEN.with(|o| o.get())
}

/// Show `items` at `at` (screen pixels) and wait for a choice (its id, or 0). Choosing an
/// item first asks `on_pick`: new items keep the menu open
/// showing them (a switch that was flipped), None closes it and returns the id.
pub fn track_live(owner: HWND, items: Vec<Item>, at: POINT, h: HAlign, v: VAlign, on_pick: &mut dyn FnMut(usize) -> Option<Vec<Item>>) -> usize {
    let ready = CTX.with(|c| c.borrow().is_some());
    if !ready || items.is_empty() {
        return 0;
    }
    run(owner, items, at, h, v, on_pick).unwrap_or(0)
}

/// Like `TrackPopupMenu(menu, flags | TPM_RETURNCMD, x, y, 0, owner, None)`, drawn by MyDock.
/// Submenus are read when they open (WM_INITMENUPOPUP to `owner` first, as shell menus need).
pub fn track_hmenu(menu: HMENU, flags: TRACK_POPUP_MENU_FLAGS, x: i32, y: i32, owner: HWND) -> usize {
    let ready = CTX.with(|c| c.borrow().is_some());
    let h = if flags.0 & TPM_RIGHTALIGN.0 != 0 {
        HAlign::Right
    } else if flags.0 & TPM_CENTERALIGN.0 != 0 {
        HAlign::Center
    } else {
        HAlign::Left
    };
    let v = if flags.0 & TPM_BOTTOMALIGN.0 != 0 { VAlign::Bottom } else { VAlign::Top };
    if ready {
        let items = unsafe { read_hmenu(menu) };
        if !items.is_empty() {
            if let Some(id) = run(owner, items, POINT { x, y }, h, v, &mut |_| None) {
                return id;
            }
        }
    }
    unsafe { TrackPopupMenu(menu, flags | TPM_RETURNCMD, x, y, 0, owner, None).0 as usize }
}

/// Drop-in for `TrackPopupMenu` with TPM_RETURNCMD (the chosen id as a BOOL).
pub unsafe fn track_popup_menu(menu: HMENU, flags: TRACK_POPUP_MENU_FLAGS, x: i32, y: i32, _reserved: i32, owner: HWND, _rect: Option<*const RECT>) -> BOOL {
    BOOL(track_hmenu(menu, flags, x, y, owner) as i32)
}

/// The items of an HMENU (mnemonics dropped, "\t" splits off the shortcut, separators tidied).
unsafe fn read_hmenu(menu: HMENU) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    let n = GetMenuItemCount(menu);
    for i in 0..n.max(0) {
        let mut info = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE | MIIM_STATE | MIIM_ID | MIIM_STRING | MIIM_CHECKMARKS,
            ..Default::default()
        };
        if GetMenuItemInfoW(menu, i as u32, true, &mut info).is_err() {
            continue;
        }
        if info.fType.0 & MFT_SEPARATOR.0 != 0 {
            out.push(Item::separator());
            continue;
        }
        // (Read before the string call below, which may clear them.)
        let (state, id) = (info.fState.0, info.wID);
        // Items with their own check images use them as icons (Acrobat): not checked.
        let own_checks = !info.hbmpChecked.0.is_null() || !info.hbmpUnchecked.0.is_null();
        // GetMenuItemInfoW does not report shell menus' submenus; GetSubMenu does.
        let sub = GetSubMenu(menu, i);
        let mut text = String::new();
        if info.cch > 0 {
            let mut buf = vec![0u16; info.cch as usize + 1];
            info.dwTypeData = PWSTR(buf.as_mut_ptr());
            info.cch += 1;
            info.fMask = MIIM_STRING;
            if GetMenuItemInfoW(menu, i as u32, true, &mut info).is_ok() {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                text = String::from_utf16_lossy(&buf[..len]);
            }
        }
        if text.is_empty() {
            // Owner-drawn items without a string: nothing we can show.
            continue;
        }
        let (label, keys) = match text.split_once('\t') {
            Some((a, b)) => (a.to_string(), b.to_string()),
            None => (text, String::new()),
        };
        let label = strip_mnemonic(&label);
        let enabled = state & (MFS_DISABLED.0 | MFS_GRAYED.0) == 0;
        let mut item = if !sub.0.is_null() {
            let mut it = Item::sub(label, Vec::new());
            it.native = Some((sub.0 as isize, i as u32));
            it
        } else {
            Item::action(id as usize, label).keys(keys)
        };
        item.enabled = enabled;
        item.checked = state & MFS_CHECKED.0 != 0 && !own_checks;
        item.bold = state & MFS_DEFAULT.0 != 0;
        out.push(item);
    }
    tidy(out)
}

/// No separators at the ends or twice in a row.
fn tidy(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for it in items {
        let sep = matches!(it.kind, Kind::Separator);
        if sep && out.last().map_or(true, |l| matches!(l.kind, Kind::Separator)) {
            continue;
        }
        out.push(it);
    }
    while out.last().is_some_and(|l| matches!(l.kind, Kind::Separator)) {
        out.pop();
    }
    out
}

/// "&Open" -> "Open", "A && B" -> "A & B", "保存(&S)" -> "保存".
fn strip_mnemonic(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    // CJK menus put the mnemonic in brackets at the end: "保存(S)".
    let t = out.trim_end();
    if let Some(open) = t.rfind('(') {
        let tail = &t[open..];
        if tail.len() == 3 && tail.ends_with(')') && tail.as_bytes()[1].is_ascii_alphanumeric() && open > 0 {
            return t[..open].trim_end().to_string();
        }
    }
    out
}

fn scale_at(pt: POINT) -> f32 {
    unsafe {
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        dx as f32 / 96.0
    }
}

fn work_area(pt: POINT) -> RECT {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut mi);
        mi.rcWork
    }
}

/// One open menu (the first, or a submenu).
struct Level {
    popup: Popup,
    items: Vec<Item>,
    /// Top of each row (pixels, in the popup).
    tops: Vec<f32>,
    rect: RECT,
    hover: Option<usize>,
    highlight: Option<SpriteVisual>,
    /// Row of the parent level this submenu belongs to.
    parent_row: Option<usize>,
    /// A switch sliding over: (row, knob position 0 = off .. 1 = on).
    switch_t: Option<(usize, f32)>,
    /// Gliding to a new size: (start, from, to, flipped switch (row, now on)).
    anim: Option<(std::time::Instant, RECT, RECT, Option<(usize, bool)>)>,
    /// When the spinners started turning (their angle comes from the time since).
    spin_start: std::time::Instant,
}

impl Level {
    fn row_at(&self, pt: POINT) -> Option<usize> {
        if pt.x < self.rect.left || pt.x >= self.rect.right || pt.y < self.rect.top || pt.y >= self.rect.bottom {
            return None;
        }
        let y = (pt.y - self.rect.top) as f32;
        (0..self.items.len()).find(|&k| y >= self.tops[k] && y < self.tops[k] + self.items[k].height() * self.popup.s)
    }

    fn contains(&self, pt: POINT) -> bool {
        pt.x >= self.rect.left && pt.x < self.rect.right && pt.y >= self.rect.top && pt.y < self.rect.bottom
    }
}

/// Width (points) the items need.
fn width_for(gfx: &Gfx, items: &[Item]) -> f32 {
    let measure = |t: &str, size: f32, weight: DWRITE_FONT_WEIGHT| -> f32 {
        let Some(f) = gfx.text_format(FONT, size, weight, DWRITE_TEXT_ALIGNMENT_LEADING, false) else { return 0.0 };
        let t: Vec<u16> = t.encode_utf16().collect();
        unsafe {
            let Ok(layout) = gfx.dwrite.CreateTextLayout(&t, &f, 4000.0, 100.0) else { return 0.0 };
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_ok() {
                m.widthIncludingTrailingWhitespace
            } else {
                0.0
            }
        }
    };
    let left = text_left(items);
    let mut w: f32 = MIN_W;
    for it in items {
        let weight = if it.bold || matches!(it.kind, Kind::Switch(_)) { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        let text = measure(&it.text, TEXT, weight);
        let need = match &it.kind {
            Kind::Separator => 0.0,
            Kind::Header => 14.0 + measure(&it.text, 11.5, DWRITE_FONT_WEIGHT_SEMI_BOLD) + 14.0,
            Kind::Switch(_) => 14.0 + text + 20.0 + 40.0 + 12.0 + if it.refresh.is_some() { 36.0 } else { 0.0 },
            Kind::Badge { .. } => 12.0 + 28.0 + 10.0 + text + 16.0 + 30.0,
            Kind::Sub(_) => left + text + 40.0,
            Kind::Action => left + text + if it.keys.is_empty() { 18.0 } else { 36.0 + measure(&it.keys, 13.0, DWRITE_FONT_WEIGHT_NORMAL) + 14.0 },
        };
        w = w.max(need);
    }
    w.min(560.0)
}

/// Where row text starts (points): room for check marks when any row has one.
fn text_left(items: &[Item]) -> f32 {
    if items.iter().any(|i| i.checked) {
        30.0
    } else {
        14.0
    }
}

/// Show a level. `at`: the point (first menu) or the parent row's screen rectangle (submenu).
/// Where a level goes (screen pixels), its scale and the top of each row. `row`: the parent
/// row's screen rectangle for a submenu.
fn place(ctx: &Ctx, items: &[Item], at: POINT, row: Option<RECT>, h: HAlign, v: VAlign) -> (RECT, f32, Vec<f32>) {
    let s = scale_at(at);
    let w = (width_for(&ctx.gfx, items) * s).round() as i32;
    let content: f32 = items.iter().map(|i| i.height()).sum::<f32>() + 2.0 * PAD;
    let hgt = (content * s).round() as i32;
    let work = work_area(at);
    let (mut left, mut top);
    match row {
        // Submenu: beside the row, its first row level with it; flipped to fit.
        Some(r) => {
            left = r.right - (2.0 * s) as i32;
            if left + w > work.right {
                left = r.left - w + (2.0 * s) as i32;
            }
            top = r.top - (PAD * s) as i32;
        }
        None => {
            left = match h {
                HAlign::Left => at.x,
                HAlign::Center => at.x - w / 2,
                HAlign::Right => at.x - w,
            };
            top = match v {
                VAlign::Top => at.y,
                VAlign::Bottom => at.y - hgt,
            };
            // Not enough room on that side: the other side.
            if v == VAlign::Top && top + hgt > work.bottom && at.y - hgt >= work.top {
                top = at.y - hgt;
            } else if v == VAlign::Bottom && top < work.top && at.y + hgt <= work.bottom {
                top = at.y;
            }
        }
    }
    left = left.min(work.right - w).max(work.left);
    top = top.min(work.bottom - hgt).max(work.top);
    let rect = RECT { left, top, right: left + w, bottom: top + hgt };
    let mut tops = Vec::with_capacity(items.len());
    let mut y = PAD * s;
    for it in items {
        tops.push(y);
        y += it.height() * s;
    }
    (rect, s, tops)
}

fn open_level(ctx: &Ctx, items: Vec<Item>, at: POINT, row: Option<RECT>, h: HAlign, v: VAlign, parent_row: Option<usize>) -> Option<Level> {
    let (rect, s, tops) = place(ctx, &items, at, row, h, v);
    let popup = Popup::new_menu(&ctx.comp, ctx.hinstance, rect, s, ctx.look, RADIUS).ok()?;
    // The highlight: a rounded tile that glides between rows.
    let highlight = (|| -> windows::core::Result<SpriteVisual> {
        let hl = ctx.comp.sprite_with_color(comp::color(46, 255, 255, 255))?;
        ctx.comp.round_clip(&windows::core::Interface::cast(&hl)?, 6.0 * s)?;
        hl.SetOpacity(0.0)?;
        popup.add(&windows::core::Interface::cast(&hl)?)?;
        hl.SetImplicitAnimations(&ctx.comp.implicit_ease(&["Offset", "Opacity"], 90)?)?;
        Ok(hl)
    })()
    .ok();
    let level = Level { popup, items, tops, rect, hover: None, highlight, parent_row, switch_t: None, anim: None, spin_start: std::time::Instant::now() };
    draw(ctx, &level);
    // Entrance: a quick fade and a short slide away from where it opened.
    {
        if let Some(root) = level.popup.root_visual() {
            let dy = if row.is_none() && v == VAlign::Bottom { 6.0 } else { -6.0 } * s;
            let _ = animate(&ctx.comp, &root, dy);
        }
    }
    Some(level)
}

fn animate(comp: &Comp, visual: &windows::UI::Composition::Visual, dy: f32) -> windows::core::Result<()> {
    use windows::Foundation::TimeSpan;
    let c = &comp.compositor;
    let ease = c.CreateCubicBezierEasingFunction(v2(0.1, 0.9), v2(0.2, 1.0))?;
    let dur = TimeSpan::from(std::time::Duration::from_millis(150));
    let fade = c.CreateScalarKeyFrameAnimation()?;
    fade.InsertKeyFrame(0.0, 0.0)?;
    fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &ease)?;
    fade.SetDuration(dur)?;
    visual.StartAnimation(&windows::core::HSTRING::from("Opacity"), &fade)?;
    let slide = c.CreateVector3KeyFrameAnimation()?;
    slide.InsertKeyFrame(0.0, v3(0.0, dy, 0.0))?;
    slide.InsertKeyFrameWithEasingFunction(1.0, v3(0.0, 0.0, 0.0), &ease)?;
    slide.SetDuration(dur)?;
    visual.StartAnimation(&windows::core::HSTRING::from("Offset"), &slide)?;
    Ok(())
}

fn draw(ctx: &Ctx, level: &Level) {
    let gfx = &ctx.gfx;
    let s = level.popup.s;
    let w = level.popup.w;
    let fmt = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(FONT, size * s, weight, align, false);
    let regular = fmt(TEXT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
    let bold = fmt(TEXT, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
    let keys = fmt(13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING);
    let head = fmt(11.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
    let glyph = |size: f32, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(ICONS, size * s, DWRITE_FONT_WEIGHT_NORMAL, align, false);
    let check = glyph(11.0, DWRITE_TEXT_ALIGNMENT_CENTER);
    let arrow = glyph(10.0, DWRITE_TEXT_ALIGNMENT_CENTER);
    let badge_glyph = glyph(14.0, DWRITE_TEXT_ALIGNMENT_CENTER);
    let trailing = glyph(12.0, DWRITE_TEXT_ALIGNMENT_CENTER);
    let spin_glyph = gfx.text_format(ICONS, 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false).map(|f| {
        unsafe {
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }
        f
    });
    let left = text_left(&level.items) * s;
    let _ = level.popup.redraw(|dc| unsafe {
        dc.Clear(None);
        let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
        let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
        let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
            if let (Some(f), Some(b)) = (f, brush(c)) {
                let t: Vec<u16> = t.encode_utf16().collect();
                dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
        };
        for (k, it) in level.items.iter().enumerate() {
            let top = level.tops[k];
            let h = it.height() * s;
            let row = D2D_RECT_F { left: 0.0, top, right: w, bottom: top + h };
            let alpha = if it.enabled { 0.95 } else { 0.4 };
            match &it.kind {
                Kind::Separator => {
                    if let Some(b) = brush(ink(0.14)) {
                        let y = (top + h / 2.0).round() + 0.5;
                        dc.FillRectangle(&D2D_RECT_F { left: 12.0 * s, top: y - 0.5, right: w - 12.0 * s, bottom: y + 0.5 }, &b);
                    }
                }
                Kind::Header => {
                    text(&it.text, &head, D2D_RECT_F { left: 14.0 * s, top: top + 4.0 * s, right: w - 12.0 * s, bottom: top + h }, ink(0.5));
                }
                Kind::Switch(on) => {
                    let room = if it.refresh.is_some() { 96.0 } else { 60.0 };
                    text(&it.text, &bold, D2D_RECT_F { left: 14.0 * s, right: w - room * s, ..row }, ink(0.95));
                    if let Some((_, spinning)) = it.refresh {
                        // Refresh: a circular arrow, turning while the work runs.
                        let r = refresh_rect(w, top, h, s);
                        let (cx, cy) = ((r.left + r.right) / 2.0, (r.top + r.bottom) / 2.0);
                        let before = {
                            let mut m = windows::Foundation::Numerics::Matrix3x2::default();
                            dc.GetTransform(&mut m);
                            m
                        };
                        if spinning {
                            let deg = (level.spin_start.elapsed().as_secs_f32() * 360.0) % 360.0;
                            dc.SetTransform(&(windows::Foundation::Numerics::Matrix3x2::rotation(deg, cx, cy) * before));
                        }
                        text("\u{E72C}", &spin_glyph, r, ink(if spinning { 0.95 } else { 0.7 }));
                        dc.SetTransform(&before);
                    }
                    // The switch: a pill, accent-filled when on, with a white knob.
                    let (sw, sh) = (38.0 * s, 22.0 * s);
                    let r = D2D_RECT_F { left: w - 14.0 * s - sw, top: top + (h - sh) / 2.0, right: w - 14.0 * s, bottom: top + (h + sh) / 2.0 };
                    // Mid-slide: the knob between the ends, the color blending over.
                    let t = level.switch_t.filter(|(row, _)| *row == k).map_or(if *on { 1.0 } else { 0.0 }, |(_, t)| t);
                    let off = ink(0.22);
                    let mix = |a: f32, b: f32| a + (b - a) * t;
                    let fill = D2D1_COLOR_F { r: mix(off.r, ACCENT.r), g: mix(off.g, ACCENT.g), b: mix(off.b, ACCENT.b), a: mix(off.a, ACCENT.a) };
                    if let Some(b) = brush(fill) {
                        dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: sh / 2.0, radiusY: sh / 2.0 }, &b);
                    }
                    if let Some(b) = brush(ink(1.0)) {
                        let kr = sh / 2.0 - 2.0 * s;
                        let cx = r.left + sh / 2.0 + (sw - sh) * t;
                        dc.FillEllipse(&D2D1_ELLIPSE { point: windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F { x: cx, y: top + h / 2.0 }, radiusX: kr, radiusY: kr }, &b);
                    }
                }
                Kind::Badge { glyph, active, trailing: tail } => {
                    let d = 28.0 * s;
                    let cx = 12.0 * s + d / 2.0;
                    let cy = top + h / 2.0;
                    if let Some(b) = brush(if *active { ACCENT } else { ink(0.16) }) {
                        dc.FillEllipse(&D2D1_ELLIPSE { point: windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F { x: cx, y: cy }, radiusX: d / 2.0, radiusY: d / 2.0 }, &b);
                    }
                    let g = glyph.to_string();
                    // Partial Wi-Fi signal glyphs only draw the lit arcs: lay the whole fan
                    // underneath, faint (as Windows does).
                    if matches!(glyph, '\u{E872}' | '\u{E873}' | '\u{E874}') {
                        text("\u{E701}", &badge_glyph, D2D_RECT_F { left: cx - d / 2.0, top: cy - d / 2.0, right: cx + d / 2.0, bottom: cy + d / 2.0 }, ink(0.3));
                    }
                    text(&g, &badge_glyph, D2D_RECT_F { left: cx - d / 2.0, top: cy - d / 2.0, right: cx + d / 2.0, bottom: cy + d / 2.0 }, ink(0.97));
                    let tx = 12.0 * s + d + 10.0 * s;
                    let tail_w = if tail.is_some() { 30.0 * s } else { 12.0 * s };
                    text(&it.text, if *active { &bold } else { &regular }, D2D_RECT_F { left: tx, right: w - tail_w, ..row }, ink(if it.enabled || *active { 0.95 } else { 0.5 }));
                    if let Some(t) = tail {
                        text(&t.to_string(), &trailing, D2D_RECT_F { left: w - 34.0 * s, right: w - 12.0 * s, ..row }, ink(0.55));
                    }
                }
                Kind::Action | Kind::Sub(_) => {
                    if it.checked {
                        text("\u{E73E}", &check, D2D_RECT_F { left: 8.0 * s, right: 28.0 * s, ..row }, ink(alpha));
                    }
                    let right = if matches!(it.kind, Kind::Sub(_)) { w - 30.0 * s } else { w - 14.0 * s };
                    text(&it.text, if it.bold { &bold } else { &regular }, D2D_RECT_F { left, right, ..row }, ink(alpha));
                    if !it.keys.is_empty() {
                        text(&it.keys, &keys, D2D_RECT_F { left, right: w - 14.0 * s, ..row }, ink(if it.enabled { 0.5 } else { 0.3 }));
                    }
                    if matches!(it.kind, Kind::Sub(_)) {
                        text("\u{E76C}", &arrow, D2D_RECT_F { left: w - 30.0 * s, right: w - 12.0 * s, ..row }, ink(alpha * 0.8));
                    }
                }
            }
        }
    });
}

/// Move a level's highlight to row `k` (or hide it).
fn set_hover(level: &mut Level, k: Option<usize>) {
    if level.hover == k {
        return;
    }
    level.hover = k;
    let Some(hl) = &level.highlight else { return };
    let s = level.popup.s;
    match k {
        Some(k) => {
            let h = level.items[k].height() * s;
            let size = v2(level.popup.w - 2.0 * PAD * s, h);
            let off = v3(PAD * s, level.tops[k], 0.0);
            {
                // Appearing: jump there (no glide in from the old spot), then fade in.
                if hl.Opacity().unwrap_or(0.0) < 0.01 {
                    let anims = hl.ImplicitAnimations().ok();
                    let _ = hl.SetImplicitAnimations(None);
                    let _ = hl.SetOffset(off);
                    let _ = hl.SetSize(size);
                    if let Some(a) = anims {
                        let _ = hl.SetImplicitAnimations(&a);
                    }
                    let _ = hl.SetOpacity(1.0);
                } else {
                    let _ = hl.SetSize(size);
                    let _ = hl.SetOffset(off);
                }
            }
        }
        None => {
            let _ = hl.SetOpacity(0.0);
        }
    }
}

/// Screen rectangle of row `k` of a level.
/// Where a switch row's refresh button sits (popup pixels): just left of the switch.
fn refresh_rect(w: f32, top: f32, h: f32, s: f32) -> D2D_RECT_F {
    let right = w - 14.0 * s - 38.0 * s - 6.0 * s;
    D2D_RECT_F { left: right - 28.0 * s, top: top + (h - 28.0 * s) / 2.0, right, bottom: top + (h + 28.0 * s) / 2.0 }
}

/// The id a click at `pt` on row `k` chooses: a refresh button's own, else the row's.
fn picked_id(level: &Level, k: usize, pt: POINT) -> usize {
    let it = &level.items[k];
    if let Some((id, _)) = it.refresh {
        let s = level.popup.s;
        let r = refresh_rect(level.popup.w, level.tops[k], it.height() * s, s);
        let x = (pt.x - level.rect.left) as f32;
        if x >= r.left - 4.0 * s && x < r.right + 4.0 * s {
            return id;
        }
    }
    it.id
}

/// Something on the level is spinning (it needs redrawing every frame meanwhile).
fn spinning(level: &Level) -> bool {
    level.items.iter().any(|it| it.refresh.is_some_and(|(_, s)| s))
}

fn row_rect(level: &Level, k: usize) -> RECT {
    let top = level.rect.top + level.tops[k] as i32;
    RECT { left: level.rect.left, top, right: level.rect.right, bottom: top + (level.items[k].height() * level.popup.s) as i32 }
}

/// The first level shows `items` now, in place (submenus closed): the panel glides to its
/// new size and a flipped switch slides over (≈170 ms). True while that runs: step it with
/// `anim_step` every frame (a timer in the menu loop, so each frame reaches the screen).
fn relayout(ctx: &Ctx, levels: &mut Vec<Level>, items: Vec<Item>, at: POINT, h: HAlign, v: VAlign) -> bool {
    levels.truncate(1);
    let level = &mut levels[0];
    set_hover(level, None);
    let (mut rect, _, tops) = place(ctx, &items, at, None, h, v);
    // Grow and shrink downwards only: same left edge, never narrower (no sideways jumps).
    let w = (rect.right - rect.left).max(level.rect.right - level.rect.left);
    let right_limit = work_area(at).right;
    rect.left = level.rect.left.min(right_limit - w);
    rect.right = rect.left + w;
    // A switch that changed sides.
    let flip = items.iter().enumerate().find_map(|(k, it)| match it.kind {
        Kind::Switch(on) => level.items.iter().find_map(|o| match o.kind {
            Kind::Switch(was) if o.id == it.id && was != on => Some((k, on)),
            _ => None,
        }),
        _ => None,
    });
    let from = level.rect;
    level.items = items;
    level.tops = tops;
    if from == rect && flip.is_none() {
        level.anim = None;
        level.switch_t = None;
        draw(ctx, level);
        return false;
    }
    level.anim = Some((std::time::Instant::now(), from, rect, flip));
    anim_step(ctx, level)
}

/// One frame of a level's glide; false when it is over.
fn anim_step(ctx: &Ctx, level: &mut Level) -> bool {
    let Some((start, from, to, flip)) = level.anim else { return false };
    let x = start.elapsed().as_secs_f32() / 0.17;
    let t = crate::util::ease_out(x);
    let lerp = |a: i32, b: i32| a + ((b - a) as f32 * t).round() as i32;
    let r = RECT { left: lerp(from.left, to.left), top: lerp(from.top, to.top), right: lerp(from.right, to.right), bottom: lerp(from.bottom, to.bottom) };
    if level.popup.set_bounds(&ctx.comp, r).is_ok() {
        level.rect = r;
    }
    level.switch_t = flip.map(|(k, on)| (k, if on { t } else { 1.0 - t }));
    if x >= 1.0 {
        level.anim = None;
        level.switch_t = None;
    }
    draw(ctx, level);
    level.anim.is_some()
}

thread_local! {
    /// Closed menus (and prompts) fading out, dropped by `reap`.
    static DYING: RefCell<Vec<Box<dyn std::any::Any>>> = RefCell::new(Vec::new());
}

unsafe extern "system" fn reap(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(HWND::default(), id);
    DYING.with(|d| d.borrow_mut().clear());
}

/// Fade menus out (≈120 ms) instead of letting them vanish.
fn fade_away(ctx: &Ctx, levels: Vec<Level>) {
    for l in &levels {
        l.popup.fade_out(&ctx.comp);
    }
    DYING.with(|d| d.borrow_mut().extend(levels.into_iter().map(|l| Box::new(l) as Box<dyn std::any::Any>)));
    unsafe {
        SetTimer(HWND::default(), 0, 160, Some(reap));
    }
}

fn run(owner: HWND, items: Vec<Item>, at: POINT, h: HAlign, v: VAlign, on_pick: &mut dyn FnMut(usize) -> Option<Vec<Item>>) -> Option<usize> {
    let ctx = CTX.with(|c| c.borrow_mut().take())?;
    SWITCH_TO.with(|s| s.set(None));
    let result = (|| {
        let first = open_level(&ctx, items, at, None, h, v, None)?;
        Some(modal(&ctx, owner, first, (at, h, v), on_pick))
    })();
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
    // The zones are for this menu only.
    ZONES.with(|z| z.borrow_mut().0.clear());
    result
}

fn modal(ctx: &Ctx, owner: HWND, first: Level, (at, ha, va): (POINT, HAlign, VAlign), on_pick: &mut dyn FnMut(usize) -> Option<Vec<Item>>) -> usize {
    // A submenu's items: given, or read from its HMENU now (shell menus fill some, like
    // "Send to", only when asked with WM_INITMENUPOPUP).
    let children_of = |it: &Item| -> Vec<Item> {
        match (&it.kind, it.native) {
            (Kind::Sub(c), None) => c.clone(),
            (_, Some((menu, pos))) => unsafe {
                let _ = SendMessageW(owner, WM_INITMENUPOPUP, WPARAM(menu as usize), LPARAM(pos as isize));
                read_hmenu(HMENU(menu as *mut _))
            },
            _ => Vec::new(),
        }
    };
    let mut levels = vec![first];
    let opened = std::time::Instant::now();
    OPEN.with(|o| o.set(true));
    let capture = levels[0].popup.hwnd;
    const TICK: usize = 0x4D4E;
    // Frames of a glide (see `relayout`).
    const ANIM: usize = 0x4D4F;
    // Frames of a turning refresh button (only while one turns).
    const SPIN: usize = 0x4D50;
    let spin_timer = |levels: &[Level]| unsafe {
        if spinning(&levels[0]) {
            SetTimer(capture, SPIN, 33, None);
        } else {
            let _ = KillTimer(capture, SPIN);
        }
    };
    unsafe {
        let _ = SetCapture(capture);
        SetTimer(capture, TICK, 100, None);
    }
    spin_timer(&levels);
    let cursor = || {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    };
    // The level and row under the cursor.
    let hit = |levels: &[Level], p: POINT| -> Option<(usize, Option<usize>)> {
        (0..levels.len()).rev().find(|&l| levels[l].contains(p)).map(|l| (l, levels[l].row_at(p)))
    };
    // Open the submenu of row `k` on level `l` (closing deeper ones).
    let open_sub = |levels: &mut Vec<Level>, l: usize, k: usize| {
        levels.truncate(l + 1);
        let children = children_of(&levels[l].items[k]);
        if !children.is_empty() {
            let r = row_rect(&levels[l], k);
            if let Some(sub) = open_level(ctx, children, POINT { x: r.right, y: r.top }, Some(r), HAlign::Left, VAlign::Top, Some(k)) {
                levels.push(sub);
            }
        }
    };
    // Hover row `k` on level `l`: highlight, and open / close submenus to match.
    let hover = |levels: &mut Vec<Level>, l: usize, k: Option<usize>| {
        let k = k.filter(|&k| levels[l].items[k].selectable());
        set_hover(&mut levels[l], k);
        let child_of = levels.get(l + 1).and_then(|c| c.parent_row);
        match k {
            Some(k) if matches!(levels[l].items[k].kind, Kind::Sub(_)) => {
                if child_of != Some(k) {
                    open_sub(levels, l, k);
                }
            }
            Some(_) => levels.truncate(l + 1),
            None => {}
        }
    };
    // The window in front when the menu opened (the desktop, or another app when the menu came
    // from a click on our bar): only a switch to some other app closes the menu.
    let front = unsafe { GetForegroundWindow() };
    let mut last_move = cursor();
    let mut result = 0usize;
    let mut msg = MSG::default();
    loop {
        // New items for the menu (the Wi-Fi scan finished, ...): show them in place.
        if let Some(new) = PENDING.with(|p| p.borrow_mut().take()) {
            if relayout(ctx, &mut levels, new, at, ha, va) {
                crate::frames::start(capture, ANIM);
            }
            spin_timer(&levels);
            if let Some((l, k)) = hit(&levels, cursor()) {
                hover(&mut levels, l, k);
            }
        }
        // Another app came to the front, or something took the mouse: close.
        unsafe {
            if GetCapture() != capture {
                break;
            }
        }
        let got = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if got.0 <= 0 {
            unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            break;
        }
        let ours = levels.iter().any(|l| l.popup.hwnd == msg.hwnd) || msg.hwnd == owner;
        match msg.message {
            WM_TIMER if msg.hwnd == capture && msg.wParam.0 == ANIM => {
                crate::frames::took(capture, ANIM);
                if !anim_step(ctx, &mut levels[0]) {
                    crate::frames::stop(capture, ANIM);
                }
                continue;
            }
            WM_TIMER if msg.hwnd == capture && msg.wParam.0 == SPIN => {
                if levels[0].anim.is_none() {
                    draw(ctx, &levels[0]);
                }
                continue;
            }
            WM_TIMER if msg.hwnd == capture && msg.wParam.0 == TICK => {
                let fg = unsafe { GetForegroundWindow() };
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
                if fg != front && pid != std::process::id() && !fg.0.is_null() {
                    break;
                }
                continue;
            }
            WM_MOUSEMOVE => {
                let p = cursor();
                if p == last_move {
                    continue;
                }
                last_move = p;
                if let Some((l, k)) = hit(&levels, p) {
                    hover(&mut levels, l, k);
                } else if let Some(j) = zone_at(p) {
                    // Onto another menu bar title: that menu instead.
                    SWITCH_TO.with(|s| s.set(Some(j)));
                    break;
                } else if let Some(last) = levels.last_mut() {
                    // Off the menus: drop the highlight unless it leads to an open submenu.
                    if last.hover.is_some_and(|k| !matches!(last.items[k].kind, Kind::Sub(_))) {
                        set_hover(last, None);
                    }
                }
                continue;
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN => {
                if hit(&levels, cursor()).is_none() {
                    break;
                }
                continue;
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let p = cursor();
                match hit(&levels, p) {
                    Some((l, Some(k))) if levels[l].items[k].selectable() => {
                        if matches!(levels[l].items[k].kind, Kind::Sub(_)) {
                            hover(&mut levels, l, Some(k));
                            continue;
                        }
                        // The release of the click that opened the menu, right on a row: ignore.
                        if opened.elapsed().as_millis() < 250 {
                            continue;
                        }
                        let id = picked_id(&levels[l], k, p);
                        match on_pick(id) {
                            // Stays open, showing the new state.
                            Some(new) => {
                                if relayout(ctx, &mut levels, new, at, ha, va) {
                                    crate::frames::start(capture, ANIM);
                                }
                                spin_timer(&levels);
                                if let Some((l, k)) = hit(&levels, cursor()) {
                                    hover(&mut levels, l, k);
                                }
                                continue;
                            }
                            None => {
                                result = id;
                                break;
                            }
                        }
                    }
                    _ => continue,
                }
            }
            WM_MOUSEWHEEL | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK => continue,
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let l = levels.len() - 1;
                let key = VIRTUAL_KEY(msg.wParam.0 as u16);
                // Left from the top level, Right where no submenu opens: the next menu bar menu.
                let into_sub = levels[l].hover.is_some_and(|k| matches!(levels[l].items[k].kind, Kind::Sub(_)));
                let step = match key {
                    VK_LEFT if l == 0 => -1,
                    VK_RIGHT if !into_sub => 1,
                    _ => 0,
                };
                if let Some(j) = (step != 0).then(|| zone_step(step)).flatten() {
                    SWITCH_TO.with(|s| s.set(Some(j)));
                    break;
                }
                match key {
                    VK_ESCAPE => {
                        if l == 0 {
                            break;
                        }
                        levels.truncate(l);
                    }
                    VK_MENU | VK_LWIN | VK_RWIN | VK_TAB => break,
                    VK_UP | VK_DOWN => {
                        let lv = &levels[l];
                        let n = lv.items.len();
                        let step = |k: usize| if key == VK_DOWN { (k + 1) % n } else { (k + n - 1) % n };
                        let mut k = lv.hover.map_or(if key == VK_DOWN { n - 1 } else { 0 }, |k| k);
                        for _ in 0..n {
                            k = step(k);
                            if lv.items[k].selectable() {
                                break;
                            }
                        }
                        if levels[l].items[k].selectable() {
                            set_hover(&mut levels[l], Some(k));
                        }
                    }
                    VK_RIGHT => {
                        if let Some(k) = levels[l].hover {
                            if matches!(levels[l].items[k].kind, Kind::Sub(_)) {
                                open_sub(&mut levels, l, k);
                                if let Some(first) = levels.last().and_then(|c| c.items.iter().position(|i| i.selectable())) {
                                    if let Some(c) = levels.last_mut() {
                                        set_hover(c, Some(first));
                                    }
                                }
                            }
                        }
                    }
                    VK_LEFT => {
                        if l > 0 {
                            levels.truncate(l);
                        }
                    }
                    VK_RETURN | VK_SPACE => {
                        if let Some(k) = levels[l].hover {
                            if matches!(levels[l].items[k].kind, Kind::Sub(_)) {
                                open_sub(&mut levels, l, k);
                            } else {
                                let id = levels[l].items[k].id;
                                match on_pick(id) {
                                    // Stays open, showing the new state.
                                    Some(new) => {
                                        if relayout(ctx, &mut levels, new, at, ha, va) {
                                            crate::frames::start(capture, ANIM);
                                        }
                                        if let Some((l, k)) = hit(&levels, cursor()) {
                                            hover(&mut levels, l, k);
                                        }
                                        continue;
                                    }
                                    None => {
                                        result = id;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR if ours => continue,
            _ => {}
        }
        crate::hang::dispatching(&msg);
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe {
        let _ = KillTimer(capture, SPIN);
        let _ = KillTimer(capture, TICK);
        crate::frames::stop(capture, ANIM);
        let _ = ReleaseCapture();
    }
    OPEN.with(|o| o.set(false));
    fade_away(ctx, levels);
    result
}

/// A small glass box asking for a short text (a name): `title`, a field starting with
/// `initial` (selected), Cancel / OK. Enter confirms; Esc, Cancel or switching away cancels.
/// Input methods compose at the caret. None = cancelled (or nothing typed).
pub fn prompt(title: &str, initial: &str) -> Option<String> {
    let ctx = CTX.with(|c| c.borrow_mut().take())?;
    let result = ask(&ctx, title, initial, false);
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
    result.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Like `prompt`, for a password: the text shows as dots, no input method composes, and
/// spaces are kept.
pub fn prompt_secret(title: &str) -> Option<String> {
    let ctx = CTX.with(|c| c.borrow_mut().take())?;
    let result = ask(&ctx, title, "", true);
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
    result.filter(|t| !t.is_empty())
}

fn ask(ctx: &Ctx, title: &str, initial: &str, secret: bool) -> Option<String> {
    use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
    let mut cur = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cur);
    }
    let s = scale_at(cur);
    let work = work_area(cur);
    let (w, h) = ((340.0 * s).round() as i32, (138.0 * s).round() as i32);
    let left = (work.left + work.right - w) / 2;
    let top = work.top + (work.bottom - work.top) / 3 - h / 2;
    let rect = RECT { left, top, right: left + w, bottom: top + h };
    let popup = Popup::new(&ctx.comp, ctx.hinstance, rect, s, ctx.look, 14.0).ok()?;
    let (wf, hf) = (w as f32, h as f32);
    let field = D2D_RECT_F { left: 16.0 * s, top: 44.0 * s, right: wf - 16.0 * s, bottom: 78.0 * s };
    let ok_r = D2D_RECT_F { left: wf - 16.0 * s - 84.0 * s, top: hf - 16.0 * s - 30.0 * s, right: wf - 16.0 * s, bottom: hf - 16.0 * s };
    let cancel_r = D2D_RECT_F { left: ok_r.left - 8.0 * s - 84.0 * s, right: ok_r.left - 8.0 * s, ..ok_r };
    let inside = |r: &D2D_RECT_F, x: f32, y: f32| x >= r.left && x < r.right && y >= r.top && y < r.bottom;

    let mut text: Vec<char> = initial.chars().collect();
    let mut caret = text.len();
    let mut all = !text.is_empty();
    let gfx = &ctx.gfx;
    let fmt = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(FONT, size * s, weight, align, false);
    let title_f = fmt(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
    let body_f = fmt(13.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
    let button_f = fmt(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER);
    // Width of the first `n` characters (where the caret goes).
    let width_of = |t: &[char]| -> f32 {
        let Some(f) = &body_f else { return 0.0 };
        let t: Vec<u16> = t.iter().collect::<String>().encode_utf16().collect();
        unsafe {
            let Ok(layout) = gfx.dwrite.CreateTextLayout(&t, f, 4000.0, 100.0) else { return 0.0 };
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_ok() {
                m.widthIncludingTrailingWhitespace
            } else {
                0.0
            }
        }
    };
    let text_x = field.left + 10.0 * s;
    let draw_box = |text: &[char], caret: usize, all: bool| {
        // A password shows as dots.
        let dots: Vec<char>;
        let text: &[char] = if secret {
            dots = vec!['\u{2022}'; text.len()];
            &dots
        } else {
            text
        };
        let shown: String = text.iter().collect();
        let caret_x = text_x + width_of(&text[..caret]);
        let full_w = width_of(text);
        let _ = popup.redraw(|dc| unsafe {
            dc.Clear(None);
            let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
            let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
            let put = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
                if let (Some(f), Some(b)) = (f, brush(c)) {
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            put(title, &title_f, D2D_RECT_F { left: 18.0 * s, top: 10.0 * s, right: wf - 18.0 * s, bottom: 38.0 * s }, ink(0.95));
            if let Some(b) = brush(ink(0.1)) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: field, radiusX: 8.0 * s, radiusY: 8.0 * s }, &b);
            }
            if let Some(b) = brush(D2D1_COLOR_F { a: 0.9, ..ACCENT }) {
                dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: field, radiusX: 8.0 * s, radiusY: 8.0 * s }, &b, 1.5 * s, None);
            }
            // Everything selected: the text on an accent tint, typing replaces it.
            if all && !text.is_empty() {
                if let Some(b) = brush(D2D1_COLOR_F { a: 0.45, ..ACCENT }) {
                    dc.FillRectangle(&D2D_RECT_F { left: text_x - 1.0 * s, top: field.top + 7.0 * s, right: text_x + full_w + 1.0 * s, bottom: field.bottom - 7.0 * s }, &b);
                }
            }
            put(&shown, &body_f, D2D_RECT_F { left: text_x, right: field.right - 8.0 * s, ..field }, ink(0.95));
            if !all {
                if let Some(b) = brush(ink(0.95)) {
                    dc.DrawLine(D2D_POINT_2F { x: caret_x, y: field.top + 8.0 * s }, D2D_POINT_2F { x: caret_x, y: field.bottom - 8.0 * s }, &b, 1.4 * s, None);
                }
            }
            for (r, label, fill) in [(cancel_r, crate::i18n::tr("取消"), ink(0.14)), (ok_r, crate::i18n::tr("好"), ACCENT)] {
                if let Some(b) = brush(fill) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 8.0 * s, radiusY: 8.0 * s }, &b);
                }
                put(label, &button_f, r, ink(0.97));
            }
        });
        // Input methods compose at the caret.
        unsafe {
            use windows::Win32::UI::Input::Ime::*;
            let himc = ImmGetContext(popup.hwnd);
            if !himc.is_invalid() {
                let at = |y: f32| POINT { x: caret_x as i32, y: y as i32 };
                let comp = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: at(field.top + 7.0 * s), ..Default::default() };
                let _ = ImmSetCompositionWindow(himc, &comp);
                let cand = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_CANDIDATEPOS, ptCurrentPos: at(field.bottom + 2.0 * s), ..Default::default() };
                let _ = ImmSetCandidateWindow(himc, &cand);
                let _ = ImmReleaseContext(popup.hwnd, himc);
            }
        }
    };
    if secret {
        // No input method for a password (it would show what is typed).
        unsafe {
            let _ = windows::Win32::UI::Input::Ime::ImmAssociateContext(popup.hwnd, windows::Win32::UI::Input::Ime::HIMC::default());
        }
    }
    draw_box(&text, caret, all);

    const TICK: usize = 0x4D50;
    let front = popup.hwnd;
    unsafe {
        SetTimer(popup.hwnd, TICK, 150, None);
    }
    let mut result = None;
    let mut msg = MSG::default();
    let shown = std::time::Instant::now();
    loop {
        let got = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if got.0 <= 0 {
            unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            break;
        }
        let mine = msg.hwnd == popup.hwnd;
        match msg.message {
            // Another window came to the front (a click elsewhere): cancel. Not in the first
            // moments, while our own activation settles.
            WM_TIMER if mine && msg.wParam.0 == TICK => {
                let fg = unsafe { GetForegroundWindow() };
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
                if shown.elapsed().as_millis() > 400 && fg != front && pid != std::process::id() && !fg.0.is_null() {
                    break;
                }
                continue;
            }
            WM_KEYDOWN if mine => {
                let key = VIRTUAL_KEY(msg.wParam.0 as u16);
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                let mut handled = true;
                match key {
                    VK_RETURN => {
                        result = Some(text.iter().collect::<String>());
                        break;
                    }
                    VK_ESCAPE => break,
                    VK_BACK => {
                        if all {
                            text.clear();
                            caret = 0;
                        } else if caret > 0 {
                            caret -= 1;
                            text.remove(caret);
                        }
                        all = false;
                    }
                    VK_DELETE => {
                        if all {
                            text.clear();
                            caret = 0;
                        } else if caret < text.len() {
                            text.remove(caret);
                        }
                        all = false;
                    }
                    VK_LEFT => {
                        caret = if all { 0 } else { caret.saturating_sub(1) };
                        all = false;
                    }
                    VK_RIGHT => {
                        caret = if all { text.len() } else { (caret + 1).min(text.len()) };
                        all = false;
                    }
                    VK_HOME => {
                        caret = 0;
                        all = false;
                    }
                    VK_END => {
                        caret = text.len();
                        all = false;
                    }
                    _ if ctrl && key == VIRTUAL_KEY(b'A' as u16) => all = true,
                    _ if ctrl && key == VIRTUAL_KEY(b'V' as u16) => {
                        if let Some(paste) = clipboard_text() {
                            if all {
                                text.clear();
                                caret = 0;
                                all = false;
                            }
                            for c in paste.chars().filter(|c| !c.is_control()) {
                                if text.len() < 64 {
                                    text.insert(caret, c);
                                    caret += 1;
                                }
                            }
                        }
                    }
                    _ => handled = false,
                }
                if handled {
                    draw_box(&text, caret, all);
                    continue;
                }
            }
            WM_CHAR if mine => {
                if let Some(c) = char::from_u32(msg.wParam.0 as u32).filter(|c| !c.is_control()) {
                    if all {
                        text.clear();
                        caret = 0;
                        all = false;
                    }
                    if text.len() < 64 {
                        text.insert(caret, c);
                        caret += 1;
                    }
                    draw_box(&text, caret, all);
                }
                continue;
            }
            WM_LBUTTONUP if mine => {
                let (x, y) = ((msg.lParam.0 & 0xFFFF) as i16 as f32, ((msg.lParam.0 >> 16) & 0xFFFF) as i16 as f32);
                if inside(&ok_r, x, y) {
                    result = Some(text.iter().collect::<String>());
                    break;
                }
                if inside(&cancel_r, x, y) {
                    break;
                }
                continue;
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MOUSEMOVE if mine => continue,
            _ => {}
        }
        crate::hang::dispatching(&msg);
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe {
        let _ = KillTimer(popup.hwnd, TICK);
    }
    popup.fade_out(&ctx.comp);
    DYING.with(|d| d.borrow_mut().push(Box::new(popup)));
    unsafe {
        SetTimer(HWND::default(), 0, 160, Some(reap));
    }
    result
}

/// Text on the clipboard, if any.
fn clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(HWND::default()).ok()?;
        let out = (|| {
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            let p = GlobalLock(windows::Win32::Foundation::HGLOBAL(h.0)) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while *p.add(n) != 0 && n < 4096 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(h.0));
            Some(s)
        })();
        let _ = CloseClipboard();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::strip_mnemonic;

    #[test]
    fn mnemonics() {
        assert_eq!(strip_mnemonic("&Open"), "Open");
        assert_eq!(strip_mnemonic("A && B"), "A & B");
        assert_eq!(strip_mnemonic("保存(&S)"), "保存");
        assert_eq!(strip_mnemonic("Send to"), "Send to");
    }
}
