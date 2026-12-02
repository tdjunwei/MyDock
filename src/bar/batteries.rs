//! The dock's wireless-device battery tile: up to four rings in an app-sized tile, each with
//! the device's glyph (and its percentage when there is room), green, orange at 20 % or less,
//! red at 10 % or less, grey while the device sleeps, with a bolt while it charges. A click
//! lists every device with its name and level. The levels come from `crate::devices`, read
//! on a thread of the app's own.

use std::f32::consts::PI;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::UI::Composition::CompositionDrawingSurface;

use crate::comp::{self, Comp};
use crate::devices::{Device, DeviceKind};
use crate::gfx::Gfx;

/// The glyph (Segoe Fluent Icons) for a kind of device.
fn glyph(kind: DeviceKind) -> char {
    match kind {
        DeviceKind::Mouse => '\u{E962}',
        DeviceKind::Keyboard => '\u{E765}',
        DeviceKind::Headset => '\u{E7F6}',
        DeviceKind::Gamepad => '\u{E7FC}',
        DeviceKind::Other => '\u{E702}',
    }
}

/// Ring colour for a device.
fn color(d: &Device) -> D2D1_COLOR_F {
    let (r, g, b) = match d.level {
        _ if d.asleep => (0.62, 0.64, 0.68),
        None => (0.62, 0.64, 0.68),
        Some(l) if l <= 10 => (1.0, 0.27, 0.27),
        Some(l) if l <= 20 => (1.0, 0.62, 0.12),
        Some(_) => (0.20, 0.84, 0.42),
    };
    D2D1_COLOR_F { r, g, b, a: 1.0 }
}

/// Draw the tile (`px` square) for `devices` into `surface`.
pub fn draw(gfx: &Gfx, surface: &CompositionDrawingSurface, px: f32, devices: &[Device]) {
    let _ = comp::draw(surface, |dc| unsafe {
        let m = px * 0.07;
        let tile = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: m, top: m, right: px - m, bottom: px - m }, radiusX: px * 0.22, radiusY: px * 0.22 };
        // An app-icon-like tile: dark glass, lit from the top.
        let rt: &ID2D1RenderTarget = dc;
        let stops = [
            D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { r: 0.24, g: 0.25, b: 0.30, a: 1.0 } },
            D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { r: 0.10, g: 0.11, b: 0.14, a: 1.0 } },
        ];
        if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: 0.0, y: m }, endPoint: D2D_POINT_2F { x: 0.0, y: px - m } };
            if let Ok(b) = rt.CreateLinearGradientBrush(&props, None, &coll) {
                dc.FillRoundedRectangle(&tile, &b);
            }
        }
        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.16 }, None) {
            dc.DrawRoundedRectangle(&tile, &b, px * 0.012, None);
        }
        let shown = &devices[..devices.len().min(4)];
        let inner = px - 2.0 * m;
        // Where the rings go: one large, two side by side, or a 2 x 2 grid. With one or two
        // the level is written inside (legible at dock size); with more, the device's glyph.
        let spots: Vec<(f32, f32, f32)> = match shown.len() {
            1 => vec![(px / 2.0, px / 2.0, inner * 0.33)],
            2 => vec![(m + inner * 0.27, px / 2.0, inner * 0.20), (px - m - inner * 0.27, px / 2.0, inner * 0.20)],
            _ => (0..shown.len()).map(|k| (m + inner * (0.27 + 0.46 * (k % 2) as f32), m + inner * (0.27 + 0.46 * (k / 2) as f32), inner * 0.17)).collect(),
        };
        let numbers = shown.len() <= 2;
        for (d, (cx, cy, r)) in shown.iter().zip(spots) {
            let stroke = (r * if numbers { 0.24 } else { 0.20 }).max(2.0);
            ring(dc, cx, cy, r, stroke, d.level.map_or(1.0, |l| l as f32 / 100.0), color(d));
            let inside = D2D_RECT_F { left: cx - r, top: cy - r, right: cx + r, bottom: cy + r };
            let alpha = if d.asleep { 0.55 } else { 0.97 };
            match d.level {
                Some(l) if numbers => text(gfx, dc, &l.to_string(), "Segoe UI Variable Display", r * if l >= 100 { 0.74 } else { 0.92 }, inside, alpha),
                _ => text(gfx, dc, &glyph(d.kind).to_string(), "Segoe Fluent Icons", r * 0.82, inside, alpha),
            }
            if d.charging {
                let b = r * 0.62;
                text(gfx, dc, "\u{E945}", "Segoe Fluent Icons", b, D2D_RECT_F { left: cx + r * 0.50, top: cy - r * 1.25, right: cx + r * 0.50 + b * 1.4, bottom: cy - r * 1.25 + b * 1.4 }, 1.0);
            }
        }
    });
}

unsafe fn ring(dc: &ID2D1DeviceContext, cx: f32, cy: f32, r: f32, stroke: f32, fraction: f32, c: D2D1_COLOR_F) {
    let center = D2D_POINT_2F { x: cx, y: cy };
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.16 }, None) {
        dc.DrawEllipse(&D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r }, &b, stroke, None);
    }
    let f = fraction.clamp(0.0, 1.0);
    let Ok(b) = dc.CreateSolidColorBrush(&c, None) else { return };
    if f >= 0.999 {
        dc.DrawEllipse(&D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r }, &b, stroke, None);
        return;
    }
    if f <= 0.0 {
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

unsafe fn text(gfx: &Gfx, dc: &ID2D1DeviceContext, t: &str, family: &str, size: f32, r: D2D_RECT_F, alpha: f32) {
    let Some(f) = gfx.text_format(family, size, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, false) else { return };
    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }, None) {
        let w: Vec<u16> = t.encode_utf16().collect();
        dc.DrawText(&w, &f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }
}

/// What the user chose in the battery menu.
pub enum Choice {
    Nothing,
    /// Take the tile off the dock.
    Remove,
}

/// The battery menu above the tile: every device with its level, then Bluetooth settings
/// and "Remove from Dock".
pub fn menu(owner: HWND, anchor: POINT, devices: &[Device]) -> Choice {
    use crate::i18n::{fill, tr};
    use crate::menu::{HAlign, Item, VAlign};
    const SETTINGS: usize = 1;
    const REMOVE: usize = 2;
    let mut items = vec![Item::header(tr("无线设备电量"))];
    for (k, d) in devices.iter().enumerate() {
        let level = match (d.level, d.asleep) {
            (Some(l), true) => fill(tr("{}%（休眠中）"), &[&l]),
            (None, true) => tr("休眠中").to_string(),
            (Some(l), false) => format!("{l}%"),
            (None, false) => tr("已连接").to_string(),
        };
        let charging = if d.charging { format!(" · {}", tr("正在充电")) } else { String::new() };
        items.push(Item::badge(100 + k, format!("{}    {level}{charging}", d.name), glyph(d.kind), !d.asleep, None).enabled(false));
    }
    items.push(Item::separator());
    items.push(Item::action(SETTINGS, tr("蓝牙和其他设备设置…")));
    items.push(Item::action(REMOVE, tr("从程序坞移除")));
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(owner);
    }
    match crate::menu::track_live(owner, items, anchor, HAlign::Center, VAlign::Bottom, &mut |_| None) {
        SETTINGS => {
            super::launch_target("ms-settings:bluetooth");
            Choice::Nothing
        }
        REMOVE => Choice::Remove,
        _ => Choice::Nothing,
    }
}

/// Make the tile's surface (drawn by `draw`).
pub fn surface(comp: &Comp, px: f32) -> Option<CompositionDrawingSurface> {
    comp.surface(px, px).ok()
}

/// The hover card above the tile: each device's glyph, name and level on glass.
pub struct Tip {
    popup: crate::popup::Popup,
}

impl Tip {
    /// Show it above `icon` (screen pixels).
    pub fn show(comp: &Comp, gfx: &Gfx, hinstance: windows::Win32::Foundation::HINSTANCE, icon: RECT, s: f32, look: crate::comp::Look, devices: &[Device]) -> Option<Tip> {
        use crate::i18n::tr;
        if devices.is_empty() {
            return None;
        }
        let row = 30.0 * s;
        let (w, h) = ((250.0 * s).round(), (16.0 * s + row * devices.len() as f32).round());
        let cx = (icon.left + icon.right) / 2;
        let bottom = icon.top - (10.0 * s) as i32;
        let rect = RECT { left: cx - (w / 2.0) as i32, top: bottom - h as i32, right: cx + (w / 2.0) as i32, bottom };
        let popup = crate::popup::Popup::new_menu(comp, hinstance, rect, s, look, 12.0).ok()?;
        let lines: Vec<(char, String, String, D2D1_COLOR_F)> = devices
            .iter()
            .map(|d| {
                let state = match (d.level, d.asleep, d.charging) {
                    (Some(l), true, _) => format!("{l}% · {}", tr("休眠中")),
                    (None, true, _) => tr("休眠中").to_string(),
                    (Some(l), false, true) => format!("{l}% · {}", tr("正在充电")),
                    (Some(l), false, false) => format!("{l}%"),
                    (None, false, _) => tr("已连接").to_string(),
                };
                (glyph(d.kind), d.name.clone(), state, color(d))
            })
            .collect();
        let _ = popup.redraw(|dc| unsafe {
            for (k, (g, name, state, c)) in lines.iter().enumerate() {
                let top = 8.0 * s + k as f32 * row;
                let mid = top + row / 2.0;
                // A small ring for the level, the glyph beside it, then name and level.
                if let Ok(b) = dc.CreateSolidColorBrush(c, None) {
                    dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: 20.0 * s, y: mid }, radiusX: 4.0 * s, radiusY: 4.0 * s }, &b);
                }
                text_left(gfx, dc, &g.to_string(), "Segoe Fluent Icons", 14.0 * s, D2D_RECT_F { left: 32.0 * s, top, right: 54.0 * s, bottom: top + row }, 0.9);
                text_left(gfx, dc, name, "Segoe UI Variable Text", 13.0 * s, D2D_RECT_F { left: 58.0 * s, top, right: w - 92.0 * s, bottom: top + row }, 0.95);
                text_right(gfx, dc, state, 12.5 * s, D2D_RECT_F { left: w - 120.0 * s, top, right: w - 14.0 * s, bottom: top + row });
            }
        });
        if let Some(v) = popup.root_visual() {
            let _ = comp.animate_in(&v, w, h, s);
        }
        Some(Tip { popup })
    }

    /// Start fading out; drop it about 160 ms later.
    pub fn fade(&self, comp: &Comp) {
        self.popup.fade_out(comp);
    }
}

unsafe fn text_left(gfx: &Gfx, dc: &ID2D1DeviceContext, t: &str, family: &str, size: f32, r: D2D_RECT_F, alpha: f32) {
    let Some(f) = gfx.text_format(family, size, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, false) else { return };
    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    if let Ok(sign) = gfx.dwrite.CreateEllipsisTrimmingSign(&f) {
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        let _ = f.SetTrimming(&trim, &sign);
    }
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }, None) {
        let w: Vec<u16> = t.encode_utf16().collect();
        dc.DrawText(&w, &f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }
}

unsafe fn text_right(gfx: &Gfx, dc: &ID2D1DeviceContext, t: &str, size: f32, r: D2D_RECT_F) {
    let Some(f) = gfx.text_format("Segoe UI Variable Text", size, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING, false) else { return };
    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.75 }, None) {
        let w: Vec<u16> = t.encode_utf16().collect();
        dc.DrawText(&w, &f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }
}
