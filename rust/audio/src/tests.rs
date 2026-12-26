//! All audio is synthetic. These tests never initialise COM, enumerate Windows
//! devices or alter an operating-system mixer.

use crate::control::{Controls, Local, Mode, Options};
use crate::journal::{Endpoint, Identity, Journal, MIN_LEVEL, Volume, silent_name};
use crate::pcm::{self, BLOCK, Clock, Encoding, Mix, ProcessPcm, RATE, Ring};
use anyhow::{Result, bail};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

fn args(text: &[&str]) -> Result<Options> {
    Options::parse(&text.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

#[test]
fn cli_preserves_legacy_modes_and_rejects_bad_process_selection() {
    assert_eq!(args(&[]).unwrap().mode, Mode::Default);
    assert_eq!(args(&["--device-id", "device"]).unwrap().mode, Mode::Device("device".to_owned()));
    assert_eq!(args(&["--UNROUTE-PENDING"]).unwrap().mode, Mode::Recover);
    assert_eq!(args(&["--list-devices"]).unwrap().mode, Mode::Devices);
    assert_eq!(args(&["--session-volume", "9"]).unwrap().mode, Mode::SessionVolume(9));
    assert!(args(&["--pid", "0"]).is_err());
    assert!(args(&["--pid", "wrong"]).is_err());
    let command = args(&["--pid", "12", "--stream-gain", "99", "--local-volume", "0", "--local-mute",
        "--route-device", "silent"]).unwrap();
    assert_eq!(command.mode, Mode::Process(12));
    assert_eq!(command.gain, 6.);
    assert_eq!(command.local, Some(Local { level: 0.02, muted: true }));
    assert_eq!(command.route_device.as_deref(), Some("silent"));
    let silent = args(&["--silence", "--pid", "12", "--local-volume", "0.2"]).unwrap();
    assert_eq!(silent.mode, Mode::Silence);
    assert!(silent.local.is_none());
}

#[test]
fn live_commands_and_eof_work_with_malformed_input() {
    let controls = Controls::new(&args(&["--pid", "13", "--local-volume", "1.0"]).unwrap());
    controls.command("stream-gain 1.5");
    controls.command("stream-gain inf");
    controls.command("stream-gain NaN");
    controls.command("local-volume -0.75");
    controls.command("local-mute ON");
    let state = controls.read();
    assert_eq!(state.gain, 1.5);
    assert_eq!(state.local, Some(Local { level: 0.02, muted: true }));
    let input = format!("{}stream-gain 4\nlocal-mute 0\r\nLOCAL-VOLUME 0.33\r\n", "a".repeat(512));
    controls.listen(input.as_bytes());
    let state = controls.read();
    assert!(state.stop);
    assert_eq!(state.gain, 1.5);
    assert_eq!(state.local, Some(Local { level: 0.33, muted: false }));
}

#[test]
fn muting_does_not_assume_that_a_persisted_route_moved_existing_sessions() {
    let local = Local { level: 0.8, muted: true };
    assert_eq!(local.effective("speakers", Some("virtual")), MIN_LEVEL);
    assert_eq!(local.effective("virtual", Some("VIRTUAL")), 0.8);
    assert_eq!(local.effective("speakers", None), MIN_LEVEL);
    assert_eq!(local.effective("", Some("")), MIN_LEVEL);
    assert_eq!(Local { muted:false, ..local }.effective("speakers", None), 0.8);
}

#[test]
fn wall_clock_has_no_accumulating_error_at_irregular_intervals() {
    let mut time = Duration::ZERO;
    let mut clock = Clock::default();
    let mut sent = 0u128;
    for i in 0..180_000 {
        time += Duration::from_micros([19_999, 15_623, 20_904, 23_711, 17_701][i % 5]);
        let due = clock.due(time).unwrap();
        clock.commit(due);
        sent += due as u128;
        assert_eq!(sent, time.as_nanos() * RATE as u128 / 1_000_000_000);
    }
    assert_eq!(clock.due(time).unwrap(), 0);
    assert_eq!(clock.due(time + Duration::from_millis(450)).unwrap(), BLOCK);
    assert!(clock.due(time + Duration::from_secs(6)).is_err());
}

#[test]
fn four_hour_device_clock_drift_stays_bounded_at_both_polarities() {
    // Simulate 10 ms callback pacing from a quartz clock offset by +/-250 ppm.
    // Count frames instead of generating gigabytes of samples.
    for rate in [47_988u64, 48_000, 48_012] {
        let mut queued = 0usize;
        let mut previous = 0;
        let mut late = 0;
        for tick in 1..=4 * 3600 * 100 {
            let made = tick * rate / 100;
            queued += (made - previous) as usize;
            previous = made;
            let wanted = RATE / 100;
            let take = pcm::timed_count(queued, wanted).unwrap_or(wanted);
            assert!(take <= queued);
            queued -= take;
            late = late.max(queued);
        }
        assert!(late <= RATE * 35 / 1000);
        if rate == 48_000 { assert_eq!(late, 0); }
    }
}

#[test]
fn timing_correction_has_no_sample_gaps_and_keeps_stereo_in_phase() {
    for count in [479, 480 + 2_000] {
        let mut ring = Ring::new();
        for sample in 1..=count { ring.push([sample, -sample]); }
        let mut data = [0u8; 480 * 4];
        ring.read_timed(&mut data);
        let mut previous = 0;
        for pair in data.chunks_exact(4) {
            let left = i16::from_le_bytes([pair[0],pair[1]]);
            let right = i16::from_le_bytes([pair[2],pair[3]]);
            assert_eq!(left, -right);
            assert!(left > 0 && (0..=2).contains(&(left - previous)));
            previous = left;
        }
        assert_eq!(previous, if count == 479 { 479 } else { 481 });
        if count > 480 { assert_eq!(samples(&mut ring, 1), [[482,-482]]); }
    }
    assert!(pcm::timed_count(0,480).is_none());
    assert!(pcm::timed_count(360,480).is_none());
    assert!(pcm::timed_count(BLOCK * 2,BLOCK).is_none());
}

#[test]
fn bounded_ring_discards_oldest_frames_and_pads_underruns() {
    let mut ring = Ring::new();
    for index in 0..19_207 { ring.push([index, -index]); }
    let mut bytes = [0; 8];
    ring.read(&mut bytes);
    assert_eq!(bytes, [7, 0, 249, 255, 8, 0, 248, 255]);
    ring.clear();
    ring.push([i16::MIN, i16::MAX]);
    ring.read(&mut bytes);
    assert_eq!(bytes, [0, 128, 255, 127, 0, 0, 0, 0]);
}

fn samples(ring: &mut Ring, frames: usize) -> Vec<[i16; 2]> {
    let mut bytes = vec![0; frames * 4];
    ring.read(&mut bytes);
    bytes.chunks_exact(4).map(|p| [i16::from_le_bytes([p[0], p[1]]), i16::from_le_bytes([p[2], p[3]])]).collect()
}

fn stereo32(value: i32, frames: usize) -> Vec<u8> {
    value.to_le_bytes().repeat(frames * 2)
}

#[test]
fn process_compensation_waits_for_stale_packets_then_restores_low_levels() {
    let controls = Controls::new(&args(&["--pid", "24"]).unwrap());
    controls.observed_level(MIN_LEVEL);
    let mut process = ProcessPcm::default();
    let mut ring = Ring::new();
    let frames = 10_000;
    let input = stereo32(1_073_742, frames);
    process.convert(Some(&input), frames, controls.read(), &mut ring);
    let output = samples(&mut ring, frames);
    assert_eq!(output[0], [16, 16]);
    assert_eq!(output[2_500], [16, 16]);
    assert!((output.last().unwrap()[0] as i32 - 16_384).abs() <= 8);
    let loud = stereo32(1_073_741_824, 64);
    process.convert(Some(&loud), 64, controls.read(), &mut ring);
    assert!(samples(&mut ring, 64).iter().all(|pair| *pair == [16_384, 16_384]));
    controls.observed_level(1.0);
    controls.command("stream-gain 6");
    process.convert(Some(&loud), 64, controls.read(), &mut ring);
    assert_eq!(samples(&mut ring, 64)[0], [i16::MAX, i16::MAX]);
    process.convert(None, 32, controls.read(), &mut ring);
    assert!(samples(&mut ring, 32).iter().all(|pair| *pair == [0, 0]));
}

#[test]
fn native_encodings_and_output_clipping() {
    let cases = [
        (Encoding::U8, vec![192]),
        (Encoding::I16, 16384i16.to_le_bytes().to_vec()),
        (Encoding::I24, vec![0, 0, 64]),
        (Encoding::I32, 1_073_741_824i32.to_le_bytes().to_vec()),
        (Encoding::Float, 0.5f32.to_le_bytes().to_vec()),
        (Encoding::Double, 0.5f64.to_le_bytes().to_vec()),
    ];
    let mut ring = Ring::new();
    for (encoding, bytes) in cases {
        let mut mix = Mix::new(encoding, 1, 0, 48000, bytes.len()).unwrap();
        mix.convert(Some(&bytes), 1, 1., &mut ring);
        assert_eq!(samples(&mut ring, 1), [[16384, 16384]]);
    }
    assert!(Mix::new(Encoding::I16, 2, 0, 48000, 2).is_err());
    assert!(Mix::new(Encoding::I16, 0, 0, 48000, 0).is_err());
    assert!(Mix::new(Encoding::I16, 1, 0, 0, 2).is_err());
    assert_eq!(pcm::sample(f32::NAN), 0);
    assert_eq!(pcm::sample(-9.), i16::MIN);
}

#[test]
fn surround_center_reaches_both_channels_and_sides_remain_separate() {
    let mut ring = Ring::new();
    for channels in [6, 8] {
        let mut mix = Mix::new(Encoding::Float, channels, 0, RATE, channels * 4).unwrap();
        for channel in [0, 1, 2, 3] {
            let mut packet = vec![0; channels * 4];
            packet[channel * 4..channel * 4 + 4].copy_from_slice(&0.5f32.to_le_bytes());
            mix.convert(Some(&packet), 1, 1., &mut ring);
            let pair = samples(&mut ring, 1)[0];
            match channel {
                0 => assert!(pair[0] > 0 && pair[1] == 0),
                1 => assert!(pair[1] > 0 && pair[0] == 0),
                _ => assert!(pair[0] > 0 && pair[1] == pair[0]),
            }
        }
        let full = 0.5f32.to_le_bytes().repeat(channels);
        mix.convert(Some(&full), 1, 1., &mut ring);
        assert_eq!(samples(&mut ring, 1), [[16384, 16384]]);
    }
}

#[test]
fn resampler_preserves_count_and_rejects_ultrasonic_aliases() {
    let mut ring = Ring::new();
    let mut mix = Mix::new(Encoding::I16, 1, 0, 44_100, 2).unwrap();
    let input = 8192i16.to_le_bytes().repeat(441);
    for _ in 0..10 { mix.convert(Some(&input), 441, 1., &mut ring); }
    let output = samples(&mut ring, 4_801);
    assert_eq!(output[4_799], [8192, 8192]);
    assert_eq!(output[4_800], [0, 0]);
    let mut mix = Mix::new(Encoding::I16, 1, 0, 96_000, 2).unwrap();
    let high = [16384i16.to_le_bytes(), (-16384i16).to_le_bytes()].concat().repeat(1_000);
    mix.convert(Some(&high), 2000, 1., &mut ring);
    let output = samples(&mut ring, 1000);
    assert!(output[32..].iter().all(|pair| pair[0].unsigned_abs() < 4));
}

struct Sink {
    controls: Arc<Controls>,
    chunks: usize,
}

impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        assert_eq!(data.len() % 4, 0);
        assert!(data.iter().all(|sample| *sample == 0));
        self.chunks += 1;
        if self.chunks == 3 { self.controls.shutdown(); }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[test]
fn silence_continues_until_shutdown_without_an_audio_driver() {
    let controls = Controls::new(&args(&["--silence"]).unwrap());
    let mut sink = Sink { controls: controls.clone(), chunks: 0 };
    pcm::stream(pcm::Silence, &controls, &mut sink).unwrap();
    assert_eq!(sink.chunks, 3);
}

struct Fake {
    identity: Identity,
    level: Cell<Volume>,
    routes: RefCell<[String; 2]>,
    fail_role: Cell<Option<usize>>,
    fail_read_after: Cell<Option<usize>>,
    fail_level: Cell<bool>,
    operations: RefCell<Vec<&'static str>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            identity: Identity { app: r"C:\fixture\example.exe".into(), instance: "instance".into(), session: "stable".into() },
            level: Cell::new(Volume { level: 0.7, muted: true }),
            routes: RefCell::new(["console output".into(), "multimedia output".into()]),
            fail_role: Cell::new(None), fail_read_after: Cell::new(None),
            fail_level: Cell::new(false), operations: RefCell::new(vec![]),
        }
    }
}

impl Endpoint for Fake {
    fn identity(&self) -> &Identity { &self.identity }
    fn volume(&self) -> Result<Volume> { Ok(self.level.get()) }
    fn set_level(&self, value: f32) -> Result<()> {
        if self.fail_level.get() { bail!("simulated device failure"); }
        self.operations.borrow_mut().push("level");
        self.level.set(Volume { level: value, ..self.level.get() });
        Ok(())
    }
    fn set_mute(&self, value: bool) -> Result<()> {
        self.operations.borrow_mut().push(if value { "mute" } else { "unmute" });
        self.level.set(Volume { muted: value, ..self.level.get() });
        Ok(())
    }
    fn route(&self, role: usize) -> Result<String> {
        if let Some(left) = self.fail_read_after.get() {
            self.fail_read_after.set(left.checked_sub(1));
            if left == 0 { bail!("simulated readback failure"); }
        }
        Ok(self.routes.borrow()[role].clone())
    }
    fn set_route(&self, role: usize, target: &str) -> Result<()> {
        if self.fail_role.get() == Some(role) { bail!("simulated endpoint failure"); }
        self.routes.borrow_mut()[role] = target.to_owned();
        Ok(())
    }
}

#[test]
fn restore_level_and_mute_after_repeated_live_adjustments() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.level.get();
    let mut state = Journal::open(dir.path()).unwrap();
    state.apply_level(&fake, 0.35).unwrap();
    state.apply_level(&fake, 0.2).unwrap();
    assert_eq!(fake.level.get(), Volume { level: 0.2, muted: false });
    state.restore_level(&fake, false).unwrap();
    assert_eq!(fake.level.get(), original);
    assert_eq!(fake.operations.borrow().as_slice(), ["level", "unmute", "level", "mute", "level"]);
    assert!(!dir.path().join("audio-restore.json").exists());
    assert!(!state.restore_level(&fake, false).unwrap());
}

#[test]
fn crash_recovery_restores_both_original_output_roles_and_restarted_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::new();
    let original = fake.level.get();
    let endpoints = fake.routes.borrow().clone();
    {
        let mut state = Journal::open(dir.path()).unwrap();
        state.apply_level(&fake, MIN_LEVEL).unwrap();
        state.set_route(&fake, "silent").unwrap();
        assert!(state.route_active(&fake.identity.app));
        assert!(Journal::open(dir.path()).is_err());
    }
    assert!(dir.path().join("audio-restore.json").is_file());
    fake.identity.instance = "replacement".into();
    let mut resumed = Journal::open(dir.path()).unwrap();
    resumed.recover(std::slice::from_ref(&fake));
    assert_eq!(fake.level.get(), original);
    assert_eq!(*fake.routes.borrow(), endpoints);
    assert!(!dir.path().join("audio-restore.json").exists());
}

#[test]
fn partial_route_failure_rolls_back_first_role() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.routes.borrow().clone();
    fake.fail_role.set(Some(1));
    let mut state = Journal::open(dir.path()).unwrap();
    assert!(state.set_route(&fake, "silent").is_err());
    assert_eq!(*fake.routes.borrow(), original);
    assert!(!dir.path().join("audio-restore.json").exists());
}

#[test]
fn readback_error_immediately_rolls_back_both_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.routes.borrow().clone();
    fake.fail_read_after.set(Some(2));
    let mut state = Journal::open(dir.path()).unwrap();
    assert!(state.set_route(&fake, "silent").is_err());
    assert_eq!(*fake.routes.borrow(), original);
    assert!(!state.route_active(&fake.identity.app));
}

#[test]
fn first_role_failure_does_not_prevent_restoring_the_second() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.routes.borrow().clone();
    let mut state = Journal::open(dir.path()).unwrap();
    state.set_route(&fake, "silent").unwrap();
    fake.fail_role.set(Some(0));
    assert!(state.restore_route(&fake).is_err());
    assert!(state.route_active(&fake.identity.app));
    assert_eq!(*fake.routes.borrow(), ["silent", "multimedia output"]);
    fake.fail_role.set(None);
    assert!(state.restore_route(&fake).unwrap());
    assert_eq!(*fake.routes.borrow(), original);
    assert!(!state.route_active(&fake.identity.app));
}

#[test]
fn failed_restore_remains_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.level.get();
    let mut state = Journal::open(dir.path()).unwrap();
    state.apply_level(&fake, 0.1).unwrap();
    fake.fail_level.set(true);
    assert!(state.restore_level(&fake, false).is_err());
    assert!(dir.path().join("audio-restore.json").is_file());
    fake.fail_level.set(false);
    assert!(state.restore_level(&fake, false).unwrap());
    assert_eq!(fake.level.get(), original);
}

#[test]
fn no_mixer_mutation_if_pending_state_cannot_be_committed() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let original = fake.routes.borrow().clone();
    let mut state = Journal::open(dir.path()).unwrap();
    fs::create_dir(dir.path().join("audio-restore.json")).unwrap();
    assert!(state.apply_level(&fake, 0.2).is_err());
    assert!(state.set_route(&fake, "silent").is_err());
    assert!(fake.operations.borrow().is_empty());
    assert_eq!(*fake.routes.borrow(), original);
}

#[test]
fn recovery_does_not_override_user_changes_or_unrelated_programs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new();
    let mut state = Journal::open(dir.path()).unwrap();
    state.apply_level(&fake, 0.2).unwrap();
    state.set_route(&fake, "silent").unwrap();
    let mut other = Fake::new();
    other.identity.app = r"D:\unrelated\example.exe".into();
    assert!(state.restore_level(&other, false).is_err());
    fake.level.set(Volume { level: 0.5, muted: false });
    fake.routes.borrow_mut()[1] = "user-chosen".to_owned();
    state.recover(std::slice::from_ref(&fake));
    assert_eq!(fake.level.get(), Volume { level: 0.5, muted: false });
    assert_eq!(fake.routes.borrow()[1], "user-chosen");
    assert_eq!(fake.routes.borrow()[0], "console output");
}

#[test]
fn legacy_repair_is_conservative_about_virtual_headsets() {
    assert!(silent_name("Steam Streaming Speakers"));
    assert!(silent_name("VB-Audio Input"));
    assert!(!silent_name("HyperX Virtual Surround"));
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("routed-apps.txt");
    fs::write(&legacy, "\u{feff}Example\r\nstill-offline\r\n").unwrap();
    let fake = Fake::new();
    *fake.routes.borrow_mut() = ["silent".into(), "silent".into()];
    let state = Journal::open(dir.path()).unwrap();
    state.recover_legacy(std::slice::from_ref(&fake), &BTreeSet::from(["silent".into()])).unwrap();
    assert_eq!(*fake.routes.borrow(), ["", ""]);
    assert_eq!(fs::read_to_string(legacy).unwrap(), "still-offline\r\n");
}
