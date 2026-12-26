//! Write-ahead state for app-specific mixer changes. Pending entries are only
//! removed after a successful restore. All OS operations can be replaced by a
//! synthetic endpoint in tests.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub const MIN_LEVEL: f32 = 0.001;
const MAX_STATE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct Volume {
    pub level: f32,
    pub muted: bool,
}

impl Volume {
    pub fn valid(self) -> bool {
        self.level.is_finite() && (0.0..=1.0).contains(&self.level)
    }
}

fn same(a: f32, b: f32) -> bool {
    (a - b).abs() <= 0.00001
}

#[derive(Clone, Debug)]
pub struct Identity {
    /// Full executable path. Two unrelated programs can share a filename.
    pub app: String,
    /// Stable and instance-specific Windows session identifiers.
    pub session: String,
    pub instance: String,
}

pub trait Endpoint {
    fn identity(&self) -> &Identity;
    fn volume(&self) -> Result<Volume>;
    fn set_level(&self, value: f32) -> Result<()>;
    fn set_mute(&self, value: bool) -> Result<()>;
    fn route(&self, role: usize) -> Result<String>;
    fn set_route(&self, role: usize, target: &str) -> Result<()>;
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedVolume {
    app: String,
    session: String,
    original: Volume,
    before: f32,
    applied: f32,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedRoute {
    original: [String; 2],
    target: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Pending {
    volumes: BTreeMap<String, SavedVolume>,
    routes: BTreeMap<String, SavedRoute>,
}

pub struct Journal {
    path: PathBuf,
    legacy: PathBuf,
    pending: Pending,
    _lease: File,
}

impl Journal {
    pub fn open(dir: &Path) -> Result<Self> {
        let run = dir.join("run");
        fs::create_dir_all(&run)?;
        let lease = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(run.join("audio-restore.lock"))?;
        lease.try_lock().context("Audio control is already active.")?;
        let path = dir.join("audio-restore.json");
        let pending: Pending = match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file() && meta.len() <= MAX_STATE, "Invalid mixer state file.");
                serde_json::from_slice(&fs::read(&path)?).context("Failed to load saved mixer state.")?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Pending::default(),
            Err(e) => return Err(e.into()),
        };
        ensure!(pending.volumes.values().all(|v| v.original.valid() && (0.0..=1.0).contains(&v.before)
            && (0.0..=1.0).contains(&v.applied)), "Invalid mixer values.");
        Ok(Self { path, legacy: dir.join("routed-apps.txt"), pending, _lease: lease })
    }

    fn update(&mut self, change: impl FnOnce(&mut Pending)) -> Result<()> {
        let mut next = self.pending.clone();
        change(&mut next);
        if next.volumes.is_empty() && next.routes.is_empty() {
            remove(&self.path)?;
        } else {
            let bytes = serde_json::to_vec(&next)?;
            ensure!(bytes.len() as u64 <= MAX_STATE, "Mixer state too large.");
            atomic(&self.path, &bytes)?;
        }
        self.pending = next;
        Ok(())
    }

    pub fn apply_level(&mut self, endpoint: &impl Endpoint, level: f32) -> Result<f32> {
        ensure!(level.is_finite() && (MIN_LEVEL..=1.).contains(&level), "Invalid mixer level.");
        let now = endpoint.volume()?;
        ensure!(now.valid(), "Mixer returned an invalid level.");
        if !now.muted && same(now.level, level) { return Ok(now.level); }
        let info = endpoint.identity();
        ensure!(!info.app.is_empty() && !info.instance.is_empty(), "Unknown audio session.");
        ensure!(self.pending.volumes.get(&info.instance).is_none_or(|saved| saved.app == info.app),
            "Audio session identity changed.");
        self.update(|pending| {
            let saved = pending.volumes.entry(info.instance.clone()).or_insert_with(|| SavedVolume {
                app: info.app.clone(), session: info.session.clone(), original: now,
                before: now.level, applied: level,
            });
            saved.before = now.level;
            saved.applied = level;
        })?;
        // Never unmute a loud session before attenuation has taken effect.
        if !same(now.level, level) { endpoint.set_level(level)?; }
        if now.muted { endpoint.set_mute(false)?; }
        let actual = endpoint.volume()?;
        ensure!(actual.valid(), "Invalid session volume.");
        Ok(if actual.muted { 1. } else { actual.level })
    }

    pub fn restore_level(&mut self, endpoint: &impl Endpoint, allow_restarted: bool) -> Result<bool> {
        let info = endpoint.identity();
        let key = if self.pending.volumes.contains_key(&info.instance) {
            Some(info.instance.clone())
        } else if allow_restarted && !info.session.is_empty() {
            self.pending.volumes.iter().find(|(_, v)| {
                v.app == info.app && v.session == info.session
            }).map(|(key, _)| key.clone())
        } else {
            None
        };
        let Some(key) = key else { return Ok(false); };
        let saved = &self.pending.volumes[&key];
        ensure!(info.app == saved.app, "Audio session identity changed.");
        let current = endpoint.volume()?;
        ensure!(current.valid(), "Mixer returned an invalid level.");
        let unchanged = same(current.level, saved.applied) || same(current.level, saved.before);
        // An external level change made after the last write belongs to the user.
        if unchanged {
            if saved.original.muted && !current.muted { endpoint.set_mute(true)?; }
            if !same(current.level, saved.original.level) { endpoint.set_level(saved.original.level)?; }
            let actual = endpoint.volume()?;
            ensure!(same(actual.level, saved.original.level) && (!saved.original.muted || actual.muted),
                "Application volume restoration is pending.");
        }
        self.update(|next| { next.volumes.remove(&key); })?;
        Ok(true)
    }

    pub fn route_active(&self, app: &str) -> bool {
        self.pending.routes.contains_key(app)
    }

    pub fn set_route(&mut self, endpoint: &impl Endpoint, target: &str) -> Result<()> {
        let app = endpoint.identity().app.clone();
        ensure!(!app.is_empty() && !target.is_empty(), "Invalid application route.");
        if let Some(entry) = self.pending.routes.get(&app) {
            if entry.target == target { return Ok(()); }
            self.restore_route(endpoint)?;
        }
        let original = [endpoint.route(0)?, endpoint.route(1)?];
        self.update(|state| {
            state.routes.insert(app, SavedRoute { original: original.clone(), target: target.to_owned() });
        })?;
        let changed = (|| -> Result<()> {
            for (role, old) in original.iter().enumerate() {
                if old != target { endpoint.set_route(role, target)?; }
            }
            ensure!(endpoint.route(0)? == target && endpoint.route(1)? == target,
                "The selected app output could not be verified.");
            Ok(())
        })();
        if changed.is_err() {
            // A readback failure can happen after both writes succeeded.
            let _ = self.restore_route(endpoint);
        }
        changed
    }

    pub fn restore_route(&mut self, endpoint: &impl Endpoint) -> Result<bool> {
        let app = &endpoint.identity().app;
        let Some(saved) = self.pending.routes.get(app) else { return Ok(false); };
        // Restore only the two roles actually changed by this process.
        let mut result = Ok(());
        for (role, original) in saved.original.iter().enumerate() {
            if *original == saved.target { continue; }
            let restored = (|| -> Result<()> {
                if endpoint.route(role)? == saved.target {
                    endpoint.set_route(role, original)?;
                    ensure!(endpoint.route(role)? == *original, "Application route restoration is pending.");
                }
                Ok(())
            })();
            // A failing role must not block recovery of the other endpoint.
            if restored.is_err() { result = restored; }
        }
        result?;
        self.update(|state| { state.routes.remove(app); })?;
        Ok(true)
    }

    pub fn recover(&mut self, endpoints: &[impl Endpoint]) {
        for endpoint in endpoints {
            let _ = self.restore_route(endpoint);
            let _ = self.restore_level(endpoint, false);
        }
        // A crash followed by a restart can leave the Windows session fader
        // persisted, with a different process ID and session instance.
        for endpoint in endpoints {
            let _ = self.restore_level(endpoint, true);
        }
    }

    pub fn recover_legacy(&self, endpoints: &[impl Endpoint], silent: &BTreeSet<String>) -> Result<()> {
        let Ok(meta) = self.legacy.symlink_metadata() else { return Ok(()) };
        ensure!(meta.is_file() && meta.len() <= MAX_STATE, "Invalid legacy audio state.");
        let previous = fs::read_to_string(&self.legacy)?;
        let mut pending = previous.trim_start_matches('\u{feff}').lines().map(str::trim)
            .filter(|s| !s.is_empty()).map(str::to_owned).collect::<BTreeSet<_>>();
        let mut changed = false;
        for endpoint in endpoints {
            let app = &endpoint.identity().app;
            let basename = app.rsplit(['/', '\\']).next().unwrap_or_default();
            let name = basename.strip_suffix(".exe").unwrap_or(basename);
            let Some(saved) = pending.iter().find(|s| s.eq_ignore_ascii_case(name)).cloned() else { continue };
            let mut ok = true;
            for role in 0..2 {
                match endpoint.route(role) {
                    Ok(target) if target.is_empty() => {}
                    Ok(target) if silent.contains(&target) => {
                        if endpoint.set_route(role, "").is_err() { ok = false; }
                    }
                    // Older helpers did not store the original endpoint. Do
                    // not clear a current custom route to an unrelated device.
                    _ => ok = false,
                }
            }
            if ok { changed |= pending.remove(&saved); }
        }
        if changed {
            if pending.is_empty() { remove(&self.legacy)?; }
            else {
                let lines = pending.into_iter().collect::<Vec<_>>().join("\r\n") + "\r\n";
                atomic(&self.legacy, lines.as_bytes())?;
            }
        }
        Ok(())
    }
}

fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("Missing mixer state directory.")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn silent_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["steam streaming", "cable input", "voicemeeter", "vb-audio"].iter()
        .any(|candidate| lower.contains(candidate))
}
