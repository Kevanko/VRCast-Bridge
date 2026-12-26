//! Windows audio helper. Stdout carries only the selected protocol (device
//! JSON, a session diagnostic or raw s16le stereo). Diagnostics go to stderr.

#![cfg_attr(not(windows), allow(dead_code))]

mod control;
mod journal;
mod pcm;
#[cfg(windows)]
mod mixer;
#[cfg(windows)]
mod policy;
#[cfg(windows)]
mod wasapi;
#[cfg(test)]
mod tests;

use anyhow::Result;
use control::{Controls, Mode, Options};
use std::io;
use std::process::ExitCode;

fn run() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let options = Options::parse(&args)?;
    #[cfg(windows)]
    match options.mode {
        Mode::Devices => return wasapi::print_devices(),
        Mode::Recover => return mixer::recover_pending(),
        Mode::SessionVolume(pid) => return mixer::session_volume(pid),
        _ => {}
    }
    let controls = Controls::new(&options);
    let listener = controls.clone();
    std::thread::Builder::new().name("audio-control".to_string())
        .spawn(move || listener.listen(io::stdin().lock()))?;
    if options.mode == Mode::Silence {
        // The isolated pipeline test uses this path without initialising COM
        // or touching a render device, session or application route.
        return pcm::stream(pcm::Silence, &controls, io::stdout().lock());
    }
    #[cfg(windows)]
    return wasapi::capture(options, controls, io::stdout().lock());
    #[cfg(not(windows))]
    anyhow::bail!("Native loopback capture requires Windows.")
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Audio capture failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}
