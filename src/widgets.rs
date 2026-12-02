//! Desktop widgets: what each kind shows at each size, the card styles, and the weather art.
//! A child module of `desk`, which owns the cards (placing, dragging, glass) and calls
//! [`paint`] to fill a widget card.
//!
//! Sizes come in a grid so cards line up: small = one unit square, wide = two units by one,
//! large = two by two (scaled by the "widget size" setting). Styles: the shared glass, glass
//! washed with a colour, or "vivid" — a card in its own colour with a soft gloss and a lit rim
//! (the weather card takes the colour of the sky).

use std::f32::consts::PI;

use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::GetLocalTime;

use super::{rect, Painter};
use crate::config::Widget;
use crate::i18n::{fill, tr};
use crate::weather::{Sky, Weather};

/// Kinds, in the order the editor offers them: (id, name).
pub const KINDS: [(&str, &str); 12] = [
    ("analog", "指针时钟"),
    ("digital", "数字时钟"),
    ("date", "日期"),
    ("calendar", "日历"),
    ("battery", "电池"),
    ("system", "系统"),
    ("countdown", "倒计时"),
    ("music", "正在播放"),
    ("ai", "AI 用量"),
    ("notes", "便签"),
    ("tasks", "每日待办"),
    ("weather", "天气"),
];
pub const SIZES: [(&str, &str); 3] = [("small", "小"), ("wide", "宽"), ("large", "大")];
pub const STYLES: [(&str, &str); 3] = [("glass", "玻璃"), ("tint", "染色玻璃"), ("vivid", "多彩")];
/// Widget colours (RGB 0..1) and their names.
pub const COLORS: [((f32, f32, f32), &str); 9] = [
    ((0.23, 0.51, 0.96), "蓝"),
    ((0.55, 0.36, 0.96), "紫"),
    ((0.93, 0.28, 0.60), "粉"),
    ((0.94, 0.27, 0.27), "红"),
    ((0.98, 0.45, 0.09), "橙"),
    ((0.92, 0.62, 0.05), "琥珀"),
    ((0.13, 0.72, 0.37), "绿"),
    ((0.08, 0.66, 0.62), "青"),
    ((0.40, 0.45, 0.55), "石墨"),
];

/// One grid unit and the gap between units (DIPs, before the size setting).
pub const UNIT: f32 = 158.0;
pub const UNIT_GAP: f32 = 14.0;

/// A widget's card size (pixels) for its size name, DPI scale `s` and size setting `k`.
pub fn size_px(size: &str, s: f32, k: f32) -> (i32, i32) {
    let u = UNIT * s * k;
    let g = UNIT_GAP * s * k;
    let (w, h) = match size {
        "wide" => (2.0 * u + g, u),
        "large" => (2.0 * u + g, 2.0 * u + g),
        _ => (u, u),
    };
    (w.round() as i32, h.round() as i32)
}

/// What the widgets show besides the clock: filled in by the app as it learns it.
#[derive(Default)]
pub struct Feeds {
    pub media: Option<crate::media::MediaInfo>,
    /// The artwork as a bitmap, and the hash it was made from.
    pub art: Option<(u64, ID2D1Bitmap)>,
    pub ai: Option<crate::aiusage::Summary>,
    pub weather: Option<Weather>,
    /// The weather could not be found (no location and no city set).
    pub weather_missing: bool,
    pub cpu: f32,
    /// The music button under the pointer: widget id, button (0 previous, 1 play, 2 next),
    /// pressed.
    pub hot: Option<(u32, usize, bool)>,
}

fn color_of(w: &Widget) -> (f32, f32, f32) {
    COLORS.get(w.color as usize).map_or(COLORS[0].0, |c| c.0)
}

/// The sky's colour for a vivid weather card.
fn sky_color(sky: Sky, day: bool) -> (f32, f32, f32) {
    if !day {
        return match sky {
            Sky::Thunder => (0.36, 0.22, 0.58),
            Sky::Rain | Sky::HeavyRain | Sky::Showers | Sky::Drizzle => (0.18, 0.24, 0.38),
            _ => (0.10, 0.16, 0.38),
        };
    }
    match sky {
        Sky::Clear => (0.20, 0.55, 0.95),
        Sky::PartlyCloudy => (0.30, 0.55, 0.86),
        Sky::Cloudy | Sky::Fog => (0.46, 0.53, 0.63),
        Sky::Drizzle | Sky::Rain | Sky::Showers => (0.36, 0.47, 0.62),
        Sky::HeavyRain => (0.30, 0.38, 0.52),
        Sky::Snow => (0.52, 0.64, 0.80),
        Sky::Thunder => (0.44, 0.30, 0.66),
    }
}

/// The colour a vivid card is filled with (None: not vivid).
pub fn vivid_fill(w: &Widget, feeds: &Feeds) -> Option<(f32, f32, f32)> {
    if w.style != "vivid" {
        return None;
    }
    if w.kind == "weather" {
        if let Some(wx) = &feeds.weather {
            return Some(sky_color(wx.sky, wx.is_day));
        }
    }
    Some(color_of(w))
}

/// A vivid card: its colour, a little lighter at the top, a soft gloss and a lit rim.
pub unsafe fn paint_vivid(dc: &ID2D1DeviceContext, w: f32, h: f32, radius: f32, s: f32, c: (f32, f32, f32)) {
    let shape = D2D1_ROUNDED_RECT { rect: rect(0.0, 0.0, w, h), radiusX: radius, radiusY: radius };
    let light = |k: f32| D2D1_COLOR_F { r: c.0 + (1.0 - c.0) * k, g: c.1 + (1.0 - c.1) * k, b: c.2 + (1.0 - c.2) * k, a: 1.0 };
    let dark = |k: f32| D2D1_COLOR_F { r: c.0 * (1.0 - k), g: c.1 * (1.0 - k), b: c.2 * (1.0 - k), a: 1.0 };
    if let Some(b) = linear(dc, &[(0.0, light(0.16)), (1.0, dark(0.12))], (0.0, 0.0), (0.0, h)) {
        dc.FillRoundedRectangle(&shape, &b);
    }
    // Gloss: a soft light ellipse over the top half.
    let white = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
    if let Some(b) = radial(dc, &[(0.0, white(0.22)), (1.0, white(0.0))], (w * 0.3, 0.0), (w * 0.9, h * 0.55)) {
        dc.FillRoundedRectangle(&shape, &b);
    }
    // Lit rim: bright at the top left, fading round the card.
    let stroke = (1.2 * s).max(1.0);
    let rim = D2D1_ROUNDED_RECT { rect: rect(stroke / 2.0, stroke / 2.0, w - stroke / 2.0, h - stroke / 2.0), radiusX: radius - stroke / 2.0, radiusY: radius - stroke / 2.0 };
    if let Some(b) = linear(dc, &[(0.0, white(0.55)), (0.35, white(0.12)), (0.7, white(0.04)), (1.0, white(0.18))], (0.0, 0.0), (w, h)) {
        dc.DrawRoundedRectangle(&rim, &b, stroke, None);
    }
}

/// Glass washed with the widget's colour.
pub unsafe fn paint_tint(dc: &ID2D1DeviceContext, w: f32, h: f32, radius: f32, widget: &Widget) {
    if widget.style != "tint" {
        return;
    }
    let c = color_of(widget);
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: c.0, g: c.1, b: c.2, a: 0.42 }, None) {
        dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(0.0, 0.0, w, h), radiusX: radius, radiusY: radius }, &b);
    }
}

unsafe fn linear(dc: &ID2D1DeviceContext, stops: &[(f32, D2D1_COLOR_F)], from: (f32, f32), to: (f32, f32)) -> Option<ID2D1LinearGradientBrush> {
    let rt: &ID2D1RenderTarget = dc;
    let stops: Vec<D2D1_GRADIENT_STOP> = stops.iter().map(|(p, c)| D2D1_GRADIENT_STOP { position: *p, color: *c }).collect();
    let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: from.0, y: from.1 }, endPoint: D2D_POINT_2F { x: to.0, y: to.1 } };
    rt.CreateLinearGradientBrush(&props, None, &coll).ok()
}

unsafe fn radial(dc: &ID2D1DeviceContext, stops: &[(f32, D2D1_COLOR_F)], center: (f32, f32), radius: (f32, f32)) -> Option<ID2D1RadialGradientBrush> {
    let rt: &ID2D1RenderTarget = dc;
    let stops: Vec<D2D1_GRADIENT_STOP> = stops.iter().map(|(p, c)| D2D1_GRADIENT_STOP { position: *p, color: *c }).collect();
    let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
    let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
        center: D2D_POINT_2F { x: center.0, y: center.1 },
        gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 },
        radiusX: radius.0,
        radiusY: radius.1,
    };
    rt.CreateRadialGradientBrush(&props, None, &coll).ok()
}

fn rgba(c: (f32, f32, f32), a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.0, g: c.1, b: c.2, a }
}

const WHITE: (f32, f32, f32) = (1.0, 1.0, 1.0);
const GREEN: (f32, f32, f32) = (0.20, 0.84, 0.42);
const ORANGE: (f32, f32, f32) = (1.0, 0.62, 0.12);
const RED: (f32, f32, f32) = (1.0, 0.27, 0.27);
const BLUE: (f32, f32, f32) = (0.35, 0.68, 1.0);
const DISPLAY: &str = "Segoe UI Variable Display";
const TEXT: &str = "Segoe UI Variable Text";
const ICONS: &str = "Segoe Fluent Icons";

/// A ring: a faint full track and an arc from the top, clockwise, for `fraction`.
unsafe fn ring(dc: &ID2D1DeviceContext, cx: f32, cy: f32, r: f32, stroke: f32, fraction: f32, color: (f32, f32, f32)) {
    let center = D2D_POINT_2F { x: cx, y: cy };
    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(WHITE, 0.18), None) {
        dc.DrawEllipse(&D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r }, &b, stroke, None);
    }
    let f = fraction.clamp(0.0, 1.0);
    if f <= 0.0 {
        return;
    }
    let Ok(b) = dc.CreateSolidColorBrush(&rgba(color, 1.0), None) else { return };
    if f >= 0.999 {
        dc.DrawEllipse(&D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r }, &b, stroke, None);
        return;
    }
    let Ok(factory) = dc.GetFactory() else { return };
    let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() };
    let round = factory.CreateStrokeStyle(&props, None).ok();
    let a1 = -PI / 2.0 + f * 2.0 * PI;
    let Ok(path) = factory.CreatePathGeometry() else { return };
    let Ok(sink) = path.Open() else { return };
    sink.BeginFigure(D2D_POINT_2F { x: cx, y: cy - r }, D2D1_FIGURE_BEGIN_HOLLOW);
    sink.AddArc(&D2D1_ARC_SEGMENT {
        point: D2D_POINT_2F { x: cx + r * a1.cos(), y: cy + r * a1.sin() },
        size: D2D_SIZE_F { width: r, height: r },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: if f > 0.5 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
    });
    sink.EndFigure(D2D1_FIGURE_END_OPEN);
    let _ = sink.Close();
    dc.DrawGeometry(&path, &b, stroke, round.as_ref());
}

/// A widget's content (the card's glass or colour is already painted).
/// `hidden_drives`: disks the system widget leaves out ("D:"…).
pub unsafe fn paint(p: &Painter, widget: &Widget, feeds: &Feeds, hidden_drives: &[String], w: f32, h: f32) {
    match widget.kind.as_str() {
        "analog" => analog(p, w, h),
        "digital" => digital(p, w, h),
        "date" => date(p, w, h),
        "calendar" => calendar(p, w, h),
        "battery" => battery(p, w, h),
        "system" => system(p, feeds, hidden_drives, w, h),
        "countdown" => countdown(p, widget, w, h),
        "music" => music(p, feeds, feeds.hot.filter(|t| t.0 == widget.id).map(|t| (t.1, t.2)), w, h),
        "ai" => ai(p, feeds, w, h),
        "notes" => notes(p, widget, w, h),
        "tasks" => tasks(p, widget, w, h),
        "weather" => weather(p, feeds, w, h),
        _ => {}
    }
}

fn wide(w: f32, h: f32) -> bool {
    w > h * 1.5
}

// ------------------------------------------------------------------ clocks and dates

unsafe fn analog(p: &Painter, w: f32, h: f32) {
    let s = p.s;
    let st = GetLocalTime();
    let (face_w, text_left) = if wide(w, h) { (h, h) } else { (w, 0.0) };
    let r = (face_w.min(h) / 2.0 - 14.0 * s).max(10.0);
    let (cx, cy) = (face_w / 2.0, if wide(w, h) || h <= w { h / 2.0 } else { h / 2.0 });
    let dc = p.dc;
    // Face: a faint disc with hour marks.
    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(WHITE, 0.08), None) {
        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r }, &b);
    }
    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(WHITE, 0.75), None) {
        for k in 0..12 {
            let a = k as f32 * PI / 6.0;
            let (inner, width) = if k % 3 == 0 { (r * 0.80, 2.4 * s) } else { (r * 0.86, 1.3 * s) };
            let p0 = D2D_POINT_2F { x: cx + inner * a.sin(), y: cy - inner * a.cos() };
            let p1 = D2D_POINT_2F { x: cx + r * 0.94 * a.sin(), y: cy - r * 0.94 * a.cos() };
            dc.DrawLine(p0, p1, &b, width, None);
        }
    }
    let Ok(factory) = dc.GetFactory() else { return };
    let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() };
    let round = factory.CreateStrokeStyle(&props, None).ok();
    let minutes = st.wMinute as f32;
    let hours = (st.wHour % 12) as f32 + minutes / 60.0;
    let hand = |angle: f32, len: f32, width: f32, color: D2D1_COLOR_F| {
        if let Ok(b) = dc.CreateSolidColorBrush(&color, None) {
            let tip = D2D_POINT_2F { x: cx + len * angle.sin(), y: cy - len * angle.cos() };
            let tail = D2D_POINT_2F { x: cx - len * 0.14 * angle.sin(), y: cy + len * 0.14 * angle.cos() };
            dc.DrawLine(tail, tip, &b, width, round.as_ref());
        }
    };
    hand(hours * PI / 6.0, r * 0.52, 4.2 * s, rgba(WHITE, 0.97));
    hand(minutes * PI / 30.0, r * 0.80, 3.0 * s, rgba(WHITE, 0.97));
    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(ORANGE, 1.0), None) {
        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: 3.6 * s, radiusY: 3.6 * s }, &b);
    }
    if wide(w, h) {
        let tl = text_left;
        p.text(&format!("{:02}:{:02}", st.wHour, st.wMinute), DISPLAY, 40.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_LEADING, rect(tl, h * 0.22, w - 12.0 * s, h * 0.62), 0.97);
        p.text(&crate::i18n::clock_date(st.wMonth, st.wDay, st.wDayOfWeek), TEXT, 14.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(tl, h * 0.62, w - 12.0 * s, h * 0.80), 0.75);
    }
}

unsafe fn digital(p: &Painter, w: f32, h: f32) {
    let s = p.s;
    let st = GetLocalTime();
    let time = format!("{:02}:{:02}", st.wHour, st.wMinute);
    let date = crate::i18n::clock_date(st.wMonth, st.wDay, st.wDayOfWeek);
    let k = (h / (UNIT * s)).min(w / (UNIT * s * 2.0)).max(0.6);
    if w <= h * 1.2 && h < UNIT * s * 1.5 {
        // Small: the day on top, the time large, the date below.
        p.text(&weekday(st.wDayOfWeek), TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.14, w, h * 0.30), 0.8);
        p.text(&time, DISPLAY, 44.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.28, w, h * 0.70), 0.97);
        p.text(&month_day(st.wMonth, st.wDay), TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.70, w, h * 0.86), 0.7);
        return;
    }
    p.text(&time, DISPLAY, 64.0 * k, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.18, w, h * 0.68), 0.97);
    p.text(&date, TEXT, 15.0 * k.max(1.0), DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.66, w, h * 0.84), 0.75);
}

fn weekday(d: u16) -> String {
    const NAMES: [&str; 7] = ["星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六"];
    tr(NAMES[d as usize % 7]).to_string()
}

fn month_day(m: u16, d: u16) -> String {
    fill(tr("{}月{}日"), &[&m, &d])
}

unsafe fn date(p: &Painter, w: f32, h: f32) {
    let s = p.s;
    let st = GetLocalTime();
    if h > UNIT * s * 1.5 {
        calendar(p, w, h);
        return;
    }
    let col = if wide(w, h) { h } else { w };
    p.text_rgba(&weekday(st.wDayOfWeek), TEXT, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.12, col, h * 0.28), rgba(RED, 1.0));
    p.text(&st.wDay.to_string(), DISPLAY, 64.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.24, col, h * 0.74), 0.97);
    p.text(&crate::i18n::month_title(st.wYear, st.wMonth), TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.72, col, h * 0.88), 0.7);
    if wide(w, h) {
        // This week: seven days, today lit.
        let left = col;
        let cw = (w - left - 14.0 * s) / 7.0;
        let heads = crate::i18n::weekday_heads();
        for k in 0..7 {
            let offset = k as i32 - st.wDayOfWeek as i32;
            let day = day_shift(st.wYear as i32, st.wMonth as i32, st.wDay as i32, offset);
            let x = left + k as f32 * cw;
            p.text(&heads[k], TEXT, 11.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(x, h * 0.30, x + cw, h * 0.44), 0.55);
            let r = rect(x, h * 0.46, x + cw, h * 0.66);
            if offset == 0 {
                let c = D2D_POINT_2F { x: x + cw / 2.0, y: (r.top + r.bottom) / 2.0 };
                if let Ok(b) = p.dc.CreateSolidColorBrush(&rgba(RED, 0.95), None) {
                    p.dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: 12.0 * s, radiusY: 12.0 * s }, &b);
                }
            }
            p.text(&day.to_string(), TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, r, if offset == 0 { 1.0 } else { 0.85 });
        }
    }
}

/// The day of the month `offset` days from the given date.
fn day_shift(y: i32, m: i32, d: i32, offset: i32) -> i32 {
    let mut d = d + offset;
    let mut m = m;
    let mut y = y;
    while d < 1 {
        m -= 1;
        if m < 1 {
            m = 12;
            y -= 1;
        }
        d += super::days_in_month(y, m);
    }
    loop {
        let n = super::days_in_month(y, m);
        if d <= n {
            return d;
        }
        d -= n;
        m += 1;
        if m > 12 {
            m = 1;
            y += 1;
        }
    }
}

unsafe fn calendar(p: &Painter, w: f32, h: f32) {
    let s = p.s;
    let st = GetLocalTime();
    let small = h < UNIT * s * 1.5;
    let pad = if small { 10.0 * s } else { 14.0 * s };
    let title_h = if small { 22.0 * s } else { 34.0 * s };
    let size = if small { 10.0 } else { 12.5 };
    p.text(&crate::i18n::month_title(st.wYear, st.wMonth), TEXT, if small { 12.0 } else { 15.0 }, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad + 4.0 * s, pad * 0.6, w, pad * 0.6 + title_h), 0.97);
    let cw = (w - 2.0 * pad) / 7.0;
    let top = pad * 0.6 + title_h;
    let first = (st.wDayOfWeek as i32 - (st.wDay as i32 - 1) % 7 + 7) % 7;
    let days = super::days_in_month(st.wYear as i32, st.wMonth as i32);
    let rows = ((first + days) as f32 / 7.0).ceil();
    let head_h = if small { 14.0 * s } else { 20.0 * s };
    let ch = ((h - top - head_h - pad * 0.6) / rows).max(8.0 * s);
    for (k, d) in crate::i18n::weekday_heads().iter().enumerate() {
        p.text(d, TEXT, size * 0.9, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(pad + k as f32 * cw, top, pad + (k + 1) as f32 * cw, top + head_h), 0.55);
    }
    for day in 1..=days {
        let n = first + day - 1;
        let (row, col) = (n / 7, n % 7);
        let x = pad + col as f32 * cw;
        let y = top + head_h + row as f32 * ch;
        let r = rect(x, y, x + cw, y + ch);
        if day == st.wDay as i32 {
            let c = D2D_POINT_2F { x: x + cw / 2.0, y: y + ch / 2.0 };
            let rad = (cw.min(ch) / 2.0 - 1.0 * s).max(4.0 * s);
            if let Ok(b) = p.dc.CreateSolidColorBrush(&rgba(RED, 0.95), None) {
                p.dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: rad, radiusY: rad }, &b);
            }
            p.text(&day.to_string(), TEXT, size, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, r, 1.0);
        } else {
            let weekend = col == 0 || col == 6;
            p.text(&day.to_string(), TEXT, size, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, r, if weekend { 0.6 } else { 0.92 });
        }
    }
}

// ------------------------------------------------------------------ battery, system, AI

unsafe fn battery(p: &Painter, w: f32, h: f32) {
    let s = p.s;
    let mut st = SYSTEM_POWER_STATUS::default();
    let known = GetSystemPowerStatus(&mut st).is_ok();
    // No battery (a desktop PC), or unknown: on mains power.
    let has_battery = known && st.BatteryFlag & 128 == 0 && st.BatteryLifePercent <= 100;
    let col = if wide(w, h) { h } else { w };
    let (cx, cy) = (col / 2.0, if wide(w, h) { h / 2.0 } else { h * 0.44 });
    let r = (col.min(h) * 0.30).max(14.0 * s);
    if !has_battery {
        ring(p.dc, cx, cy, r, 7.0 * s, 1.0, GREEN);
        p.text("\u{E83E}", ICONS, 24.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(cx - r, cy - r, cx + r, cy + r), 0.95);
        let label = tr("交流电源");
        if wide(w, h) {
            p.text(label, TEXT, 18.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(col, h * 0.36, w - 12.0 * s, h * 0.64), 0.95);
        } else {
            p.text(label, TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.78, w, h * 0.94), 0.9);
        }
        return;
    }
    let pct = st.BatteryLifePercent as f32 / 100.0;
    let charging = st.ACLineStatus == 1;
    let color = if charging { GREEN } else if pct <= 0.1 { RED } else if pct <= 0.2 { ORANGE } else { GREEN };
    ring(p.dc, cx, cy, r, 7.0 * s, pct, color);
    let glyph = if charging { "\u{E83E}" } else { "\u{E850}" };
    p.text(glyph, ICONS, 20.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(cx - r, cy - r, cx + r, cy + r), 0.95);
    let text = format!("{}%", st.BatteryLifePercent);
    let left = if st.BatteryLifeTime != u32::MAX && !charging {
        let m = st.BatteryLifeTime / 60;
        fill(tr("剩余 {} 小时 {} 分"), &[&(m / 60), &(m % 60)])
    } else if charging {
        tr("正在充电").to_string()
    } else {
        String::new()
    };
    if wide(w, h) {
        p.text(&text, DISPLAY, 34.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(col, h * 0.24, w - 12.0 * s, h * 0.58), 0.97);
        p.text(&left, TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(col, h * 0.58, w - 12.0 * s, h * 0.76), 0.7);
    } else {
        p.text(&text, TEXT, 15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.76, w, h * 0.94), 0.95);
    }
}

unsafe fn system(p: &Painter, feeds: &Feeds, hidden_drives: &[String], w: f32, h: f32) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let s = p.s;
    let mut mem = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let mem_load = if GlobalMemoryStatusEx(&mut mem).is_ok() { mem.dwMemoryLoad as f32 / 100.0 } else { 0.0 };
    let cpu = feeds.cpu.clamp(0.0, 1.0);
    if !wide(w, h) && h < UNIT * s * 1.5 {
        // Small: two rings.
        let r = (w * 0.18).max(12.0 * s);
        for (k, (label, v)) in [("CPU", cpu), (tr("内存"), mem_load)].iter().enumerate() {
            let cx = w * (0.28 + 0.44 * k as f32);
            let cy = h * 0.42;
            ring(p.dc, cx, cy, r, 6.0 * s, *v, if *v > 0.85 { ORANGE } else { BLUE });
            p.text(&format!("{:.0}", v * 100.0), TEXT, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(cx - r, cy - r, cx + r, cy + r), 0.95);
            p.text(label, TEXT, 11.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(cx - r * 1.6, h * 0.70, cx + r * 1.6, h * 0.86), 0.75);
        }
        return;
    }
    const GB: f64 = 1073741824.0;
    let mut rows: Vec<(String, f32, String)> = vec![
        ("CPU".into(), cpu, String::new()),
        (tr("内存").into(), mem_load, format!("{:.1} / {:.0} GB", (mem.ullTotalPhys - mem.ullAvailPhys) as f64 / GB, mem.ullTotalPhys as f64 / GB)),
    ];
    for (letter, label) in super::fixed_drives().into_iter().filter(|(l, _)| !hidden_drives.iter().any(|d| d.eq_ignore_ascii_case(l))) {
        let (mut total, mut free) = (0u64, 0u64);
        let root = windows::core::HSTRING::from(format!("{letter}\\"));
        if windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(&root, None, Some(&mut total), Some(&mut free)).is_ok() && total > 0 {
            let used = total - free;
            let name = if label.is_empty() { fill(tr("磁盘 {}"), &[&letter]) } else { format!("{label} ({letter})") };
            let size = |b: u64| if b as f64 >= 1024.0 * GB { format!("{:.1} TB", b as f64 / GB / 1024.0) } else { format!("{:.0} GB", b as f64 / GB) };
            rows.push((name, used as f32 / total as f32, format!("{} / {}", size(used), size(total))));
        }
    }
    let row_h = 40.0 * s;
    let fit = (((h - 16.0 * s) / row_h).floor() as usize).max(1);
    rows.truncate(fit);
    let top = (h - rows.len() as f32 * row_h) / 2.0;
    for (k, (label, value, detail)) in rows.iter().enumerate() {
        let y = top + k as f32 * row_h;
        p.text(label, TEXT, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(16.0 * s, y, w / 2.0, y + 18.0 * s), 0.95);
        let right = if detail.is_empty() { format!("{:.0}%", value * 100.0) } else { format!("{detail}   {:.0}%", value * 100.0) };
        p.text(&right, TEXT, 11.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w / 3.0, y, w - 16.0 * s, y + 18.0 * s), 0.7);
        let track = rect(16.0 * s, y + 23.0 * s, w - 16.0 * s, y + 28.0 * s);
        p.round(track, 2.5 * s, 0.2);
        if *value > 0.0 {
            p.round(rect(track.left, track.top, track.left + (track.right - track.left) * value.clamp(0.0, 1.0), track.bottom), 2.5 * s, 0.9);
        }
    }
}

unsafe fn ai(p: &Painter, feeds: &Feeds, w: f32, h: f32) {
    let s = p.s;
    let Some(sum) = feeds.ai.as_ref().filter(|a| a.present) else {
        p.text(tr("没有 AI 用量记录"), TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.4, w - 10.0 * s, h * 0.6), 0.6);
        return;
    };
    let col = if wide(w, h) || h > UNIT * s * 1.5 { h.min(UNIT * s) } else { w };
    let (cx, cy) = (col / 2.0, if h > UNIT * s * 1.5 { col / 2.0 } else if wide(w, h) { h / 2.0 } else { h * 0.44 });
    let r = (col * 0.30).max(14.0 * s);
    let used = sum.tightest().unwrap_or(0.0);
    let color = if used >= 0.9 { RED } else if used >= 0.7 { ORANGE } else { GREEN };
    ring(p.dc, cx, cy, r, 7.0 * s, if sum.tightest().is_some() { used } else { 0.0 }, color);
    let centre = if sum.tightest().is_some() { format!("{:.0}%", used * 100.0) } else { "AI".into() };
    p.text(&centre, TEXT, 15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(cx - r, cy - r, cx + r, cy + r), 0.95);
    let rate = fill(tr("{}/秒"), &[&crate::aiusage::short(sum.rate5 as f64)]);
    let day = fill(tr("24 小时 {} tokens"), &[&crate::aiusage::short(sum.day as f64)]);
    if wide(w, h) || h > UNIT * s * 1.5 {
        let left = col + 4.0 * s;
        let base = if h > UNIT * s * 1.5 { 0.0 } else { h * 0.18 };
        p.text(&rate, DISPLAY, 26.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(left, base + 20.0 * s, w - 12.0 * s, base + 60.0 * s), 0.97);
        p.text(&day, TEXT, 12.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(left, base + 62.0 * s, w - 12.0 * s, base + 82.0 * s), 0.7);
        if h > UNIT * s * 1.5 && !sum.hours.is_empty() {
            // Tokens per hour over the last day.
            let (top, bottom) = (col + 10.0 * s, h - 18.0 * s);
            let max = sum.hours.iter().copied().max().unwrap_or(1).max(1) as f32;
            let bw = (w - 32.0 * s) / sum.hours.len() as f32;
            for (k, v) in sum.hours.iter().enumerate() {
                let x = 16.0 * s + k as f32 * bw;
                let bh = (bottom - top) * (*v as f32 / max);
                p.round(rect(x + 1.0 * s, bottom - bh.max(2.0 * s), x + bw - 1.0 * s, bottom), 1.5 * s, 0.75);
            }
        }
    } else {
        p.text(&rate, TEXT, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.76, w, h * 0.92), 0.9);
    }
}

// ------------------------------------------------------------------ countdown, notes, tasks

/// Days from today to "YYYY-MM-DD" (negative once past).
fn days_until(date: &str) -> Option<i64> {
    let mut it = date.trim().split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (it.next()??, it.next()??, it.next()??);
    let st = unsafe { GetLocalTime() };
    Some(day_number(y, m, d) - day_number(st.wYear as i64, st.wMonth as i64, st.wDay as i64))
}

/// Days since 1970-01-01 of a civil date.
fn day_number(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Today as "YYYY-MM-DD".
pub fn today() -> String {
    let st = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
}

unsafe fn countdown(p: &Painter, wg: &Widget, w: f32, h: f32) {
    let s = p.s;
    let title = if wg.title.trim().is_empty() { tr("倒计时").to_string() } else { wg.title.clone() };
    let Some(days) = days_until(&wg.date) else {
        p.text(&title, TEXT, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.30, w - 10.0 * s, h * 0.48), 0.95);
        p.text(tr("点按设置日期"), TEXT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.50, w - 10.0 * s, h * 0.66), 0.6);
        return;
    };
    let (big, label) = match days {
        0 => (tr("今天").to_string(), String::new()),
        d if d > 0 => (d.to_string(), tr("天后").to_string()),
        d => ((-d).to_string(), tr("天前").to_string()),
    };
    let k = if h > UNIT * s * 1.5 { 1.6 } else { 1.0 };
    p.text(&title, TEXT, 14.0 * k, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.12, w - 10.0 * s, h * 0.30), 0.9);
    p.text(&big, DISPLAY, 54.0 * k, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.28, w, h * 0.70), 0.97);
    p.text(&format!("{label}  {}", wg.date), TEXT, 12.0 * k, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.70, w - 10.0 * s, h * 0.86), 0.7);
}

unsafe fn notes(p: &Painter, wg: &Widget, w: f32, h: f32) {
    let s = p.s;
    let pad = 16.0 * s;
    p.text(tr("便签"), TEXT, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 12.0 * s, w - pad, 30.0 * s), 0.6);
    if wg.text.trim().is_empty() {
        p.text(tr("点按写点什么"), TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 36.0 * s, w - pad, 56.0 * s), 0.5);
        return;
    }
    if let Some(f) = p.format(TEXT, 13.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, true) {
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
        p.draw(&wg.text, &f, rect(pad, 34.0 * s, w - pad, h - 12.0 * s), rgba(WHITE, 0.95), true);
    }
}

/// The rows of a tasks widget (rects in card pixels), for drawing and clicks.
pub fn task_rows(wg: &Widget, w: f32, h: f32, s: f32) -> Vec<D2D_RECT_F> {
    let top = 40.0 * s;
    let row = 28.0 * s;
    let fit = (((h - top - 8.0 * s) / row).floor() as usize).max(1);
    (0..wg.tasks.len().min(fit)).map(|k| rect(12.0 * s, top + k as f32 * row, w - 12.0 * s, top + (k + 1) as f32 * row)).collect()
}

unsafe fn tasks(p: &Painter, wg: &Widget, w: f32, h: f32) {
    let s = p.s;
    let today = today();
    let done = wg.tasks.iter().filter(|t| t.done_on == today).count();
    p.text(tr("今日待办"), TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(16.0 * s, 10.0 * s, w - 60.0 * s, 32.0 * s), 0.95);
    p.text(&format!("{done}/{}", wg.tasks.len()), TEXT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w - 70.0 * s, 10.0 * s, w - 16.0 * s, 32.0 * s), 0.6);
    if wg.tasks.is_empty() {
        p.text(tr("在设置里添加待办"), TEXT, 12.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(16.0 * s, 40.0 * s, w - 16.0 * s, 60.0 * s), 0.5);
        return;
    }
    for (task, r) in wg.tasks.iter().zip(task_rows(wg, w, h, s)) {
        let ticked = task.done_on == today;
        let c = D2D_POINT_2F { x: r.left + 10.0 * s, y: (r.top + r.bottom) / 2.0 };
        let rad = 7.5 * s;
        if ticked {
            if let Ok(b) = p.dc.CreateSolidColorBrush(&rgba(GREEN, 1.0), None) {
                p.dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: rad, radiusY: rad }, &b);
            }
            p.text("\u{E73E}", ICONS, 9.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(c.x - rad, c.y - rad, c.x + rad, c.y + rad), 1.0);
        } else if let Ok(b) = p.dc.CreateSolidColorBrush(&rgba(WHITE, 0.6), None) {
            p.dc.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: rad, radiusY: rad }, &b, 1.5 * s, None);
        }
        p.text(&task.text, TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(r.left + 26.0 * s, r.top, r.right, r.bottom), if ticked { 0.45 } else { 0.95 });
        if ticked {
            // Struck through.
            let mid = (r.top + r.bottom) / 2.0;
            let len = p.measure(&task.text, 13.0).min(r.right - r.left - 26.0 * s);
            p.fill(rect(r.left + 26.0 * s, mid, r.left + 26.0 * s + len, mid + 1.0 * s), 0.45);
        }
    }
}

// ------------------------------------------------------------------ music

/// Where the music widget's parts go (card pixels): the artwork, the title and artist lines
/// (None: no room), and the previous / play-pause / next buttons. Drawing and clicks share it.
struct MusicLayout {
    art: D2D_RECT_F,
    title: D2D_RECT_F,
    artist: Option<D2D_RECT_F>,
    centred: bool,
    buttons: [D2D_RECT_F; 3],
}

fn music_layout(w: f32, h: f32, s: f32) -> MusicLayout {
    let pad = 14.0 * s;
    let b = 30.0 * s;
    let row = |cx: f32, cy: f32| {
        let gap = 40.0 * s;
        [-1.0f32, 0.0, 1.0].map(|k| rect(cx + k * gap - b / 2.0, cy - b / 2.0, cx + k * gap + b / 2.0, cy + b / 2.0))
    };
    if h > UNIT * s * 1.5 {
        // Large: artwork on top, then title, artist and the buttons.
        let size = (w - 2.0 * pad).min(h - 2.0 * pad - 96.0 * s);
        let art = rect((w - size) / 2.0, pad, (w + size) / 2.0, pad + size);
        let top = art.bottom + 8.0 * s;
        MusicLayout {
            art,
            title: rect(pad, top, w - pad, top + 20.0 * s),
            artist: Some(rect(pad, top + 20.0 * s, w - pad, top + 38.0 * s)),
            centred: true,
            buttons: row(w / 2.0, (top + 38.0 * s + h - pad) / 2.0),
        }
    } else if wide(w, h) {
        // Wide: artwork on the left; title, artist and buttons beside it.
        let size = h - 2.0 * pad;
        let art = rect(pad, pad, pad + size, pad + size);
        let left = art.right + 16.0 * s;
        MusicLayout {
            art,
            title: rect(left, h * 0.14, w - pad, h * 0.34),
            artist: Some(rect(left, h * 0.34, w - pad, h * 0.50)),
            centred: false,
            buttons: row(left + 40.0 * s + b / 2.0, h * 0.72),
        }
    } else {
        // Small: artwork, the title under it, buttons at the bottom.
        let size = (w * 0.46).round();
        let art = rect((w - size) / 2.0, 12.0 * s, (w + size) / 2.0, 12.0 * s + size);
        MusicLayout {
            art,
            title: rect(10.0 * s, art.bottom + 4.0 * s, w - 10.0 * s, art.bottom + 22.0 * s),
            artist: None,
            centred: true,
            buttons: row(w / 2.0, h - 10.0 * s - b / 2.0),
        }
    }
}

unsafe fn music(p: &Painter, feeds: &Feeds, hot: Option<(usize, bool)>, w: f32, h: f32) {
    let s = p.s;
    let Some(m) = feeds.media.as_ref().filter(|m| !m.title.is_empty()) else {
        p.text("\u{E8D6}", ICONS, 28.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(0.0, h * 0.26, w, h * 0.50), 0.5);
        p.text(tr("没有在播放"), TEXT, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.54, w - 10.0 * s, h * 0.70), 0.6);
        return;
    };
    let l = music_layout(w, h, s);
    let art_rect = l.art;
    match &feeds.art {
        Some((_, bmp)) => {
            // Rounded artwork: draw through a rounded clip layer.
            if let Ok(factory) = p.dc.GetFactory() {
                if let Ok(geo) = factory.CreateRoundedRectangleGeometry(&D2D1_ROUNDED_RECT { rect: art_rect, radiusX: 10.0 * s, radiusY: 10.0 * s }) {
                    let params = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: art_rect,
                        geometricMask: std::mem::ManuallyDrop::new(Some(geo.into())),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: windows::Foundation::Numerics::Matrix3x2::identity(),
                        opacity: 1.0,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    p.dc.PushLayer(&params, None);
                    p.dc.DrawBitmap(bmp, Some(&art_rect), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    p.dc.PopLayer();
                    let _ = std::mem::ManuallyDrop::into_inner(params.geometricMask);
                }
            }
        }
        None => {
            p.round(art_rect, 10.0 * s, 0.14);
            p.text("\u{E8D6}", ICONS, 26.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, art_rect, 0.7);
        }
    }
    let align = if l.centred { DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING };
    p.text(&m.title, TEXT, if l.centred { 13.0 } else { 15.0 }, DWRITE_FONT_WEIGHT_SEMI_BOLD, align, l.title, 0.97);
    if let Some(r) = l.artist {
        p.text(&m.artist, TEXT, 12.5, DWRITE_FONT_WEIGHT_NORMAL, align, r, 0.7);
    }
    // Previous, play / pause (a white disc), next.
    let [prev, play, next] = l.buttons;
    // Under the pointer: a soft disc behind previous / next, and a pressed button sinks a
    // little (the play disc grows on hover and shrinks while pressed).
    let disc = |r: D2D_RECT_F, scale: f32, color: D2D1_COLOR_F| {
        let c = D2D_POINT_2F { x: (r.left + r.right) / 2.0, y: (r.top + r.bottom) / 2.0 };
        let rad = (r.right - r.left) / 2.0 * scale;
        if let Ok(b) = p.dc.CreateSolidColorBrush(&color, None) {
            p.dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: rad, radiusY: rad }, &b);
        }
    };
    for (k, r) in [(0, prev), (2, next)] {
        if let Some((_, pressed)) = hot.filter(|h| h.0 == k) {
            disc(r, if pressed { 0.92 } else { 1.0 }, rgba(WHITE, if pressed { 0.30 } else { 0.18 }));
        }
    }
    let play_scale = match hot {
        Some((1, true)) => 0.9,
        Some((1, false)) => 1.08,
        _ => 1.0,
    };
    let play = {
        let (cx, cy) = ((play.left + play.right) / 2.0, (play.top + play.bottom) / 2.0);
        let half = (play.right - play.left) / 2.0 * play_scale;
        rect(cx - half, cy - half, cx + half, cy + half)
    };
    p.text("\u{E892}", ICONS, 15.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, prev, 0.92);
    p.text("\u{E893}", ICONS, 15.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, next, 0.92);
    let c = D2D_POINT_2F { x: (play.left + play.right) / 2.0, y: (play.top + play.bottom) / 2.0 };
    if let Ok(b) = p.dc.CreateSolidColorBrush(&rgba(WHITE, 0.95), None) {
        let r = (play.right - play.left) / 2.0;
        p.dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: r, radiusY: r }, &b);
    }
    let glyph = if m.playing { "\u{E769}" } else { "\u{E768}" };
    if let Some(f) = p.format(ICONS, 13.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, false) {
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        // The play triangle looks centred a touch to the right.
        let nudge = if m.playing { 0.0 } else { 1.0 * s };
        p.draw(glyph, &f, rect(play.left + nudge, play.top, play.right + nudge, play.bottom), D2D1_COLOR_F { r: 0.08, g: 0.08, b: 0.1, a: 1.0 }, false);
    }
}

// ------------------------------------------------------------------ weather

/// What the sky is doing, in words.
fn sky_words(sky: Sky, day: bool) -> &'static str {
    match sky {
        Sky::Clear => {
            if day {
                "晴"
            } else {
                "晴朗的夜晚"
            }
        }
        Sky::PartlyCloudy => "多云",
        Sky::Cloudy => "阴",
        Sky::Fog => "雾",
        Sky::Drizzle => "毛毛雨",
        Sky::Rain => "雨",
        Sky::HeavyRain => "大雨",
        Sky::Showers => "阵雨",
        Sky::Snow => "雪",
        Sky::Thunder => "雷雨",
    }
}

unsafe fn weather(p: &Painter, feeds: &Feeds, w: f32, h: f32) {
    let s = p.s;
    let Some(wx) = &feeds.weather else {
        let text = if feeds.weather_missing { tr("在设置里填写城市") } else { tr("正在获取天气…") };
        p.text(text, TEXT, 12.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(10.0 * s, h * 0.42, w - 10.0 * s, h * 0.60), 0.6);
        return;
    };
    let large = h > UNIT * s * 1.5;
    let pad = 16.0 * s;
    let words = tr(sky_words(wx.sky, wx.is_day));
    // Windows' location has no town name: say where it is instead.
    let place = if wx.place.is_empty() { tr("当前位置").to_string() } else { wx.place.clone() };
    let rain = wx.rain_at.as_ref().map(|t| fill(tr("{} 可能下雨"), &[t]));
    if !wide(w, h) && !large {
        // Small: place, temperature, art, sky, high / low.
        p.text(&place, TEXT, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 12.0 * s, w - pad, 30.0 * s), 0.95);
        p.text(&format!("{:.0}°", wx.temp), DISPLAY, 40.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 28.0 * s, w - pad, 82.0 * s), 0.97);
        sky_art(p.dc, wx.sky, wx.is_day, w - pad - 22.0 * s, 52.0 * s, 20.0 * s);
        let line = rain.clone().unwrap_or_else(|| words.to_string());
        p.text(&line, TEXT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, h - 50.0 * s, w - pad, h - 32.0 * s), 0.9);
        p.text(&fill(tr("最高 {}° 最低 {}°"), &[&format!("{:.0}", wx.high), &format!("{:.0}", wx.low)]), TEXT, 11.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, h - 32.0 * s, w - pad, h - 14.0 * s), 0.7);
        return;
    }
    let high_low = fill(tr("最高 {}° 最低 {}°"), &[&format!("{:.0}", wx.high), &format!("{:.0}", wx.low)]);
    // The next hours in a row: time, sky, temperature.
    let hours_row = |top: f32, bottom: f32, art_r: f32, big: bool| {
        let n = wx.hours.len().max(1) as f32;
        let cw = (w - 2.0 * pad) / n;
        let (hs, ts) = if big { (12.0, 14.0) } else { (11.0, 12.5) };
        let line = (bottom - top) / 3.0;
        for (k, (hour, t, sky)) in wx.hours.iter().enumerate() {
            let x = pad + k as f32 * cw;
            p.text(hour, TEXT, hs, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(x, top, x + cw, top + line), 0.7);
            sky_art(p.dc, *sky, wx.is_day, x + cw / 2.0, top + line * 1.45, art_r);
            p.text(&format!("{:.0}°", t), TEXT, ts, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, rect(x, top + line * 2.0, x + cw, bottom), 0.95);
        }
    };
    if !large {
        // Wide, like iOS's medium weather: place and temperature on the left, the sky, what
        // it is doing and today's high / low on the right; the next hours below.
        p.text(&place, TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 11.0 * s, w * 0.58, 29.0 * s), 0.95);
        p.text(&format!("{:.0}°", wx.temp), DISPLAY, 38.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 25.0 * s, w * 0.58, 76.0 * s), 0.97);
        sky_art(p.dc, wx.sky, wx.is_day, w - pad - 16.0 * s, 28.0 * s, 15.0 * s);
        let line = rain.clone().unwrap_or_else(|| words.to_string());
        p.text(&line, TEXT, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w * 0.4, 50.0 * s, w - pad, 66.0 * s), 0.95);
        p.text(&high_low, TEXT, 11.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w * 0.4, 66.0 * s, w - pad, 82.0 * s), 0.75);
        p.fill(rect(pad, 88.0 * s, w - pad, 88.0 * s + (1.0 * s).max(1.0)), 0.16);
        hours_row(92.0 * s, h - 8.0 * s, 9.0 * s, false);
        return;
    }
    // Large: the same on top with more room, a line of details, then the next hours.
    let band = UNIT * s;
    p.text(&place, TEXT, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 14.0 * s, w * 0.6, 34.0 * s), 0.95);
    p.text(&format!("{:.0}°", wx.temp), DISPLAY, 50.0, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, 32.0 * s, w * 0.6, 96.0 * s), 0.97);
    sky_art(p.dc, wx.sky, wx.is_day, w - pad - 34.0 * s, 46.0 * s, 28.0 * s);
    p.text(words, TEXT, 13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w * 0.4, 84.0 * s, w - pad, 102.0 * s), 0.95);
    p.text(&high_low, TEXT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w * 0.4, 102.0 * s, w - pad, 120.0 * s), 0.75);
    let detail = rain.unwrap_or_else(|| fill(tr("体感 {}° · 湿度 {}% · 风 {} km/h"), &[&format!("{:.0}", wx.feels_like), &wx.humidity, &format!("{:.0}", wx.wind_kmh)]));
    p.text(&detail, TEXT, 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, rect(pad, band - 30.0 * s, w - pad, band - 12.0 * s), 0.8);
    p.fill(rect(pad, band, w - pad, band + 1.0 * s), 0.16);
    hours_row(band + 14.0 * s, h - 16.0 * s, 15.0 * s, true);
}

/// The sky drawn with some volume, centred at (cx, cy), about `r` in radius.
unsafe fn sky_art(dc: &ID2D1DeviceContext, sky: Sky, day: bool, cx: f32, cy: f32, r: f32) {
    let cloudy = !matches!(sky, Sky::Clear);
    let wet = matches!(sky, Sky::Drizzle | Sky::Rain | Sky::HeavyRain | Sky::Showers | Sky::Thunder);
    // The sun or moon, behind the cloud (up and left when there is one).
    if matches!(sky, Sky::Clear | Sky::PartlyCloudy) || (!wet && !matches!(sky, Sky::Cloudy | Sky::Fog | Sky::Snow)) {
        let (sx, sy, sr) = if cloudy { (cx - r * 0.35, cy - r * 0.30, r * 0.55) } else { (cx, cy, r * 0.62) };
        if day {
            sun(dc, sx, sy, sr);
        } else {
            moon(dc, sx, sy, sr);
        }
    }
    if cloudy {
        let dark = matches!(sky, Sky::HeavyRain | Sky::Thunder);
        cloud(dc, cx + r * 0.08, cy + r * 0.12, r * 0.95, dark);
    }
    if matches!(sky, Sky::Fog) {
        if let Ok(b) = dc.CreateSolidColorBrush(&rgba(WHITE, 0.7), None) {
            for k in 0..3 {
                let y = cy + r * (0.55 + 0.22 * k as f32);
                dc.DrawLine(D2D_POINT_2F { x: cx - r * 0.8, y }, D2D_POINT_2F { x: cx + r * 0.8, y }, &b, r * 0.09, None);
            }
        }
    }
    if wet {
        let drops = match sky {
            Sky::Drizzle => 3,
            Sky::HeavyRain => 5,
            _ => 4,
        };
        if let Ok(b) = dc.CreateSolidColorBrush(&rgba(BLUE, 0.95), None) {
            let len = if matches!(sky, Sky::Drizzle) { r * 0.18 } else { r * 0.30 };
            for k in 0..drops {
                let x = cx - r * 0.55 + k as f32 * (r * 1.1 / (drops - 1).max(1) as f32);
                let y = cy + r * 0.62 + if k % 2 == 0 { 0.0 } else { r * 0.12 };
                dc.DrawLine(D2D_POINT_2F { x, y }, D2D_POINT_2F { x: x - len * 0.35, y: y + len }, &b, r * 0.10, None);
            }
        }
    }
    if matches!(sky, Sky::Thunder) {
        if let Ok(factory) = dc.GetFactory() {
            if let Ok(path) = factory.CreatePathGeometry() {
                if let Ok(sink) = path.Open() {
                    let pt = |x: f32, y: f32| D2D_POINT_2F { x: cx + x * r, y: cy + y * r };
                    sink.BeginFigure(pt(0.05, 0.30), D2D1_FIGURE_BEGIN_FILLED);
                    for q in [pt(-0.22, 0.78), pt(0.0, 0.74), pt(-0.12, 1.10), pt(0.28, 0.56), pt(0.06, 0.60), pt(0.20, 0.30)] {
                        sink.AddLine(q);
                    }
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    let _ = sink.Close();
                    if let Ok(b) = dc.CreateSolidColorBrush(&rgba((1.0, 0.84, 0.2), 1.0), None) {
                        dc.FillGeometry(&path, &b, None);
                    }
                }
            }
        }
    }
    if matches!(sky, Sky::Snow) {
        if let Ok(b) = dc.CreateSolidColorBrush(&rgba(WHITE, 0.95), None) {
            for (x, y) in [(-0.45, 0.75), (0.0, 0.85), (0.45, 0.75), (-0.22, 1.02), (0.24, 1.02)] {
                dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx + x * r, y: cy + y * r }, radiusX: r * 0.08, radiusY: r * 0.08 }, &b);
            }
        }
    }
}

/// A glowing sun: a soft halo and a warm disc, lighter at the top.
unsafe fn sun(dc: &ID2D1DeviceContext, cx: f32, cy: f32, r: f32) {
    let warm = |a: f32| D2D1_COLOR_F { r: 1.0, g: 0.78, b: 0.25, a };
    if let Some(b) = radial(dc, &[(0.0, warm(0.55)), (0.55, warm(0.18)), (1.0, warm(0.0))], (cx, cy), (r * 1.9, r * 1.9)) {
        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r * 1.9, radiusY: r * 1.9 }, &b);
    }
    let top = D2D1_COLOR_F { r: 1.0, g: 0.93, b: 0.55, a: 1.0 };
    let bottom = D2D1_COLOR_F { r: 1.0, g: 0.66, b: 0.12, a: 1.0 };
    if let Some(b) = linear(dc, &[(0.0, top), (1.0, bottom)], (cx, cy - r), (cx, cy + r)) {
        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r }, &b);
    }
}

/// A crescent moon with a faint glow.
unsafe fn moon(dc: &ID2D1DeviceContext, cx: f32, cy: f32, r: f32) {
    let pale = |a: f32| D2D1_COLOR_F { r: 0.92, g: 0.94, b: 1.0, a };
    if let Some(b) = radial(dc, &[(0.0, pale(0.30)), (1.0, pale(0.0))], (cx, cy), (r * 1.7, r * 1.7)) {
        dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r * 1.7, radiusY: r * 1.7 }, &b);
    }
    let Ok(factory) = dc.GetFactory() else { return };
    let (Ok(full), Ok(bite)) = (
        factory.CreateEllipseGeometry(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r }),
        factory.CreateEllipseGeometry(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx + r * 0.55, y: cy - r * 0.35 }, radiusX: r * 0.85, radiusY: r * 0.85 }),
    ) else {
        return;
    };
    let Ok(path) = factory.CreatePathGeometry() else { return };
    let Ok(sink) = path.Open() else { return };
    let _ = full.CombineWithGeometry(&bite, D2D1_COMBINE_MODE_EXCLUDE, None, 0.25, &sink);
    let _ = sink.Close();
    if let Some(b) = linear(dc, &[(0.0, pale(1.0)), (1.0, D2D1_COLOR_F { r: 0.80, g: 0.84, b: 0.95, a: 1.0 })], (cx - r, cy - r), (cx + r, cy + r)) {
        dc.FillGeometry(&path, &b, None);
    }
}

/// A cloud lit from above, with a soft shadow under it.
unsafe fn cloud(dc: &ID2D1DeviceContext, cx: f32, cy: f32, r: f32, dark: bool) {
    let Ok(factory) = dc.GetFactory() else { return };
    let puffs = [(-0.45, 0.10, 0.38), (-0.05, -0.12, 0.50), (0.40, 0.08, 0.40)];
    let shape = |dx: f32, dy: f32| -> Option<ID2D1PathGeometry> {
        let path = factory.CreatePathGeometry().ok()?;
        let sink = path.Open().ok()?;
        let mut geo: Vec<ID2D1Geometry> = Vec::new();
        for (x, y, k) in puffs {
            if let Ok(e) = factory.CreateEllipseGeometry(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx + x * r + dx, y: cy + y * r + dy }, radiusX: k * r, radiusY: k * r }) {
                geo.push(e.into());
            }
        }
        if let Ok(base) = factory.CreateRoundedRectangleGeometry(&D2D1_ROUNDED_RECT {
            rect: rect(cx - 0.80 * r + dx, cy + 0.02 * r + dy, cx + 0.80 * r + dx, cy + 0.48 * r + dy),
            radiusX: 0.23 * r,
            radiusY: 0.23 * r,
        }) {
            geo.push(base.into());
        }
        let group = factory.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &geo.iter().map(|g| Some(g.clone())).collect::<Vec<_>>()).ok()?;
        // Merge the overlapping parts into one outline.
        let outline: ID2D1Geometry = group.into();
        outline.Outline(None, 0.25, &sink).ok()?;
        sink.Close().ok()?;
        Some(path)
    };
    if let (Some(shadow), Ok(b)) = (shape(0.0, r * 0.12), dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.05, a: 0.22 }, None)) {
        dc.FillGeometry(&shadow, &b, None);
    }
    let Some(body) = shape(0.0, 0.0) else { return };
    let (top, bottom) = if dark {
        (D2D1_COLOR_F { r: 0.78, g: 0.80, b: 0.86, a: 1.0 }, D2D1_COLOR_F { r: 0.50, g: 0.53, b: 0.62, a: 1.0 })
    } else {
        (D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, D2D1_COLOR_F { r: 0.80, g: 0.84, b: 0.90, a: 1.0 })
    };
    if let Some(b) = linear(dc, &[(0.0, top), (1.0, bottom)], (cx, cy - 0.62 * r), (cx, cy + 0.48 * r)) {
        dc.FillGeometry(&body, &b, None);
    }
}

// ------------------------------------------------------------------ clicks

/// What a click on a widget does.
pub enum Click {
    Nothing,
    /// Open a program / URI.
    Open(&'static str),
    /// Bring the music player up.
    Player,
    /// Edit the widget in Settings.
    Edit,
    /// Tick / untick the task at this index.
    Task(usize),
    /// A music button: 0 previous, 1 play / pause, 2 next.
    Media(usize),
}

/// What a click at (x, y) (card pixels) on a widget does.
pub fn click(wg: &Widget, x: f32, y: f32, w: f32, h: f32, s: f32) -> Click {
    match wg.kind.as_str() {
        "analog" | "digital" => Click::Open("ms-clock:"),
        "battery" => Click::Open("ms-settings:batterysaver"),
        "system" => Click::Open("taskmgr.exe"),
        "weather" => Click::Open("msnweather:"),
        "music" => {
            let l = music_layout(w, h, s);
            let hit = |r: &D2D_RECT_F| x >= r.left - 6.0 * s && x < r.right + 6.0 * s && y >= r.top - 6.0 * s && y < r.bottom + 6.0 * s;
            match l.buttons.iter().position(hit) {
                Some(k) => Click::Media(k),
                None if hit(&l.art) => Click::Player,
                None => Click::Nothing,
            }
        }
        "notes" | "countdown" => Click::Edit,
        "tasks" => match task_rows(wg, w, h, s).iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom) {
            Some(k) => Click::Task(k),
            None if wg.tasks.is_empty() => Click::Edit,
            None => Click::Nothing,
        },
        _ => Click::Nothing,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn day_shift_crosses_months() {
        assert_eq!(super::day_shift(2026, 12, 2, -3), 29);
        assert_eq!(super::day_shift(2026, 12, 30, 3), 2);
        assert_eq!(super::day_shift(2024, 3, 1, -1), 29);
    }

    #[test]
    fn day_numbers() {
        assert_eq!(super::day_number(1970, 1, 1), 0);
        assert_eq!(super::day_number(2026, 12, 25) - super::day_number(2026, 12, 2), 23);
    }
}
