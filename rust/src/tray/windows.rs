//! Windows delivers tray and second-launch messages to the GPUI HWND on its
//! existing UI thread. Re-entrant native menus never borrow a GPUI entity.
use super::{Close, Event, Live, close};
use anyhow::{Context, Result, ensure};
use async_channel::{Receiver, Sender};
use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell}, collections::BTreeMap, io, mem::size_of,
    ptr::{null, null_mut}, rc::{Rc, Weak},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT,
        POINT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM},
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
    UI::{Shell::{DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW},
        WindowsAndMessaging::*},
};

const MUTEX: &str = r"Local\VRCastBridge.Desktop";
const SHOW: &str = "VRCastBridge.ShowWindow";
const NAME: &str = "VRCast Bridge";
const ICON_ID: u32 = 1;
const SUBCLASS: usize = 0x5652_4342;
const OPEN: i32 = 1;
const STOP: i32 = 2;
const EXIT: i32 = 3;

fn wide(text: &str) -> Vec<u16> { text.encode_utf16().chain([0]).collect() }

fn message(name: &str) -> u32 {
    // SAFETY: the string is NUL terminated and remains live for this call.
    unsafe { RegisterWindowMessageW(wide(name).as_ptr()) }
}

pub(super) struct Instance(HANDLE);

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the non-Send guard owns the mutex on this thread.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

fn acquire(name: &str) -> Result<Option<Instance>> {
    // SAFETY: no handle inheritance, and this name is a NUL-terminated
    // constant or a fresh test name. GetLastError must immediately follow.
    let name = wide(name);
    let handle = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    let code = unsafe { GetLastError() };
    if handle.is_null() { return Err(io::Error::from_raw_os_error(code as i32).into()); }
    if code == ERROR_ALREADY_EXISTS {
        // SAFETY: an existing mutex is not initially owned by the caller.
        let result = unsafe { WaitForSingleObject(handle, 0) };
        if !matches!(result, WAIT_OBJECT_0 | WAIT_ABANDONED) {
            unsafe { CloseHandle(handle); }
            return Ok(None);
        }
    }
    Ok(Some(Instance(handle)))
}

pub(super) fn claim() -> Result<Option<Instance>> {
    let owner = acquire(MUTEX).context("Не удалось проверить запущенный экземпляр.")?;
    if owner.is_none() {
        let request = message(SHOW);
        ensure!(request != 0, "Не удалось связаться с открытым окном.");
        // SAFETY: send the same payload-free registered message as 0.62.x.
        // Foreground permission is limited to the matching window's process.
        unsafe {
            let hwnd = FindWindowW(null(), wide(NAME).as_ptr());
            if !hwnd.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, &mut pid);
                if pid != 0 { AllowSetForegroundWindow(pid); }
            }
            PostMessageW(HWND_BROADCAST, request, 0, 0);
        }
    }
    Ok(owner)
}

fn icon_frame(ico: &[u8], side: u32) -> Option<&[u8]> {
    if ico.get(..4)? != [0, 0, 1, 0] { return None; }
    let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
    let at = 6 + 16 * count;
    ico.get(6..at)?.chunks_exact(16).filter_map(|row| {
        let width = if row[0] == 0 { 256 } else { u32::from(row[0]) };
        let length = u32::from_le_bytes(row[8..12].try_into().ok()?) as usize;
        let begin = u32::from_le_bytes(row[12..16].try_into().ok()?) as usize;
        if begin < at || length == 0 { return None; }
        let bytes = ico.get(begin..begin.checked_add(length)?)?;
        Some(((width.abs_diff(side), width < side), bytes))
    }).min_by_key(|(score, _)| *score).map(|(_, data)| data)
}

const ICO: &[u8] = include_bytes!("../../../launcher/assets/vrcast-icon.ico");

struct Icon(HICON);
impl Icon {
    fn load() -> Option<Self> {
        // SAFETY: icon_frame returns an in-bounds image from the embedded
        // project .ico. Without LR_SHARED we own the returned icon.
        unsafe {
            let side = GetSystemMetrics(SM_CXSMICON).clamp(16, 256);
            let bytes = icon_frame(ICO, side as u32)?;
            let handle = CreateIconFromResourceEx(bytes.as_ptr(), bytes.len() as u32,
                1, 0x0003_0000, side, side, 0);
            (!handle.is_null()).then_some(Self(handle))
        }
    }
}
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: a private icon is released once after NIM_DELETE.
        unsafe { DestroyIcon(self.0); }
    }
}

struct State {
    hwnd: HWND,
    live: Live,
    events: Sender<Event>,
    icon: Option<Icon>,
    show: u32,
    explorer: u32,
    notify: u32,
    attached: Cell<bool>,
    present: Cell<bool>,
    hidden: Cell<bool>,
    hinted: Cell<bool>,
    closing: Cell<bool>,
    modal: Cell<bool>,
}

// The registry is UI-thread local and only contains weak references. A
// nested window message may destroy its window without dangling a pointer.
thread_local! {
    static REGISTRY: RefCell<BTreeMap<usize, Weak<State>>> = const { RefCell::new(BTreeMap::new()) };
}

pub(super) struct Tray(Rc<State>);

impl Tray {
    pub fn hidden(&self) -> bool { self.0.hidden.get() }
    #[cfg(feature="qa")]
    pub(super) fn icon_present(&self)->bool{self.0.present.get()}
}

impl Drop for Tray {
    fn drop(&mut self) { self.0.detach(); }
}

pub(super) fn attach(window: &Window, live: Live) -> Option<(Tray, Receiver<Event>)> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else { return None };
    attach_hwnd(handle.hwnd.get() as HWND, live, Icon::load())
}

fn attach_hwnd(hwnd: HWND, live: Live, icon: Option<Icon>) -> Option<(Tray, Receiver<Event>)> {
    let (events, rx) = async_channel::bounded(12);
    let state = Rc::new(State {
        hwnd, live, events, icon,
        show:message(SHOW), explorer:message("TaskbarCreated"),
        notify:message("VRCastBridge.Native.NotifyIcon"),
        attached:Cell::new(false), present:Cell::new(false), hidden:Cell::new(false),
        hinted:Cell::new(false), closing:Cell::new(false), modal:Cell::new(false),
    });
    // SAFETY: this is the GPUI window's current owner thread. No application
    // pointers or Rust references are stored in native subclass data.
    if unsafe { SetWindowSubclass(hwnd, Some(procedure), SUBCLASS, 0) } == 0 { return None; }
    state.attached.set(true);
    REGISTRY.with(|map| { map.borrow_mut().insert(hwnd as usize, Rc::downgrade(&state)); });
    state.install_icon();
    Some((Tray(state), rx))
}

fn fill<const N: usize>(target: &mut [u16; N], text: &str) {
    for (out, c) in target.iter_mut().take(N-1).zip(text.encode_utf16()) { *out = c; }
}

impl State {
    fn icon_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize:size_of::<NOTIFYICONDATAW>() as u32, hWnd:self.hwnd, uID:ICON_ID,
            uFlags:NIF_ICON | NIF_MESSAGE | NIF_TIP, uCallbackMessage:self.notify,
            hIcon:self.icon.as_ref().map_or(null_mut(), |icon| icon.0),
            ..Default::default()
        };
        fill(&mut data.szTip, NAME);
        data
    }

    fn install_icon(&self) {
        if self.icon.is_none() || self.notify == 0 || !self.attached.get() { return; }
        // SAFETY: fully initialized notification data and live private icon.
        self.present.set(unsafe { Shell_NotifyIconW(NIM_ADD, &self.icon_data()) } != 0);
        if !self.present.get() && self.hidden.get() { self.open(); }
    }

    fn remove_icon(&self) {
        if self.present.replace(false) {
            // SAFETY: icon registration belongs to this HWND and uID.
            unsafe { Shell_NotifyIconW(NIM_DELETE, &self.icon_data()); }
        }
    }

    fn detach(&self) {
        if !self.attached.replace(false) { return; }
        self.remove_icon();
        // SAFETY: removal uses exactly the callback and ID used at attach.
        unsafe { RemoveWindowSubclass(self.hwnd, Some(procedure), SUBCLASS); }
        let _ = REGISTRY.try_with(|map| { map.borrow_mut().remove(&(self.hwnd as usize)); });
        self.events.close();
    }

    fn open(&self) {
        if self.closing.get() || !self.attached.get() { return; }
        self.hidden.set(false);
        // SAFETY: this HWND is still attached on the calling thread.
        unsafe {
            let mode = if IsIconic(self.hwnd) != 0 { SW_RESTORE } else { SW_SHOW };
            ShowWindow(self.hwnd, mode);
            SetForegroundWindow(self.hwnd);
        }
        let _ = self.events.force_send(Event::Show);
    }

    fn hide(&self) {
        self.hidden.set(true);
        // SAFETY: synchronous native visibility change on the HWND owner.
        unsafe { ShowWindow(self.hwnd, SW_HIDE); }
        let _ = self.events.force_send(Event::Visibility);
        if !self.hinted.replace(true) && self.present.get() {
            let mut balloon = self.icon_data();
            balloon.uFlags = NIF_INFO;
            balloon.Anonymous.uTimeout = 4000;
            fill(&mut balloon.szInfoTitle, "VRCast Bridge работает в трее");
            fill(&mut balloon.szInfo, "Эфир продолжается. Открыть окно — двойной щелчок по значку.");
            // SAFETY: NUL-terminated UTF-16 strings in fixed Win32 arrays.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &balloon); }
        }
    }

    fn close(&self, explicit: bool, session: bool) {
        if self.closing.get() || (!session && self.modal.get()) { return; }
        let mut present = self.present.get();
        if present && !explicit && !session {
            // Explorer may have disappeared while its restart notification is
            // queued. Never leave a hidden window with no way to restore it.
            present = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.icon_data()) } != 0;
            if !present { self.present.set(false); }
        }
        match close(self.live.state(), present, explicit, session) {
            Close::Hide => return self.hide(),
            Close::Confirm => {
                self.modal.set(true);
                let text = wide("Сейчас идёт эфир — если закрыть программу, у зрителей он прервётся.\r\n\r\nВсё равно закрыть?");
                let owner = if self.hidden.get() { null_mut() } else { self.hwnd };
                // SAFETY: owner is either live or null, and both strings
                // remain live through the modal call.
                let answer = unsafe { MessageBoxW(owner, text.as_ptr(), wide(NAME).as_ptr(),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND) };
                self.modal.set(false);
                if answer != IDYES || !self.attached.get() { return; }
            }
            Close::Quit => {}
        }
        self.closing.set(true);
        self.remove_icon();
        let _ = self.events.force_send(Event::Quit);
    }

    fn menu(&self) {
        if self.closing.get() || self.modal.replace(true) { return; }
        let running = self.live.state().is_some_and(|p| p.running);
        let mut mouse = POINT::default();
        // SAFETY: the local popup is created, displayed and destroyed on the
        // owner thread. TPM_RETURNCMD avoids accepting a synthetic WM_COMMAND.
        let selected = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() { self.modal.set(false); return; }
            AppendMenuW(menu, MF_STRING, OPEN as _, wide("Открыть").as_ptr());
            SetMenuDefaultItem(menu, OPEN as _, 0);
            AppendMenuW(menu, MF_STRING | if running { 0 } else { MF_GRAYED }, STOP as _,
                wide("Остановить эфир").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, EXIT as _, wide("Выйти").as_ptr());
            GetCursorPos(&mut mouse);
            SetForegroundWindow(self.hwnd);
            let action = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                mouse.x, mouse.y, 0, self.hwnd, null());
            DestroyMenu(menu);
            if self.attached.get() { PostMessageW(self.hwnd, WM_NULL, 0, 0); }
            action
        };
        self.modal.set(false);
        if !self.attached.get() || self.closing.get() { return; }
        match selected {
            OPEN => self.open(),
            STOP if running && self.live.state().is_some_and(|p| p.running) => {
                let _ = self.events.try_send(Event::Stop);
            }
            EXIT => self.close(true, false),
            _ => {}
        }
    }

    fn dispatch(&self, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_NCDESTROY => { self.detach(); return None; }
            WM_ENDSESSION if w != 0 => { self.close(true, true); return None; }
            WM_QUERYENDSESSION => return Some(1),
            WM_CLOSE => self.close(false, false),
            id if id != 0 && id == self.explorer => self.install_icon(),
            id if id != 0 && id == self.show => self.open(),
            id if id != 0 && id == self.notify && w == ICON_ID as usize => {
                match l as u32 {
                    WM_LBUTTONDBLCLK => self.open(),
                    WM_RBUTTONUP | WM_CONTEXTMENU => self.menu(),
                    _ => {}
                }
            }
            _ => return None,
        }
        Some(0)
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    // Never let an unwind cross the FFI boundary. Release the registry borrow
    // before native calls capable of synchronously dispatching other messages.
    let result = std::panic::catch_unwind(|| {
        let window = REGISTRY.try_with(|map| map.borrow().get(&(hwnd as usize)).and_then(Weak::upgrade))
            .ok().flatten()?;
        window.dispatch(msg, w, l)
    });
    if let Ok(Some(out)) = result { return out; }
    // SAFETY: forward the untouched message to GPUI's original procedure.
    unsafe { DefSubclassProc(hwnd, msg, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_is_decodable_for_common_dpi_settings() {
        for size in [16, 20, 24, 32, 48, 64] {
            assert!(icon_frame(ICO, size).is_some_and(|b| b.len() > 40));
        }
        assert!(icon_frame(&ICO[..5], 16).is_none());
        assert!(Icon::load().is_some());
    }

    #[test]
    fn independent_guest_mutex_detects_second_instance_and_releases() -> Result<()> {
        let name = format!(r"Local\VRCast.Synthetic.{}", uuid::Uuid::new_v4().simple());
        let first = acquire(&name)?.unwrap();
        let second = name.clone();
        let duplicate = std::thread::spawn(move || acquire(&second).unwrap().is_none()).join().unwrap();
        assert!(duplicate);
        drop(first);
        assert!(acquire(&name)?.is_some());
        Ok(())
    }

    #[test]
    fn disposable_guest_hwnd_receives_visibility_close_and_native_destruction_once() {
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
            || std::env::var("VRCAST_OFFLINE").as_deref() != Ok("1") { return; }
        // SAFETY: this test creates one private off-screen HWND owned by its
        // test thread, and never registers a tray icon, posts a broadcast,
        // prompts the desktop, or opens a real application profile.
        unsafe {
            let hwnd = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, wide("STATIC").as_ptr(),
                null(), WS_POPUP, -30000, -30000, 1, 1, null_mut(), null_mut(), null_mut(), null());
            assert!(!hwnd.is_null());
            let (tray, rx) = attach_hwnd(hwnd, Live::default(), None).unwrap();
            tray.0.hide();
            assert!(tray.hidden());
            assert!(matches!(rx.try_recv(), Ok(Event::Visibility)));
            SendMessageW(hwnd, tray.0.show, 0, 0);
            assert!(!tray.hidden());
            assert!(matches!(rx.try_recv(), Ok(Event::Show)));
            SendMessageW(hwnd, WM_CLOSE, 0, 0);
            SendMessageW(hwnd, WM_CLOSE, 0, 0);
            assert!(matches!(rx.try_recv(), Ok(Event::Quit)));
            assert!(rx.try_recv().is_err());
            assert_ne!(DestroyWindow(hwnd), 0);
            assert!(!tray.0.attached.get());
            assert!(rx.is_closed());
            REGISTRY.with(|map| assert!(!map.borrow().contains_key(&(hwnd as usize))));
        }
    }
}
