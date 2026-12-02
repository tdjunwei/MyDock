//! The menu bar clock's calendar: a month on glass. The arrows (or the wheel) step months,
//! clicking the title goes back to today, and two rows below open the notification center and
//! the date & time settings.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::gfx::Gfx;
use crate::popup::Popup;

// Layout in DIPs.
const PAD: f32 = 16.0;
const CELL: f32 = 34.0;
const W: f32 = 7.0 * CELL + 2.0 * PAD;
const HEAD: f32 = 46.0;
const HEADS: f32 = 22.0;
const ROW: f32 = 34.0;
const GAP: f32 = 10.0;
const H: f32 = HEAD + HEADS + 6.0 * CELL + GAP + 2.0 * ROW + 10.0;
const UI_FONT: &str = "Segoe UI Variable Text";
const ICON_FONT: &str = "Segoe Fluent Icons";

#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Title,
    Prev,
    Next,
    Notifications,
    DateSettings,
}

pub enum Action {
    Nothing,
    Redraw,
    Close,
}

pub struct Calendar {
    pub popup: Popup,
    year: i32,
    month: u32,
    today: (i32, u32, u32),
    hover: Option<Spot>,
    /// The way the month last changed (-1 back, 1 forward; 0 = none to animate).
    dir: i32,
    /// The month sliding in: (x offset in pixels, opacity).
    slide: std::cell::Cell<(f32, f32)>,
    /// A slide under way: (start, direction); stepped by `tick`.
    anim: Option<(std::time::Instant, i32)>,
    /// Christmas theme: count down to the 25th and mark it.
    pub christmas: bool,
}

/// Days from `today` to the next Christmas Day (0 on the day).
fn days_to_christmas(today: (i32, u32, u32)) -> i32 {
    let ordinal = |y: i32, m: u32, d: u32| (1..m).map(|k| days_in(y, k) as i32).sum::<i32>() + d as i32;
    let (y, m, d) = today;
    let now = ordinal(y, m, d);
    let this = ordinal(y, 12, 25);
    if now <= this {
        this - now
    } else {
        // After the 25th: to next year's (the rest of this year, then next year's day).
        (ordinal(y, 12, 31) - now) + ordinal(y + 1, 12, 25)
    }
}

/// Popup rectangle hanging below `anchor` (the clock's bottom center), kept on its screen.
pub fn rect_for(anchor: POINT, s: f32) -> RECT {
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    let mut left = anchor.x - w / 2;
    unsafe {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
            let margin = (8.0 * s) as i32;
            left = left.min(mi.rcMonitor.right - w - margin).max(mi.rcMonitor.left + margin);
        }
    }
    let top = anchor.y + (6.0 * s) as i32;
    RECT { left, top, right: left + w, bottom: top + h }
}

fn days_in(year: i32, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Day of the week, 0 = Sunday (Sakamoto's method).
fn weekday(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    ((y + y / 4 - y / 100 + y / 400 + T[(month - 1) as usize] + day as i32).rem_euclid(7)) as u32
}

impl Calendar {
    pub fn new(popup: Popup) -> Self {
        let st = unsafe { GetLocalTime() };
        let today = (st.wYear as i32, st.wMonth as u32, st.wDay as u32);
        Self { popup, year: today.0, month: today.1, today, hover: None, dir: 0, slide: std::cell::Cell::new((0.0, 1.0)), anim: None, christmas: false }
    }

    fn spot_rect(&self, spot: Spot) -> D2D_RECT_F {
        let s = self.popup.s;
        let w = self.popup.w;
        match spot {
            Spot::Title => D2D_RECT_F { left: PAD * s, top: 8.0 * s, right: w - 84.0 * s, bottom: HEAD * s - 6.0 * s },
            Spot::Prev => D2D_RECT_F { left: w - 80.0 * s, top: 9.0 * s, right: w - 48.0 * s, bottom: HEAD * s - 7.0 * s },
            Spot::Next => D2D_RECT_F { left: w - 46.0 * s, top: 9.0 * s, right: w - 14.0 * s, bottom: HEAD * s - 7.0 * s },
            Spot::Notifications | Spot::DateSettings => {
                let k = if spot == Spot::Notifications { 0.0 } else { 1.0 };
                let top = (HEAD + HEADS + 6.0 * CELL + GAP + k * ROW) * s;
                D2D_RECT_F { left: 8.0 * s, top, right: w - 8.0 * s, bottom: top + ROW * s }
            }
        }
    }

    fn at(&self, x: f32, y: f32) -> Option<Spot> {
        [Spot::Title, Spot::Prev, Spot::Next, Spot::Notifications, Spot::DateSettings].into_iter().find(|&sp| {
            let r = self.spot_rect(sp);
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        let h = self.at(x, y);
        let changed = h != self.hover;
        self.hover = h;
        changed
    }

    /// Previous (`-1`) or next (`1`) month.
    pub fn step(&mut self, by: i32) {
        let m = self.year * 12 + self.month as i32 - 1 + by;
        self.year = m.div_euclid(12);
        self.month = (m.rem_euclid(12) + 1) as u32;
        self.dir = by.signum();
    }

    /// Redraw; a new month slides in from the side it came from (≈180 ms). True while it
    /// slides: call `tick` every frame (from a timer, so each frame reaches the screen).
    pub fn animate(&mut self, gfx: &Gfx) -> bool {
        let dir = std::mem::take(&mut self.dir);
        if dir == 0 {
            self.draw(gfx);
            return self.anim.is_some();
        }
        self.anim = Some((std::time::Instant::now(), dir));
        self.tick(gfx)
    }

    /// One frame of the slide; false when it is over.
    pub fn tick(&mut self, gfx: &Gfx) -> bool {
        let Some((start, dir)) = self.anim else { return false };
        let x = start.elapsed().as_secs_f32() / 0.18;
        let t = crate::util::ease_out(x);
        let reach = 28.0 * self.popup.s * dir as f32;
        self.slide.set((reach * (1.0 - t), 0.15 + 0.85 * t));
        self.draw(gfx);
        if x >= 1.0 {
            self.anim = None;
            self.slide.set((0.0, 1.0));
        }
        self.anim.is_some()
    }

    pub fn on_wheel(&mut self, delta: i16) -> Action {
        self.step(if delta > 0 { -1 } else { 1 });
        Action::Redraw
    }

    pub fn on_click(&mut self, x: f32, y: f32) -> Action {
        match self.at(x, y) {
            Some(Spot::Prev) => {
                self.step(-1);
                Action::Redraw
            }
            Some(Spot::Next) => {
                self.step(1);
                Action::Redraw
            }
            Some(Spot::Title) => {
                let (from, to) = (self.year * 12 + self.month as i32, self.today.0 * 12 + self.today.1 as i32);
                self.dir = (to - from).signum();
                (self.year, self.month) = (self.today.0, self.today.1);
                Action::Redraw
            }
            Some(Spot::Notifications) => {
                crate::bar::open_notification_center();
                Action::Close
            }
            Some(Spot::DateSettings) => {
                crate::bar::launch_target("ms-settings:dateandtime");
                Action::Close
            }
            None => Action::Nothing,
        }
    }

    pub fn draw(&self, gfx: &Gfx) {
        let s = self.popup.s;
        let w = self.popup.w;
        let (year, month, today, hover) = (self.year, self.month, self.today, self.hover);
        let rects: Vec<(Spot, D2D_RECT_F)> = [Spot::Title, Spot::Prev, Spot::Next, Spot::Notifications, Spot::DateSettings].iter().map(|&sp| (sp, self.spot_rect(sp))).collect();
        let fmt = |family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(family, size * s, weight, align, false);
        let title = fmt(UI_FONT, 16.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
        let center = fmt(UI_FONT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER);
        let head = fmt(UI_FONT, 11.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER);
        let row = fmt(UI_FONT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
        let icons = fmt(ICON_FONT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER);
        let month_title = crate::i18n::month_title(year as u16, month as u16);
        let heads = crate::i18n::weekday_heads();
        let rows = [crate::i18n::tr("通知中心"), crate::i18n::tr("日期和时间设置…")];
        let christmas = self.christmas;
        let countdown = match days_to_christmas(today) {
            0 => crate::i18n::tr("圣诞快乐！").to_string(),
            n => crate::i18n::fill(crate::i18n::tr("距圣诞节 {} 天"), &[&n]),
        };
        let (dx, fade) = self.slide.get();
        let _ = self.popup.redraw(|dc| unsafe {
            dc.Clear(None);
            let brush = |a: f32| dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a }, None).ok();
            let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, a: f32| {
                if let (Some(f), Some(b)) = (f, brush(a)) {
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    let t: Vec<u16> = t.encode_utf16().collect();
                    dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                }
            };
            let highlight = |r: D2D_RECT_F| {
                if let Some(b) = brush(0.14) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 7.0 * s, radiusY: 7.0 * s }, &b);
                }
            };
            for (sp, r) in &rects {
                if hover == Some(*sp) {
                    highlight(*r);
                }
                match sp {
                    Spot::Title => text(&month_title, &title, D2D_RECT_F { left: r.left + 4.0 * s + dx * 0.5, right: r.right + dx * 0.5, ..*r }, 0.95 * fade),
                    Spot::Prev => text("\u{E76B}", &icons, *r, 0.85),
                    Spot::Next => text("\u{E76C}", &icons, *r, 0.85),
                    Spot::Notifications => {
                        text(rows[0], &row, D2D_RECT_F { left: r.left + 10.0 * s, ..*r }, 0.9);
                        if christmas {
                            if let (Some(f), Ok(b)) = (fmt(UI_FONT, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING), dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.35, g: 0.88, b: 0.52, a: 1.0 }, None)) {
                                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                                let t: Vec<u16> = countdown.encode_utf16().collect();
                                dc.DrawText(&t, &f, &D2D_RECT_F { right: r.right - 10.0 * s, ..*r }, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                            }
                        }
                    }
                    Spot::DateSettings => text(rows[1], &row, D2D_RECT_F { left: r.left + 10.0 * s, ..*r }, 0.9),
                }
            }
            let top = HEAD * s;
            for (k, hd) in heads.iter().enumerate() {
                let x = (PAD + k as f32 * CELL) * s;
                text(hd, &head, D2D_RECT_F { left: x, top, right: x + CELL * s, bottom: top + HEADS * s }, 0.5);
            }
            // The grid: this month's days, with the neighbouring months' faded around them.
            let first = weekday(year, month, 1);
            let n = days_in(year, month);
            let (py, pm) = if month == 1 { (year - 1, 12) } else { (year, month - 1) };
            let prev_n = days_in(py, pm);
            let grid_top = top + HEADS * s;
            for cell in 0..42u32 {
                let (r, c) = (cell / 7, cell % 7);
                let x = (PAD + c as f32 * CELL) * s + dx;
                let y = grid_top + r as f32 * CELL * s;
                let rect = D2D_RECT_F { left: x, top: y, right: x + CELL * s, bottom: y + CELL * s };
                let (day, inside) = if cell < first {
                    (prev_n - (first - 1 - cell), false)
                } else if cell - first < n {
                    (cell - first + 1, true)
                } else {
                    (cell - first - n + 1, false)
                };
                let is_today = inside && (year, month, day) == today;
                if is_today {
                    if let Ok(red) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 0.27, b: 0.23, a: fade }, None) {
                        let cx = (rect.left + rect.right) / 2.0;
                        let cy = (rect.top + rect.bottom) / 2.0;
                        let rad = 13.0 * s;
                        dc.FillEllipse(&D2D1_ELLIPSE { point: windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F { x: cx, y: cy }, radiusX: rad, radiusY: rad }, &red);
                    }
                }
                // Christmas Day: a green ring round it.
                if christmas && inside && month == 12 && day == 25 && !is_today {
                    if let Ok(green) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.30, g: 0.85, b: 0.48, a: fade }, None) {
                        let c = windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F { x: (rect.left + rect.right) / 2.0, y: (rect.top + rect.bottom) / 2.0 };
                        dc.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 13.0 * s, radiusY: 13.0 * s }, &green, 1.8 * s, None);
                    }
                }
                let weekend = c == 0 || c == 6;
                let alpha = if !inside { 0.25 } else if is_today { 1.0 } else if weekend { 0.6 } else { 0.92 };
                text(&day.to_string(), &center, rect, alpha * fade);
            }
            // A hairline between the month and the rows below.
            if let Some(b) = brush(0.12) {
                let y = grid_top + 6.0 * CELL * s + GAP * s / 2.0;
                dc.FillRectangle(&D2D_RECT_F { left: 12.0 * s, top: y, right: w - 12.0 * s, bottom: y + 1.0 }, &b);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn christmas_countdown() {
        assert_eq!(days_to_christmas((2026, 12, 2)), 23);
        assert_eq!(days_to_christmas((2026, 12, 25)), 0);
        assert_eq!(days_to_christmas((2026, 12, 26)), 364);
        assert_eq!(days_to_christmas((2027, 12, 26)), 365);
    }

    #[test]
    fn weekdays() {
        assert_eq!(weekday(2026, 12, 2), 3); // Wednesday
        assert_eq!(weekday(2024, 2, 29), 4); // Thursday
        assert_eq!(weekday(2000, 1, 1), 6); // Saturday
        assert_eq!(days_in(2024, 2), 29);
        assert_eq!(days_in(2100, 2), 28);
    }
}
