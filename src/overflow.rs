//! The tray "^" popup: icons not promoted to the taskbar, in a small glass grid.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;

use crate::bar::{tray_click, with_tray_icons, TrayButton};
use crate::gfx::Gfx;
use crate::popup::Popup;

const CELL: f32 = 40.0;
const PAD: f32 = 8.0;
const MAX_COLS: usize = 6;

pub struct Overflow {
    pub popup: Popup,
    icons: Vec<usize>,
    hover: Option<usize>,
}

/// Popup rectangle for `n` icons, above `anchor` (center of the "^" button on the bar).
pub fn rect_for(anchor: POINT, n: usize, s: f32) -> RECT {
    let cols = n.clamp(1, MAX_COLS);
    let rows = n.div_ceil(cols).max(1);
    let w = ((cols as f32 * CELL + 2.0 * PAD) * s).round() as i32;
    let h = ((rows as f32 * CELL + 2.0 * PAD) * s).round() as i32;
    let left = anchor.x - w / 2;
    // Opened from the menu bar (upper half of the screen): hang below it instead.
    let below = unsafe {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() && anchor.y < (mi.rcMonitor.top + mi.rcMonitor.bottom) / 2
    };
    if below {
        let top = anchor.y + (6.0 * s) as i32;
        return RECT { left, top, right: left + w, bottom: top + h };
    }
    let bottom = anchor.y - (32.0 * s) as i32;
    RECT { left, top: bottom - h, right: left + w, bottom }
}

impl Overflow {
    pub fn new(popup: Popup, icons: Vec<usize>) -> Self {
        Self { popup, icons, hover: None }
    }

    fn cell_rect(&self, k: usize) -> D2D_RECT_F {
        let s = self.popup.s;
        let cols = self.icons.len().clamp(1, MAX_COLS);
        let (row, col) = (k / cols, k % cols);
        let left = (PAD + col as f32 * CELL) * s;
        let top = (PAD + row as f32 * CELL) * s;
        D2D_RECT_F { left, top, right: left + CELL * s, bottom: top + CELL * s }
    }

    fn at(&self, x: f32, y: f32) -> Option<usize> {
        (0..self.icons.len()).find(|&k| {
            let r = self.cell_rect(k);
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        let h = self.at(x, y);
        let changed = h != self.hover;
        self.hover = h;
        changed
    }

    /// Forward the click to the icon's app. Returns true (close the popup).
    pub fn on_click(&self, x: f32, y: f32, right: bool, screen: POINT) -> bool {
        if let Some(k) = self.at(x, y) {
            let button = if right { TrayButton::Right } else { TrayButton::Left };
            // The popup is already the foreground window.
            tray_click(windows::Win32::Foundation::HWND::default(), self.icons[k], button, screen);
            return true;
        }
        false
    }

    pub fn draw(&self, gfx: &Gfx) {
        let s = self.popup.s;
        let hover = self.hover;
        let cells: Vec<(D2D_RECT_F, usize)> = (0..self.icons.len()).map(|k| (self.cell_rect(k), self.icons[k])).collect();
        let _ = with_tray_icons(|icons| {
            self.popup.redraw(|dc| unsafe {
                for (k, (r, idx)) in cells.iter().enumerate() {
                    if hover == Some(k) {
                        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.25 }, None) {
                            let rr = D2D_RECT_F { left: r.left + 3.0 * s, top: r.top + 3.0 * s, right: r.right - 3.0 * s, bottom: r.bottom - 3.0 * s };
                            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rr, radiusX: 8.0 * s, radiusY: 8.0 * s }, &b);
                        }
                    }
                    let Some(icon) = icons.get(*idx) else { continue };
                    if let Ok(bmp) = gfx.icon_bitmap(dc, icon.icon) {
                        let size = 20.0 * s;
                        let x = r.left + (r.right - r.left - size) / 2.0;
                        let y = r.top + (r.bottom - r.top - size) / 2.0;
                        let dst = D2D_RECT_F { left: x, top: y, right: x + size, bottom: y + size };
                        dc.DrawBitmap(&bmp, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    }
                }
            })
        });
    }
}
