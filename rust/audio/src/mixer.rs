//! The mixer and its COM references live on a dedicated thread, independent
//! of real-time packet handling. Session snapshots are taken only on a hot
//! control change or once per second while a process is being captured.

use crate::control::{Controls, Local};
use crate::journal::{Endpoint, Identity, Journal, Volume, silent_name};
use crate::policy::{Policy, device_path};
use crate::wasapi::{self, Apartment};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume,
};
use windows::Win32::System::{
    Com::CLSCTX_ALL,
    Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
};
use windows::core::{Interface, PWSTR};

fn data_dir() -> PathBuf {
    if let Some(dir) = env::var_os("VRCAST_DATA_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("VRCastBridge")
}

fn application(pid: u32) -> Result<String> {
    ensure!(pid != 0, "No target process.");
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
    let mut name = vec![0u16; 32_768];
    let mut length = name.len() as u32;
    let result = unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut length) };
    unsafe { let _ = CloseHandle(handle); }
    result?;
    ensure!(length > 0 && length as usize <= name.len(), "Invalid application name.");
    Ok(String::from_utf16(&name[..length as usize])?.to_lowercase())
}

#[derive(Clone)]
struct Session {
    pid: u32,
    output: String,
    identity: Identity,
    volume: ISimpleAudioVolume,
    policy: Option<Rc<Policy>>,
}

impl Endpoint for Session {
    fn identity(&self) -> &Identity { &self.identity }

    fn volume(&self) -> Result<Volume> {
        unsafe {
            Ok(Volume { level: self.volume.GetMasterVolume()?, muted: self.volume.GetMute()?.as_bool() })
        }
    }

    fn set_level(&self, value: f32) -> Result<()> {
        ensure!(value.is_finite() && (0.0..=1.0).contains(&value), "Invalid volume.");
        unsafe { self.volume.SetMasterVolume(value, std::ptr::null())?; }
        Ok(())
    }

    fn set_mute(&self, value: bool) -> Result<()> {
        unsafe { self.volume.SetMute(value, std::ptr::null())?; }
        Ok(())
    }

    fn route(&self, role: usize) -> Result<String> {
        self.policy.as_ref().context("Application routing unavailable.")?.read(self.pid, role)
    }

    fn set_route(&self, role: usize, target: &str) -> Result<()> {
        // A stale PID could be recycled after the application exited.
        ensure!(application(self.pid)? == self.identity.app, "Audio application has changed.");
        self.policy.as_ref().context("Application routing unavailable.")?.set(self.pid, role, target)
    }
}

struct Devices {
    devices: IMMDeviceEnumerator,
    policy: Option<Rc<Policy>>,
    // The session instance disambiguates PIDs reused after a process exits.
    identities: HashMap<(u32, String), String>,
}

impl Devices {
    fn new() -> Result<Self> {
        Ok(Self {
            devices: wasapi::enumerator()?,
            policy: Policy::get().map(Rc::new),
            identities: HashMap::new(),
        })
    }

    fn session(&mut self, control: IAudioSessionControl2, output: &str) -> Result<Session> {
        let pid = unsafe { control.GetProcessId()? };
        ensure!(pid != 0, "System audio session.");
        let instance = unsafe { wasapi::owned_string(control.GetSessionInstanceIdentifier()?)? };
        let session = unsafe { wasapi::owned_string(control.GetSessionIdentifier()?)? };
        let key = (pid, instance.clone());
        let app = if let Some(known) = self.identities.get(&key) { known.clone() } else {
            let name = application(pid)?;
            if self.identities.len() >= 512 { self.identities.clear(); }
            self.identities.insert(key, name.clone());
            name
        };
        Ok(Session { pid, output: output.to_owned(), identity: Identity { app, session, instance },
            volume: control.cast()?, policy: self.policy.clone() })
    }

    fn sessions_on(&mut self, device: &IMMDevice) -> Result<Vec<Session>> {
        let output = device_path(&wasapi::device_id(device)?);
        let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let list = unsafe { manager.GetSessionEnumerator()? };
        let count = unsafe { list.GetCount()? };
        let mut result = Vec::new();
        for index in 0..count {
            let Ok(control) = (unsafe { list.GetSession(index) }).and_then(|s| s.cast::<IAudioSessionControl2>()) else {
                continue;
            };
            if let Ok(session) = self.session(control, &output) { result.push(session); }
        }
        Ok(result)
    }

    fn sessions(&mut self) -> Result<Vec<Session>> {
        let mut result = Vec::new();
        for device in wasapi::outputs(&self.devices)? {
            if let Ok(sessions) = self.sessions_on(&device) { result.extend(sessions); }
        }
        Ok(result)
    }

    fn routes(&self, preferred: Option<&str>) -> (Option<String>, BTreeSet<String>) {
        let Ok(main) = wasapi::default_device(&self.devices).and_then(|d| wasapi::device_id(&d)) else {
            return (None, BTreeSet::new());
        };
        let mut selected = None;
        let mut silent = BTreeSet::new();
        let mut fallback = None;
        for device in wasapi::outputs(&self.devices).unwrap_or_default() {
            let Ok(id) = wasapi::device_id(&device) else { continue };
            if id == main { continue; }
            let target = device_path(&id);
            if Some(id.as_str()) == preferred {
                selected = Some(target.clone());
            }
            if wasapi::friendly_name(&device).is_ok_and(|s| silent_name(&s)) {
                if fallback.is_none() { fallback = Some(target.clone()); }
                silent.insert(target);
            }
        }
        (selected.or(fallback), silent)
    }
}

pub fn session_volume(pid: u32) -> Result<()> {
    let _apartment = Apartment::init()?;
    let mut devices = Devices::new()?;
    let output = wasapi::default_device(&devices.devices)?;
    for session in devices.sessions_on(&output)?.iter().filter(|s| s.pid == pid) {
        let v = session.volume()?;
        println!("volume={:.3} mute={}", v.level, if v.muted { "True" } else { "False" });
    }
    Ok(())
}

pub fn recover_pending() -> Result<()> {
    let data = data_dir();
    if !data.join("audio-restore.json").exists() && !data.join("routed-apps.txt").exists() {
        return Ok(());
    }
    let mut state = Journal::open(&data)?;
    let _apartment = Apartment::init()?;
    let mut devices = Devices::new()?;
    let (_, silent) = devices.routes(None);
    let all = devices.sessions()?;
    state.recover(&all);
    state.recover_legacy(&all, &silent)
}

struct SessionControl {
    app: String,
    devices: Devices,
    journal: Journal,
    controlled: BTreeMap<String, Session>,
    silent: Option<String>,
    preferred: Option<String>,
    watcher: Option<wasapi::DefaultWatcher>,
    route_failed: bool,
    controls: Arc<Controls>,
}

impl SessionControl {
    fn attach(pid: u32, preferred: Option<&str>, controls: Arc<Controls>) -> Result<Self> {
        let app = application(pid)?;
        let data = data_dir();
        // Give a previous encoder a short window to finish restoring its fader.
        let mut attempts = 0;
        let mut journal = loop {
            match Journal::open(&data) {
                Ok(journal) => break journal,
                Err(_) if attempts < 25 => {
                    attempts += 1;
                    ensure!(!controls.wait(Duration::from_millis(40), None).stop, "Audio capture stopped.");
                }
                Err(error) => return Err(error),
            }
        };
        let mut devices = Devices::new()?;
        let watcher = wasapi::DefaultWatcher::new(&devices.devices, true).ok();
        let (silent, recognized) = devices.routes(preferred);
        if data.join("audio-restore.json").is_file() || data.join("routed-apps.txt").is_file() {
            let sessions = devices.sessions()?;
            journal.recover(&sessions);
            let _ = journal.recover_legacy(&sessions, &recognized);
        }
        Ok(Self {
            app, devices, journal, controlled: BTreeMap::new(), silent,
            watcher, preferred: preferred.map(str::to_owned),
            route_failed: false, controls,
        })
    }

    fn refresh(&mut self, desired: Local) -> Result<()> {
        if desired.muted && self.watcher.as_ref().is_none_or(wasapi::DefaultWatcher::changed) {
            let (next, _) = self.devices.routes(self.preferred.as_deref());
            if self.silent != next {
                self.controls.observed_level(1.);
                for session in self.controlled.values() {
                    if self.journal.restore_route(session).is_ok() { break; }
                }
                self.silent = next;
                self.route_failed = self.journal.route_active(&self.app);
            }
        }
        let sessions = self.devices.sessions()?;
        let present = sessions.iter().filter(|s| s.identity.app == self.app)
            .map(|s| s.identity.instance.as_str()).collect::<BTreeSet<_>>();
        // A browser can replace the audio session on every tab switch. Do not
        // retain all old COM references until the end of a multi-hour stream.
        self.controlled.retain(|key, session| {
            if present.contains(key.as_str()) { return true; }
            if present.is_empty() { let _ = self.journal.restore_route(session); }
            let _ = self.journal.restore_level(session, false);
            false
        });
        let mut measured = 0f32;
        let mut uncertain = false;
        for session in sessions.into_iter().filter(|s| s.identity.app == self.app) {
            if self.controls.read().stop { break; }
            let key = session.identity.instance.clone();
            self.controlled.entry(key).or_insert_with(|| session.clone());
            if !desired.muted && self.journal.route_active(&self.app) {
                self.controls.observed_level(1.);
                let _ = self.journal.restore_route(&session);
            }
            if desired.muted && !self.route_failed
                && let Some(silent) = &self.silent
                && !self.journal.route_active(&self.app)
            {
                self.controls.observed_level(1.);
                if self.journal.set_route(&session, silent).is_err() {
                    self.route_failed = true;
                    eprintln!("Application routing unavailable, using local attenuation.");
                }
            }
            let confirmed = self.silent.as_deref().filter(|_| !self.route_failed
                && self.journal.route_active(&self.app));
            let level = desired.effective(&session.output, confirmed);
            let Ok(now) = session.volume() else {
                uncertain = true;
                continue;
            };
            let actual = if now.muted || (now.level - level).abs() > 0.00001 {
                self.controls.observed_level(1.);
                self.journal.apply_level(&session, level)
            } else {
                Ok(now.level)
            };
            match actual {
                Ok(level) if level > 0. => measured = measured.max(level),
                _ => uncertain = true,
            }
        }
        self.controls.observed_level(if uncertain || measured == 0. { 1. } else { measured });
        Ok(())
    }
}

impl Drop for SessionControl {
    fn drop(&mut self) {
        self.controls.observed_level(1.);
        for session in self.controlled.values() {
            let _ = self.journal.restore_route(session);
            let _ = self.journal.restore_level(session, false);
        }
        // Switching output can replace the session itself. If any record is
        // still pending, try its new instance before exit.
        if data_dir().join("audio-restore.json").is_file()
            && let Ok(sessions) = self.devices.sessions()
        {
            self.journal.recover(&sessions);
        }
    }
}

fn control_loop(pid: u32, preferred: Option<String>, controls: Arc<Controls>) -> Result<()> {
    let _apartment = Apartment::init()?;
    let mut mixer = SessionControl::attach(pid, preferred.as_deref(), controls.clone())?;
    loop {
        let snapshot = controls.read();
        if snapshot.stop { break; }
        let Some(local) = snapshot.local else { break; };
        if mixer.refresh(local).is_err() { controls.observed_level(1.); }
        if controls.wait(Duration::from_secs(1), Some(local)).stop { break; }
    }
    Ok(())
}

pub struct Worker {
    controls: Arc<Controls>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(pid: u32, preferred: Option<String>, controls: Arc<Controls>) -> Result<Self> {
        let signal = controls.clone();
        let worker = thread::Builder::new().name("audio-session".to_owned()).spawn(move || {
            if control_loop(pid, preferred, signal).is_err() {
                eprintln!("Application volume control unavailable. Mixer settings were left intact.");
            }
        })?;
        Ok(Self { controls, thread: Some(worker) })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.controls.shutdown();
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}
