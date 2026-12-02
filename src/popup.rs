//! A glass popup window (start menu, tray overflow). Content is one D2D-drawn surface on top
//! of the shared `Glass` material; input is routed to the app, which forwards it to the
//! popup's owner (see `app::popup_event`).

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::comp::{self, v2, Comp, Glass, Look};

const CLASS: PCWSTR = w!("MyDock.Popup");
/// Menus (see `menu`): never activated, input read by the menu's own loop.
const MENU_CLASS: PCWSTR = w!("MyDock.Menu");

pub struct Popup {
    pub hwnd: HWND,
    pub w: f32,
    pub h: f32,
    pub s: f32,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    glass: Glass,
    surface: CompositionDrawingSurface,
    content: SpriteVisual,
}

pub fn register(hinstance: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let wc = WNDCLASSW { lpfnWndProc: Some(menu_wndproc), lpszClassName: MENU_CLASS, ..wc };
        RegisterClassW(&wc);
    }
}

impl Popup {
    /// Create and show (activated) at `rect` (screen pixels).
    pub fn new(comp: &Comp, hinstance: HINSTANCE, rect: RECT, s: f32, look: Look, radius: f32) -> Result<Self> {
        Self::create(comp, hinstance, rect, s, look, radius, false)
    }

    /// A menu's popup: shown without taking the focus and without the entrance animation
    /// (the menu runs its own, see `root_visual`).
    pub fn new_menu(comp: &Comp, hinstance: HINSTANCE, rect: RECT, s: f32, look: Look, radius: f32) -> Result<Self> {
        Self::create(comp, hinstance, rect, s, look, radius, true)
    }

    /// The popup's root visual (for animations).
    pub fn root_visual(&self) -> Option<Visual> {
        self.root.cast().ok()
    }

    fn create(comp: &Comp, hinstance: HINSTANCE, rect: RECT, s: f32, look: Look, radius: f32, menu: bool) -> Result<Self> {
        let (w, h) = ((rect.right - rect.left) as f32, (rect.bottom - rect.top) as f32);
        unsafe {
            let ex = if menu { WS_EX_NOACTIVATE } else { WINDOW_EX_STYLE(0) };
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP | ex,
                if menu { MENU_CLASS } else { CLASS },
                w!("MyDock"),
                WS_POPUP,
                rect.left,
                rect.top,
                w as i32,
                h as i32,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;
            comp::enable_host_backdrop(hwnd);
            let c = &comp.compositor;
            let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
            let root = c.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let glass = Glass::new(comp, look, w, h, radius * s, s, false)?;
            // Over a bright page (white website, light app) white text would vanish: darken
            // the glass by how bright the area is (sampled before the popup covers it).
            // Menus are read in a glance: always a little darker, so what's behind (widgets,
            // windows) doesn't show through the text.
            let floor = if menu { 0.3 } else { 0.0 };
            let _ = glass.set_dim(comp::dim_for(comp::screen_luminance(rect)).max(floor));
            root.Children()?.InsertAtTop(&glass.root)?;

            let surface = comp.surface(w, h)?;
            let content = comp.sprite_with_surface(&surface)?;
            content.SetSize(v2(w, h))?;
            glass.root.Children()?.InsertAtTop(&content)?;

            if menu {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            } else {
                let _ = comp.animate_in(&root.cast()?, w, h, s);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
            Ok(Self { hwnd, w, h, s, _target: target, root, glass, surface, content })
        }
    }

    /// Start the exit fade; the caller drops the popup ~140 ms later.
    pub fn fade_out(&self, comp: &Comp) {
        if let Ok(v) = self.root.cast() {
            let _ = comp.animate_out(&v);
        }
        unsafe {
            // Stop taking input while fading.
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(self.hwnd, false);
        }
    }

    /// Add a visual above the popup's drawn content (inside the glass).
    pub fn add(&self, v: &Visual) -> Result<()> {
        self.glass.root.Children()?.InsertAtTop(v)
    }

    /// Change the height (the top edge stays put).
    pub fn resize(&mut self, comp: &Comp, h: f32) -> Result<()> {
        let h = h.round().max(1.0);
        if (h - self.h).abs() < 0.5 {
            return Ok(());
        }
        self.h = h;
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND::default(), 0, 0, self.w as i32, h as i32, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.glass.set_size(comp, self.w, h)?;
        self.surface = comp.surface(self.w, h)?;
        let brush = comp.compositor.CreateSurfaceBrushWithSurface(&self.surface)?;
        brush.SetStretch(CompositionStretch::None)?;
        self.content.SetBrush(&brush)?;
        self.content.SetSize(v2(self.w, h))
    }

    /// Move and resize in place (screen pixels), keeping the window: no flash, no new
    /// entrance animation. Redraw afterwards.
    pub fn set_bounds(&mut self, comp: &Comp, rect: RECT) -> Result<()> {
        let (w, h) = (((rect.right - rect.left) as f32).max(1.0), ((rect.bottom - rect.top) as f32).max(1.0));
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND::default(), rect.left, rect.top, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if (w - self.w).abs() < 0.5 && (h - self.h).abs() < 0.5 {
            return Ok(());
        }
        self.w = w;
        self.h = h;
        self.glass.set_size(comp, w, h)?;
        self.surface = comp.surface(w, h)?;
        let brush = comp.compositor.CreateSurfaceBrushWithSurface(&self.surface)?;
        brush.SetStretch(CompositionStretch::None)?;
        self.content.SetBrush(&brush)?;
        self.content.SetSize(v2(w, h))
    }

    pub fn redraw(&self, f: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
        comp::draw(&self.surface, f)
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = crate::shellmenu::forward(msg, wp, lp) {
        return r;
    }
    match msg {
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(hwnd, None);
            LRESULT(0)
        }
        _ => crate::app::popup_event(hwnd, msg, wp, lp).unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp)),
    }
}

unsafe extern "system" fn menu_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(hwnd, None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
