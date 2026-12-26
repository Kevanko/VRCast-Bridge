//! CLI and hot controls compatible with the original audio process.

use anyhow::{Context, Result, ensure};
use std::io::{BufRead, Read};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Devices,
    Recover,
    SessionVolume(u32),
    Silence,
    Process(u32),
    Device(String),
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Local {
    pub level: f32,
    pub muted: bool,
}

impl Local {
    /// A persisted output preference may not move an already open stream.
    /// Only confirmed sessions on the selected sink can use the normal level.
    pub fn effective(self, current: &str, silent: Option<&str>) -> f32 {
        if self.muted && !silent.is_some_and(|target| !target.is_empty() && target.eq_ignore_ascii_case(current)) {
            crate::journal::MIN_LEVEL
        } else {
            self.level
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    pub gain: f32,
    pub local: Option<Local>,
    pub route_device: Option<String>,
}

fn finite(text: &str, low: f32, high: f32) -> Option<f32> {
    text.trim().parse::<f32>().ok().filter(|n| n.is_finite()).map(|n| n.clamp(low, high))
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self> {
        let find = |name: &str| args.iter().position(|v| v.eq_ignore_ascii_case(name));
        let flag = |name: &str| find(name).is_some();
        let value = |name: &str| find(name)
            .and_then(|i| args.get(i + 1)).map(|s| s.trim()).filter(|s| !s.is_empty());
        let pid = |name: &str| value(name).and_then(|s| s.parse::<u32>().ok())
            .filter(|id| *id != 0).context("A positive process ID is required.");
        let mode = if flag("--list-devices") {
            Mode::Devices
        } else if flag("--unroute-pending") {
            Mode::Recover
        } else if flag("--session-volume") {
            Mode::SessionVolume(pid("--session-volume")?)
        } else if flag("--silence") {
            Mode::Silence
        } else if flag("--pid") {
            // Invalid selection must never silently capture the entire desktop.
            Mode::Process(pid("--pid")?)
        } else if let Some(device) = value("--device-id") {
            ensure!(!device.starts_with("--"), "A render device ID is required.");
            Mode::Device(device.to_string())
        } else {
            Mode::Default
        };
        let local = (matches!(mode, Mode::Process(_)) && flag("--local-volume")).then(|| Local {
            level: value("--local-volume").and_then(|v| finite(v, 0.02, 1.)).unwrap_or(1.),
            muted: flag("--local-mute"),
        });
        Ok(Self {
            mode,
            gain: value("--stream-gain").and_then(|v| finite(v, 0., 6.)).unwrap_or(1.),
            route_device: value("--route-device").filter(|s| !s.starts_with("--")).map(str::to_owned),
            local,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Snapshot {
    pub stop: bool,
    pub gain: f32,
    pub local: Option<Local>,
    pub actual_level: f32,
    pub revision: u64,
}

pub struct Controls {
    state: Mutex<Snapshot>,
    wake: Condvar,
}

impl Controls {
    pub fn new(options: &Options) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Snapshot {
                stop: false,
                gain: options.gain,
                local: options.local,
                actual_level: 1.,
                revision: 0,
            }),
            wake: Condvar::new(),
        })
    }

    pub fn read(&self) -> Snapshot {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn shutdown(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        self.wake.notify_all();
    }

    pub fn wait(&self, period: Duration, until_local_changes: Option<Local>) -> Snapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self.wake.wait_timeout_while(guard, period, |state| {
            !state.stop && (until_local_changes.is_none() || state.local == until_local_changes)
        }).unwrap_or_else(|e| e.into_inner());
        *state
    }

    /// The scalar must be the value measured from the mixer after applying an
    /// update. A revision prevents old buffered samples receiving the new gain.
    pub fn observed_level(&self, level: f32) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let level = if level.is_finite() { level.clamp(0.001, 1.) } else { 1. };
        if state.actual_level != level {
            state.actual_level = level;
            state.revision = state.revision.wrapping_add(1);
        }
    }

    pub fn command(&self, text: &str) {
        let Some((name, value)) = text.trim().split_once(char::is_whitespace) else { return };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = state.local;
        if name.eq_ignore_ascii_case("stream-gain") {
            if let Some(gain) = finite(value, 0., 6.) { state.gain = gain; }
        } else if let Some(local) = state.local.as_mut() {
            if name.eq_ignore_ascii_case("local-volume") {
                if let Some(level) = finite(value, 0.02, 1.) { local.level = level; }
            } else if name.eq_ignore_ascii_case("local-mute") {
                match value.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "on" => local.muted = true,
                    "0" | "false" | "off" => local.muted = false,
                    _ => {}
                }
            }
        }
        let changed = before != state.local;
        drop(state);
        if changed { self.wake.notify_all(); }
    }

    pub fn listen(&self, mut input: impl BufRead) {
        let mut line = Vec::with_capacity(256);
        let mut discard = false;
        loop {
            line.clear();
            let Ok(size) = input.by_ref().take(256).read_until(b'\n', &mut line) else { break };
            if size == 0 { break; }
            if line.last() != Some(&b'\n') && size == 256 {
                discard = true;
                continue;
            }
            if !discard && let Ok(text) = std::str::from_utf8(&line) {
                self.command(text);
            }
            discard = false;
        }
        self.shutdown();
    }
}
