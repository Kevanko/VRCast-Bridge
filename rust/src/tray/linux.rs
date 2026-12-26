//! Linux uses one abstract Unix datagram socket per profile. No lock file or
//! polling loop survives a crash. Its sole message can focus the existing UI.
use super::Event;
use anyhow::{Context, Result};
use async_channel::Receiver;
use sha2::{Digest, Sha256};
use std::{
    io::ErrorKind,
    os::{linux::net::SocketAddrExt, unix::{ffi::OsStrExt, net::{SocketAddr, UnixDatagram}}},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread,
};

static EVENTS: Mutex<Option<Receiver<Event>>> = Mutex::new(None);

pub(super) fn receiver() -> Option<Receiver<Event>> {
    EVENTS.lock().unwrap().take()
}

pub(super) struct Instance {
    address: SocketAddr,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

fn wake(address: &SocketAddr) -> Result<()> {
    let peer = UnixDatagram::unbound()?;
    peer.set_nonblocking(true)?;
    if let Err(e) = peer.send_to_addr(b"open", address) && e.kind() != ErrorKind::WouldBlock {
        return Err(e.into());
    }
    Ok(())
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
            wake(&address)?;
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let (events, rx) = async_channel::bounded(1);
    let stopped = Arc::new(AtomicBool::new(false));
    let finished = stopped.clone();
    let worker = thread::Builder::new().name("vrcast-window".into()).spawn(move || {
        let mut bytes = [0u8; 8];
        while !finished.load(Ordering::Acquire) {
            match socket.recv(&mut bytes) {
                Ok(4) if &bytes[..4] == b"open" => { let _ = events.try_send(Event::Show); }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    })?;
    Ok(Some((Instance { address, stopped, worker:Some(worker) }, rx)))
}

pub(super) fn claim() -> Result<Option<Instance>> {
    let path = std::path::absolute(vrcast_bridge::library::default_data_dir())?;
    let id = Sha256::digest(path.as_os_str().as_bytes());
    let address = SocketAddr::from_abstract_name(format!("vrcast-bridge-{id:x}").as_bytes())?;
    let Some((owner, rx)) = acquire(address).context("Не удалось открыть канал окна.")?
        else { return Ok(None) };
    *EVENTS.lock().unwrap() = Some(rx);
    Ok(Some(owner))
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
}
