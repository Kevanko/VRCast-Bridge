//! Linux uses one abstract Unix datagram socket per profile. No lock file or
//! polling loop survives a crash. Its sole message can focus the existing UI.
use super::{Close, Event, Live, close, notifier};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use gpui::{App, PromptButton, PromptLevel, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    io::ErrorKind,
    os::{linux::net::SocketAddrExt, unix::{ffi::OsStrExt, net::{SocketAddr, UnixDatagram}}},
    rc::Rc,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread, time::Duration,
};
use x11rb::{connection::Connection, protocol::xproto::ConnectionExt, rust_connection::RustConnection};

static EVENTS: Mutex<Option<(Sender<Event>, Receiver<Event>)>> = Mutex::new(None);

pub(super) struct Instance {
    address: SocketAddr,
    commands: Sender<Event>,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

fn wake(address: &SocketAddr) -> Result<()> {
    let peer = UnixDatagram::unbound()?;
    peer.set_nonblocking(true)?;
    if let Err(e) = peer.send_to_addr(b"stop", address) && e.kind() != ErrorKind::WouldBlock {
        return Err(e.into());
    }
    Ok(())
}

// EADDRINUSE need not mean another window is listening. Between fork and
// exec a child can briefly retain the close-on-exec socket of an exiting
// instance. Only an acknowledged focus request proves a live receiver.
fn focus(address: &SocketAddr) -> Result<bool> {
    let id = format!("vrcast-wake-{}", uuid::Uuid::new_v4().simple());
    let reply = SocketAddr::from_abstract_name(id.as_bytes())?;
    let peer = UnixDatagram::bind_addr(&reply)?;
    peer.set_write_timeout(Some(Duration::from_millis(100)))?;
    peer.set_read_timeout(Some(Duration::from_millis(250)))?;
    let gone = |error: &std::io::Error| matches!(error.kind(), ErrorKind::ConnectionRefused
        | ErrorKind::NotFound | ErrorKind::WouldBlock | ErrorKind::TimedOut);
    if let Err(error) = peer.send_to_addr(b"open", address) {
        return if gone(&error) { Ok(false) } else { Err(error.into()) };
    }
    let mut buffer = [0u8; 8];
    match peer.recv_from(&mut buffer) {
        Ok((2, from)) => Ok(&buffer[..2] == b"ok" && from.as_abstract_name() == address.as_abstract_name()),
        Ok(_) => Ok(false),
        Err(error) if gone(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if wake(&self.address).is_ok() && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn acquire(address: SocketAddr) -> Result<Option<(Instance, Receiver<Event>)>> {
    let socket = match UnixDatagram::bind_addr(&address) {
        Ok(socket) => socket,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            if focus(&address)? { return Ok(None); }
            match UnixDatagram::bind_addr(&address) {
                Ok(socket) => socket,
                Err(e) if e.kind() == ErrorKind::AddrInUse => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(e.into()),
    };
    socket.set_write_timeout(Some(Duration::from_millis(50)))?;
    let (events, rx) = async_channel::bounded(12);
    let commands = events.clone();
    let stopped = Arc::new(AtomicBool::new(false));
    let finished = stopped.clone();
    let worker = thread::Builder::new().name("vrcast-window".into()).spawn(move || {
        let mut bytes = [0u8; 8];
        while !finished.load(Ordering::Acquire) {
            match socket.recv_from(&mut bytes) {
                Ok((4, peer)) if &bytes[..4] == b"open" && !finished.load(Ordering::Acquire) => {
                    if events.try_send(Event::Show).is_ok()
                        && peer.as_abstract_name().is_some_and(|id| id.starts_with(b"vrcast-wake-")) {
                        let _ = socket.send_to_addr(b"ok", &peer);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    })?;
    Ok(Some((Instance { address, commands, stopped, worker:Some(worker) }, rx)))
}

pub(super) fn claim() -> Result<Option<Instance>> {
    let path = std::path::absolute(vrcast_bridge::library::default_data_dir())?;
    let id = Sha256::digest(path.as_os_str().as_bytes());
    let address = SocketAddr::from_abstract_name(format!("vrcast-bridge-{id:x}").as_bytes())?;
    let Some((owner, rx)) = acquire(address).context("Не удалось открыть канал окна.")?
        else { return Ok(None) };
    *EVENTS.lock().unwrap() = Some((owner.commands.clone(), rx));
    Ok(Some(owner))
}

struct State {
    live: Live,
    events: Sender<Event>,
    ready: Arc<AtomicBool>,
    modal: Cell<bool>,
    xid: Option<u32>,
    hidden: RefCell<Option<RustConnection>>,
}

pub(super) struct Tray {
    state: Rc<State>,
    _registration: gpui::Task<()>,
}

impl Tray {
    pub fn hidden(&self) -> bool { self.state.hidden.borrow().is_some() }
    pub fn open(&self, window: &Window) { self.state.open(window); }
    pub fn quit(&self, window: &mut Window, cx: &mut App) {
        if self.state.closing(window, cx, true) { cx.quit(); }
    }
}

pub(super) fn attach(w: &Window, cx: &mut App, live: Live) -> Option<(Tray, Receiver<Event>)> {
    let (events, rx) = EVENTS.lock().ok()?.take()?;
    let xid = match HasWindowHandle::window_handle(w).ok().map(|h| h.as_raw()) {
        Some(RawWindowHandle::Xcb(h)) => Some(h.window.get()),
        Some(RawWindowHandle::Xlib(h)) => u32::try_from(h.window).ok(),
        _ => None,
    };
    let ready = Arc::new(AtomicBool::new(false));
    let state = Rc::new(State {
        live:live.clone(), events:events.clone(), ready:ready.clone(),
        modal:Cell::new(false), xid, hidden:RefCell::new(None),
    });
    let weak = Rc::downgrade(&state);
    w.on_window_should_close(cx, move |window,cx| {
        weak.upgrade().is_none_or(|s| s.closing(window,cx,false))
    });
    let worker = cx.background_executor().spawn(async move {
        notifier::listen(live, events, ready, xid.unwrap_or_default()).await;
    });
    Some((Tray { state, _registration:worker }, rx))
}

impl State {
    fn hide(&self, window: &Window) {
        if self.hidden.borrow().is_some() { return; }
        if let Some(id) = self.xid && let Ok((conn, _)) = x11rb::connect(None)
            && conn.unmap_window(id).is_ok_and(|r| r.check().is_ok()) {
            *self.hidden.borrow_mut() = Some(conn);
            let _ = self.events.try_send(Event::Visibility);
        } else {
            // Wayland clients cannot map an arbitrary surface. Ask the
            // compositor to minimize it and retain an ordinary task switcher.
            window.minimize_window();
        }
    }

    fn open(&self, window: &Window) {
        if let Some(conn) = self.hidden.borrow_mut().take() && let Some(id) = self.xid {
            if let Ok(cookie) = conn.map_window(id) { let _ = cookie.check(); }
            let _ = conn.flush();
        }
        window.activate_window();
    }

    fn closing(self: &Rc<Self>, window: &mut Window, cx: &mut App, explicit: bool) -> bool {
        if self.modal.get() { return false; }
        match close(self.live.state(), self.ready.load(Ordering::Acquire), explicit, false) {
            Close::Hide => { self.hide(window); false }
            Close::Quit => true,
            Close::Confirm => {
                self.open(window);
                self.modal.set(true);
                let result = window.prompt(PromptLevel::Warning,
                    "Сейчас идёт эфир — если закрыть программу, у зрителей он прервётся.",
                    Some("Всё равно закрыть?"),
                    &[PromptButton::cancel("Отмена"), PromptButton::new("Закрыть")], cx);
                let weak = Rc::downgrade(self);
                cx.spawn(async move |cx| {
                    let quit = matches!(result.await, Ok(1));
                    if let Some(state) = weak.upgrade() {
                        state.modal.set(false);
                        if quit { cx.update(|app| app.quit()); }
                    }
                }).detach();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn duplicate_guest_instance_focuses_once_and_lock_is_released() -> Result<()> {
        let id = format!("vrcast-synthetic-{}", uuid::Uuid::new_v4());
        let addr = || SocketAddr::from_abstract_name(id.as_bytes()).unwrap();
        let (first, rx) = acquire(addr())?.unwrap();
        assert!(acquire(addr())?.is_none());
        let signal = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await??;
        assert!(matches!(signal, Event::Show));
        drop(first);
        assert!(acquire(addr())?.is_some());
        Ok(())
    }

    #[test]
    fn a_briefly_inherited_descriptor_is_not_a_second_window() -> Result<()> {
        let id = format!("vrcast-transient-{}", uuid::Uuid::new_v4());
        let addr = || SocketAddr::from_abstract_name(id.as_bytes()).unwrap();
        let inherited = UnixDatagram::bind_addr(&addr())?;
        let retiring = thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(inherited);
        });
        let owner = acquire(addr())?;
        retiring.join().unwrap();
        assert!(owner.is_some(), "unanswered focus request prevented startup");
        Ok(())
    }
}
