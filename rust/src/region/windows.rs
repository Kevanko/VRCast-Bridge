//! Win32 layered popup. All handles are used on the thread that created them.
//! GetMessage sleeps between events. Repainting touches only dirty rectangles.

use super::{Drag, HIDE_DELAY, Input, Mode, Rect};
use anyhow::{Context, Result};
#[cfg(test)]
use anyhow::ensure;
use std::io;
use std::ptr::{null, null_mut};
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{BeginPaint, DC_BRUSH, EndPaint, FillRect, GetStockObject, HDC,
        InvalidateRect, PAINTSTRUCT, SetDCBrushColor},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE},
        WindowsAndMessaging::*,
    },
};

const KEY: u32 = 0xff00ff;
const CANCEL: u32 = WM_APP + 41;

struct Dpi(DPI_AWARENESS_CONTEXT);
impl Drop for Dpi {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { SetThreadDpiAwarenessContext(self.0); } }
    }
}

fn own_window(hwnd: HWND) -> bool {
    let mut pid = 0;
    !hwnd.is_null() && unsafe { GetWindowThreadProcessId(hwnd, &mut pid) } != 0 && pid == std::process::id()
}

struct Restore(HWND, SHOW_WINDOW_CMD);
impl Restore {
    fn hide() -> Option<Self> {
        // Only the active window of our own process can be hidden.
        unsafe {
            let hwnd = GetForegroundWindow();
            if !own_window(hwnd) || IsWindowVisible(hwnd) == 0 { return None; }
            let show = if IsZoomed(hwnd) != 0 { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL };
            (ShowWindowAsync(hwnd, SW_HIDE) != 0).then_some(Self(hwnd, show))
        }
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        if own_window(self.0) {
            unsafe {
                ShowWindowAsync(self.0, self.1);
                SetForegroundWindow(self.0);
            }
        }
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => 1,
        WM_KILLFOCUS | WM_CANCELMODE | WM_DISPLAYCHANGE | WM_CAPTURECHANGED | WM_CLOSE => {
            // These messages may be sent synchronously. End in the dispatcher
            // so that no callback borrows mutable state or tears down a window.
            unsafe { PostMessageW(hwnd, CANCEL, 0, 0); }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, message, w, l) },
    }
}

struct Surface {
    class: Vec<u16>,
    instance: HINSTANCE,
    hwnd: HWND,
    timer: usize,
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                if self.timer != 0 { KillTimer(self.hwnd, self.timer); }
                if GetCapture() == self.hwnd { ReleaseCapture(); }
                DestroyWindow(self.hwnd);
            }
            UnregisterClassW(self.class.as_ptr(), self.instance);
        }
    }
}

impl Surface {
    fn new(bounds: Rect, mode: Mode, input: Input) -> Result<Self> {
        let picking = mode.selecting();
        let interactive = picking && input == Input::User;
        let class: Vec<_> = format!("VRCastRegion-{}", uuid::Uuid::new_v4()).encode_utf16().chain([0]).collect();
        // SAFETY: class and instance are valid through UnregisterClass. No
        // pointer to Rust-owned window state is exposed to the callback.
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null() { return Err(io::Error::last_os_error().into()); }
            let record = WNDCLASSW {
                hInstance: instance, lpfnWndProc: Some(procedure), lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(null_mut(), if picking { IDC_CROSS } else { IDC_ARROW }),
                ..Default::default()
            };
            if RegisterClassW(&record) == 0 { return Err(io::Error::last_os_error().into()); }
            let mut surface = Self { class, instance, hwnd: null_mut(), timer: 0 };
            let mut style = WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TOPMOST;
            if !interactive { style |= WS_EX_TRANSPARENT | WS_EX_NOACTIVATE; }
            surface.hwnd = CreateWindowExW(style, surface.class.as_ptr(), null(), WS_POPUP,
                bounds.x, bounds.y, bounds.width, bounds.height, null_mut(), null_mut(), instance, null());
            let hwnd = surface.hwnd;
            if hwnd.is_null() { return Err(io::Error::last_os_error().into()); }
            let layered = if picking { SetLayeredWindowAttributes(hwnd, 0, 89, LWA_ALPHA) }
                else { SetLayeredWindowAttributes(hwnd, KEY, 240, LWA_ALPHA | LWA_COLORKEY) };
            if layered == 0 { return Err(io::Error::last_os_error().into()); }
            // Best effort, available on Windows 10 2004+. No screen capture.
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let flags = SWP_SHOWWINDOW | if interactive { 0 } else { SWP_NOACTIVATE };
            if SetWindowPos(hwnd, HWND_TOPMOST, bounds.x, bounds.y, bounds.width, bounds.height, flags) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            if interactive {
                SetForegroundWindow(hwnd);
                SetFocus(hwnd);
            }
            InvalidateRect(hwnd, null(), 0);
            surface.timer = SetTimer(hwnd, 1, 100, None);
            if surface.timer == 0 { return Err(io::Error::last_os_error().into()); }
            Ok(surface)
        }
    }

    fn invalidate(&self, selected: Option<Rect>, screen: Rect) {
        if let Some(area) = selected {
            let local = RECT { left: area.x - screen.x, top: area.y - screen.y,
                right: area.right() - screen.x, bottom: area.bottom() - screen.y };
            unsafe { InvalidateRect(self.hwnd, &local, 0); }
        }
    }

    fn paint(&self, bounds: Rect, mode: Mode, selection: Option<Rect>) {
        let mut ps = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(self.hwnd, &mut ps) };
        if !dc.is_null() {
            let client = bounds.local();
            if mode.selecting() {
                fill(dc, client, 0);
                if let Some(area) = selection {
                    let local = Rect { x: area.x - bounds.x, y: area.y - bounds.y, ..area };
                    // The launcher blended a 90/255 purple fill onto a black
                    // surface before the window's overall 35% opacity.
                    fill(dc, local, 0x5a2632);
                    for edge in local.frame(4) { fill(dc, edge, 0xff6b8f); }
                }
            } else {
                fill(dc, client, KEY);
                for shadow in client.frame(3) { fill(dc, shadow, 0x140c0a); }
                for edge in client.frame(2) { fill(dc, edge, 0xff8ba7); }
            }
        }
        unsafe { EndPaint(self.hwnd, &ps); }
    }

    #[cfg(test)]
    fn fixture(&self, input: Input) -> Result<()> {
        let post = |message, key, coords| -> Result<()> {
            ensure!(unsafe { PostMessageW(self.hwnd, message, key, coords) } != 0, "Cannot post overlay fixture.");
            Ok(())
        };
        match input {
            Input::Drag => {
                post(WM_LBUTTONDOWN, 1, (116 << 16) | 164)?;
                post(WM_MOUSEMOVE, 1, (20 << 16) | 20)?;
                post(WM_LBUTTONUP, 0, (20 << 16) | 20)?;
            }
            Input::Escape => post(WM_KEYDOWN, VK_ESCAPE as usize, 0)?,
            Input::AutoClose => post(CANCEL, 0, 0)?,
            Input::User => {}
        }
        Ok(())
    }
}

fn fill(dc: HDC, area: Rect, bgr: u32) {
    let rect = RECT { left: area.x, top: area.y, right: area.right(), bottom: area.bottom() };
    // DC_BRUSH is a shared stock object owned by GDI.
    unsafe {
        SetDCBrushColor(dc, bgr);
        FillRect(dc, &rect, GetStockObject(DC_BRUSH));
    }
}

pub(super) fn run(mode: Mode, stop: CancellationToken, input: Input) -> Result<Option<Rect>> {
    if stop.is_cancelled() { return Ok(None); }
    let _dpi = Dpi(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) });
    let screen = unsafe {
        Rect::new(GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN))
    }.context("Не удалось определить границы рабочего стола.")?;
    let _restore = if mode.selecting() && input == Input::User { Restore::hide() } else { None };
    if _restore.is_some() {
        std::thread::sleep(HIDE_DELAY);
        if stop.is_cancelled() { return Ok(None); }
    }
    let bounds = match mode {
        Mode::Select => screen,
        Mode::Outline(area) => area.clipped(screen).context("Источник за пределами рабочего стола.")?,
    };
    let surface = Surface::new(bounds, mode, input).context("Не удалось показать рамку захвата.")?;
    let start = Instant::now();
    let mut drag = Drag::default();
    #[cfg(test)]
    surface.fixture(input)?;
    let mut event = MSG::default();
    while !stop.is_cancelled() && start.elapsed() < mode.timeout() {
        let read = unsafe { GetMessageW(&mut event, surface.hwnd, 0, 0) };
        if read < 0 { return Err(io::Error::last_os_error().into()); }
        if read == 0 { break; }
        let x = bounds.x + (event.lParam as i16 as i32);
        let y = bounds.y + ((event.lParam >> 16) as i16 as i32);
        match event.message {
            CANCEL | WM_RBUTTONDOWN | WM_CLOSE => break,
            WM_KEYDOWN | WM_SYSKEYDOWN if event.wParam == VK_ESCAPE as usize => break,
            WM_LBUTTONDOWN if mode.selecting() => {
                drag.start(x, y);
                if input == Input::User { unsafe { SetCapture(surface.hwnd); } }
            }
            WM_MOUSEMOVE if mode.selecting() => {
                let old = drag.selection;
                if drag.update(x, y, bounds) {
                    surface.invalidate(old, bounds);
                    surface.invalidate(drag.selection, bounds);
                }
            }
            WM_LBUTTONUP if mode.selecting() && drag.origin.is_some() => return Ok(drag.end(x, y, bounds)),
            WM_PAINT => surface.paint(bounds, mode, drag.selection),
            WM_TIMER => {}
            _ => unsafe {
                TranslateMessage(&event);
                DispatchMessageW(&event);
            },
        }
    }
    Ok(None)
}
