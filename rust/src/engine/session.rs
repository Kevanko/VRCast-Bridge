//! Single owner of the media clock. Replacing a producer drops its entire
//! bounded pipe before granting the new producer permission to publish.

use std::{
    collections::VecDeque,
    future::pending,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{MissedTickBehavior, interval, sleep_until},
};
use tokio_util::task::AbortOnDropHandle;

use super::{
    Action, Command, Event, Shared, ffmpeg::{self, Features},
    hls::Segmenter,
    output::{self, Outputs},
    producer::{self, Failures, Handoff, Loop, Message, Producer, Setup, Source, Still},
    profile::{self, Encoder, Limits, Profile, level, number, speed},
    screen::{self, Audio, Visibility},
    transport::{AUDIO_TICKS, Frame, Mux, TICKS},
};

enum Signal {
    Features(u64, Features),
    Hardware(u64, Encoder),
    Standby(u64, Result<Still>),
    FirstStill(u64, Frame),
    Paused(u64, Result<Still>),
    Hot(u64, bool),
    Window(u64, Visibility),
}

type Worker = AbortOnDropHandle<()>;
const PREROLL_SECONDS: f64 = 1.8;
const LOCAL_REPEAT_CAP: Duration = Duration::from_millis(950);

// At this point the outgoing video has already passed the planned cut.
// The old first frame can never be published. Stop measuring a stalled
// local open while there is still room for a warm seek and the next item.
fn retry_before_preroll(plan:Handoff, time:i64, source:&Source, tempo:f64) -> bool {
    let late = time - plan.target;
    if plan.attempt != 0 || late < TICKS / 4 || !source.local_clip() { return false; }
    let Some(end) = source.duration() else { return false; };
    // The pending position is the file time at the old target. Continue
    // in the active producer's time base, even during a speed change.
    let remaining = end - source.position() - late as f64 / TICKS as f64 * tempo;
    remaining <= PREROLL_SECONDS * tempo && remaining > LOCAL_REPEAT_CAP.as_secs_f64() * tempo + 0.15
}

// Three adjacent media-clock samples. A fixed startup offset, a single
// delayed timer and a producer already catching up are not overload.
#[derive(Default)]
struct EncoderPressure {
    previous: Option<(f64,i64,i64)>,
    rising: u8,
}

impl EncoderPressure {
    fn observe(&mut self, lag:f64, video:i64, audio:i64) -> bool {
        // A missing picture track can temporarily stall the FFmpeg
        // interleaver. Leave that fault to the dedicated IDR recovery.
        let growing=self.previous.replace((lag,video,audio)).is_some_and(|(last,v,a)|
            video>v && audio>a && (video-audio).abs()<TICKS/10 && lag-last>0.025);
        self.rising=if growing {self.rising.saturating_add(1)} else {0};
        self.rising>=2 && lag>=0.15
    }

    fn needs_fps_cap(&self, lag:f64, profile:Profile) -> bool {
        profile.encoder==Encoder::Cpu && profile.light && profile.height>=1080 && profile.fps>30
            && self.rising>=3 && lag>=0.25
    }

    fn can_finish_cut(remaining:f64, queued:bool, lead:Duration) -> bool {
        // A scheduled CPU downshift must clear before the next item needs
        // its encoder. Otherwise it blocks prefetch, starts another poster
        // encoder and replaces only the last few frames of the current clip.
        // Reserve one health tick for frame rounding and dispatch.
        remaining >= 2. && (!queued || remaining >= PREROLL_SECONDS + lead.as_secs_f64() + 0.25)
    }
}

#[test]
fn a_late_cpu_spike_does_not_displace_the_next_clip() {
    let lead=Duration::from_millis(1100);
    // At 9.7 s of a 12 s clip the next decoder needs to start in 0.5 s.
    assert!(!EncoderPressure::can_finish_cut(12.-9.7,true,lead));
    assert!(EncoderPressure::can_finish_cut(12.-8.5,true,lead));
    assert!(EncoderPressure::can_finish_cut(12.-9.7,false,lead));
    assert!(!EncoderPressure::can_finish_cut(1.9,false,lead));
}

#[test]
fn encoder_pressure_distinguishes_drift_from_cold_open_and_recovery() {
    let mut samples=EncoderPressure::default();
    for (i,lag) in [0.21,0.22,0.20,0.21,0.58,0.41,0.12,0.00,0.02,0.05,0.08,0.01].into_iter().enumerate() {
        let t=i as i64*TICKS/4;
        assert!(!samples.observe(lag,t,t));
    }
    assert!(!samples.observe(0.10,270000,271000));
    assert!(samples.observe(0.18,285000,286000));
    assert!(!samples.observe(0.14,309000,310000));
    for elapsed in 1..=4 {
        assert!(!samples.observe(0.14+elapsed as f64*0.08,309000,310000+elapsed*15000));
    }
    let high=Profile{height:1080,fps:60,encoder:Encoder::Cpu,remote:false,bitrate:4200,light:true};
    for (i,lag) in [0.08,0.12,0.18,0.22,0.29,0.30,0.40,0.48,0.55,0.25].into_iter().enumerate() {
        let t=400000+i as i64*17000;
        samples.observe(lag,t,t+100);
        assert_eq!(samples.needs_fps_cap(lag,high),matches!(i,4|8));
        for other in [Profile{fps:30,..high},Profile{height:720,..high},Profile{light:false,..high},
            Profile{encoder:Encoder::Nvenc,..high}] {
            assert!(!samples.needs_fps_cap(lag,other));
        }
    }
}

#[derive(Default)]
struct Quality {
    freezes: u64,
    freeze_seconds: f64,
    freeze: Option<Instant>,
    corrections: u64,
    handoff_retries: u64,
    handoff_ready_ms: Option<u64>,
    local_lead: Option<(Instant,Duration)>,
    handoff_applied: u64,
    handoff_deferred: u64,
    manual_restarts: u64,
    concurrent_fallbacks: u64,
    video_gaps: u64,
    video_repairs: u64,
    covered_frames: u64,
    slow: u64,
    worst_ratio: Option<f64>,
    max_lag: f64,
    lag_spells: u32,
    pressure: EncoderPressure,
    last_change: Option<Instant>,
    last_pressure: u64,
    rate_change: Option<Instant>,
    last_unstable: Option<Instant>,
    events: VecDeque<Value>,
}

impl Quality {
    fn remember_local_miss(&mut self, lead:Duration) {
        // The lifetime retry counter includes network sources. Only a
        // second nearby local miss justifies a longer cut or less CPU.
        let repeat=self.local_lead.is_some_and(|(at,_)|at.elapsed()<Duration::from_secs(45));
        let cap=if repeat {LOCAL_REPEAT_CAP} else {Duration::from_millis(650)};
        self.local_lead=Some((Instant::now(),lead.min(cap)));
    }

    fn handoff_lead(&self, local:bool) -> Duration {
        let base=Duration::from_millis(300);
        match self.local_lead {
            Some((at,lead)) if local && at.elapsed()<Duration::from_secs(45)=>lead.max(base),
            _=>base,
        }
    }

    fn local_retry_lead(&self, measured:Duration, remaining:f64, tempo:f64) -> Duration {
        // A single cold subtitle/font load can take much longer than a
        // warm retry. Do not spend the last editable part of a short clip
        // waiting for an already prepared IDR. Keep the full measurement
        // when there is time for another cut, or after repeated misses.
        let warm = self.handoff_lead(true);
        if remaining < (measured.as_secs_f64() + 0.5) * tempo + 0.15 {
            measured.min(warm)
        } else {
            measured
        }
    }

    fn cpu_rate_doubling(active:Option<Profile>,requested:Profile) -> bool {
        requested.encoder==Encoder::Cpu && requested.height>=1080 && requested.fps>=60
            && active.is_some_and(|p|p.encoder==Encoder::Cpu && p.height>=1080 && p.fps<=30)
    }

    fn prepare_light(&self,local:bool,profile:Profile,automatic:bool,active:Option<Profile>) -> bool {
        if !automatic || profile.encoder!=Encoder::Cpu || profile.light
            || profile.height<1080 || profile.fps<60 {return false;}
        let lead=self.handoff_lead(local);
        // A single slow seek is capped at 650 ms. With repeated local
        // misses, doubling 1080p frame rate can drain the viewer buffer
        // even when the new IDR arrived on time. Avoid a second cold
        // encoder on the same busy CPU. Keep the requested FPS and rate.
        lead>=Duration::from_millis(780)
            || (lead>Duration::from_millis(650) && Self::cpu_rate_doubling(active,profile))
    }

    fn transition_lead(&self,local:bool,active:Option<Profile>,requested:Profile)->Duration {
        let lead=self.handoff_lead(local);
        // A seek into a higher frame rate may cost more than the earlier
        // low-resolution samples. While a busy CPU is still serving 1080p30,
        // a missed 60 Hz cut would repeat the expensive seek on that same
        // core. Only extend a cut with recent evidence of local contention.
        if local && lead>=Duration::from_millis(650) && requested.light
            && Self::cpu_rate_doubling(active,requested)
        {
            return lead.max(Duration::from_millis(1300));
        }
        // A downshift still has to decode from the preceding keyframe
        // while the heavy rendition is on air. Once CPU overload has
        // already forced light mode, avoid two simultaneous cold seeks
        // even if the last *missed* edit just aged out of the estimator.
        if local && requested.encoder==Encoder::Cpu && requested.light
            && (requested.height<=720 || requested.fps<=30)
            && active.is_some_and(|p|p.encoder==Encoder::Cpu && p.light && p.height>=1080 && p.fps>=60)
        {
            lead.max(Duration::from_millis(1100))
        }else{lead}
    }

    fn note(&mut self, kind: &str, detail: &str) {
        if self.events.len() >= 12 { self.events.pop_front(); }
        self.events.push_back(json!({"kind":kind,"detail":detail,"at":chrono::Utc::now().timestamp_millis()}));
    }
}

/// The encoder can keep delivering AAC after its picture track has stopped.
/// A separate loop supplies only H.264. The original AAC clock keeps running.
struct PictureGap {
    last: i64,
    cover: Loop,
    attempted: bool,
}

struct Session {
    state: Arc<Shared>,
    signals: mpsc::UnboundedSender<Signal>,
    settings: Value,
    hardware: Encoder,
    gpu_failed: bool,
    features: Features,
    limits: Limits,
    audio: Audio,
    outputs: Outputs,
    hls: Segmenter,
    mux: Mux,
    audio_tail: Option<Frame>,
    join_audio: bool,
    origin: Option<Instant>,
    last_emit: Option<Instant>,
    picture_gap: Option<PictureGap>,
    wanted: Option<Source>,
    next: Option<Source>,
    playing: Option<Producer>,
    pending: Option<Producer>,
    preroll: Option<Producer>,
    frame: Option<(i64, Frame)>,
    advanced: bool,
    started: Option<Instant>,
    // The selection can change while its first picture is still pending.
    // Retain the outgoing presentation clock, including any hot speed edit.
    outgoing_clock: Option<(f64, Instant)>,
    paused: bool,
    frozen_source: Option<Source>,
    first_still_pts: Option<i64>,
    revision: u64,
    standby: Option<Still>,
    still: Option<Loop>,
    still_generation: u64,
    build: Option<Worker>,
    freeze: Option<Worker>,
    pause_started: Option<Instant>,
    controls: Option<Worker>,
    window: Option<Worker>,
    probe: Option<Worker>,
    encoder_probe: Option<Worker>,
    executable: Option<(PathBuf,u64,Option<SystemTime>)>,
    tool_revision: u64,
    probed: bool,
    source_failures: Failures,
    quality: Quality,
    retry: Option<Instant>,
    last_check: Instant,
    last_ready: (bool, bool, bool, bool),
    last_segment_ms: u64,
    standby_error: String,
    last_error: String,
    queue_issue: Option<&'static str>,
}

async fn read(slot: &mut Option<Producer>) -> Message {
    if let Some(producer) = slot {
        producer.receiver.recv().await
            .unwrap_or_else(|| Message::Error("Компонент эфира неожиданно остановился.".into(), false))
    } else {
        pending().await
    }
}

pub(super) async fn run(state: Arc<Shared>, settings: Value, mut commands: mpsc::Receiver<Command>) {
    let (signals, mut events) = mpsc::unbounded_channel();
    let mut session = Session {
        outputs: Outputs::new(state.transport.clone()),
        hls: Segmenter::new(state.hls.clone()),
        state, settings, signals,
        hardware: Encoder::Cpu, gpu_failed: false, features: Features::default(),
        limits: Limits::default(), audio: Audio::default(), mux: Mux::default(),
        audio_tail: None, join_audio: false,
        origin: None, last_emit: None, picture_gap: None, wanted: None, next: None, playing: None, pending: None,
        preroll: None, frame: None, advanced: false, started: None, outgoing_clock: None, paused: false, frozen_source: None,
        first_still_pts: None, revision: 0,
        standby: None, still: None, still_generation: 0, build: None, freeze: None, pause_started: None,
        controls: None, window: None, probe: None, encoder_probe: None,
        executable: None, tool_revision: 0, probed: false,
        source_failures: Failures::default(), quality: Quality::default(),
        retry: None, last_check: Instant::now(), last_ready: (false, false, false, false), last_segment_ms: 0,
        standby_error: String::new(), last_error: String::new(), queue_issue:None,
    };
    session.state.hls.configure(&session.settings);
    session.prepare();
    session.publish_status(true);
    #[cfg(windows)]
    Audio::restore(&session.state.tools).await;
    let mut health = interval(Duration::from_millis(250));
    health.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let due = session.due();
        let wake = due.unwrap_or_else(Instant::now);
        // A scheduled file replacement is committed by emit() at the
        // matching old picture, never by a racing wall-clock timer.
        let accept_first=session.playing.is_none()
            || session.pending.as_ref().is_none_or(|p|p.handoff.is_none());
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break; };
                if matches!(command.action, Action::Shutdown) {
                    commands.close();
                    let state = session.state.clone();
                    drop(session);
                    state.preview.close();
                    state.monitor.close();
                    let _ = command.done.send(Ok(()));
                    return;
                }
                let result = session.action(command.action);
                session.publish_status(true);
                let _ = command.done.send(result);
            }
            incoming = read(&mut session.pending), if accept_first => {
                if matches!(&incoming, Message::First(..)) {
                    #[cfg(all(test,windows))]
                    if let Some(deadline)=session.window_hold() {
                        println!("CAPTURE_SETTLE remaining_us={} late_us={}",
                            deadline.saturating_duration_since(Instant::now()).as_micros(),
                            Instant::now().saturating_duration_since(deadline).as_micros());
                    }
                    session.finish_outgoing_audio().await;
                }
                session.arrival(incoming);
            },
            packet = read(&mut session.playing), if session.frame.is_none() => session.next_frame(packet),
            Some(signal) = events.recv() => session.signal(signal),
            _ = sleep_until(wake.into()), if due.is_some() => session.emit(),
            _ = health.tick() => session.tick(),
        }
    }
    session.state.preview.close();
    session.state.monitor.close();
}

impl Session {
    fn profile(&self) -> Profile {
        let encoder = if self.gpu_failed { Encoder::Cpu } else { self.hardware };
        Profile::from_settings(&self.settings, encoder, self.limits)
    }

    fn setup(&self) -> Setup {
        let profile=self.profile();
        Setup {
            planned_cut:false,
            pacing:ffmpeg::Pacing::Normal,
            library:self.state.library.clone(),
            tools: self.state.tools.clone(),
            profile,
            concurrent_gpu:profile.encoder!=Encoder::Cpu && self.playing.as_ref()
                .is_some_and(|p|p.published && p.profile.encoder==profile.encoder),
            features: self.features,
            settings: self.settings.clone(),
            audio: self.audio.clone(),
        }
    }

    fn event(&self, event: Event) { let _ = self.state.events.send(event); }

    fn prepare(&mut self) {
        let tools = &self.state.tools;
        self.outputs.configure(tools, &self.settings);
        let path=tools.path("ffmpeg");
        let executable=path.metadata().ok().filter(|m|m.is_file())
            .map(|m|(path,m.len(),m.modified().ok()));
        // The installer can add FFmpeg after startup, replace an incomplete
        // file in place, or supersede an older copy found on PATH. Never
        // reuse a failed hardware or filter probe for a different build.
        if self.executable!=executable {
            self.executable=executable;
            self.tool_revision=self.tool_revision.wrapping_add(1);
            self.still_generation=self.still_generation.wrapping_add(1);
            self.build=None;
            self.probe=None;
            self.encoder_probe=None;
            self.probed=false;
            self.hardware=Encoder::Cpu;
            self.gpu_failed=false;
            self.features=Features::default();
            self.standby_error.clear();
        }
        if self.executable.is_none() { return; }
        let revision=self.tool_revision;
        let p=self.profile();
        if !self.probed && self.probe.is_none() {
            let tx = self.signals.clone();
            let tools = tools.clone();
            self.probe = Some(abort_on_drop(tokio::spawn(async move {
                let _ = tx.send(Signal::Features(revision, Features::detect(&tools).await));
            })));
        }
        if self.encoder_probe.is_none() && profile::gpu_allowed(&self.settings) {
            let tx = self.signals.clone();
            let tools = tools.clone();
            self.encoder_probe = Some(abort_on_drop(tokio::spawn(async move {
                let _ = tx.send(Signal::Hardware(revision, ffmpeg::detect_encoder(&tools).await));
            })));
        }
        if !self.standby.as_ref().is_some_and(|s| s.compatible(p))
            && self.build.is_none()
        {
            self.still_generation += 1;
            let generation = self.still_generation;
            let tx = self.signals.clone();
            let tools = tools.clone();
            let features = self.features;
            self.build = Some(abort_on_drop(tokio::spawn(async move {
                let result = Still::build(&tools, p, features, ffmpeg::STANDBY).await;
                let _ = tx.send(Signal::Standby(generation, result));
            })));
        }
    }

    fn elapsed(&self) -> f64 {
        self.elapsed_at(self.playhead(Instant::now()))
    }

    fn playhead(&self, now:Instant) -> Instant {
        // A running encoder can be well behind the session clock. Never
        // bookmark pictures that have not yet left the publisher. Keep
        // sub-frame motion while the next frame is still on schedule.
        if let (Some(epoch),Some(last),Some(active),Some(source))=
            (self.origin,self.mux.video,&self.playing,&self.wanted)
            && active.published && self.still.is_none() && source.duration().is_some()
            && active.source.id()==source.id()
            && let Some(end)=epoch.checked_add(Duration::from_secs_f64(
                last.saturating_add(active.profile.frame_ticks()).max(0) as f64/TICKS as f64))
        {
            return now.min(end);
        }
        now
    }

    fn elapsed_at(&self,at:Instant) -> f64 {
        let Some(source) = &self.wanted else { return 0.; };
        let duration = self.started.map_or(0., |start| at.saturating_duration_since(start).as_secs_f64());
        let tempo = self.playing.as_ref().map_or_else(|| speed(&self.settings), |active|active.tempo);
        (source.position() + duration * tempo).min(source.duration().unwrap_or(f64::MAX))
    }

    fn clock(&self) -> i64 {
        self.origin.map_or(0, |time| (time.elapsed().as_secs_f64() * TICKS as f64).round() as i64)
    }

    fn target(&mut self, p: Profile, continuous_queue:bool) -> i64 {
        self.origin.get_or_insert_with(Instant::now);
        // Keep a single monotonic epoch through source and encoder changes.
        // Never add a per-handoff safety margin, which accumulates as delay.
        self.mux.next_source(self.clock(),p.frame_ticks(),continuous_queue)
    }

    fn fallback(&mut self) {
        if self.pending.as_ref().and_then(|p|p.poster_deadline).is_some_and(|t|t>Instant::now()) {
            return;
        }
        if self.playing.is_none() && let Some(cache) = self.standby.clone() {
            self.still = Some(cache.start(self.target(cache.profile,false)));
        }
    }

    fn clear_playing(&mut self) {
        self.outgoing_clock = None;
        self.picture_gap = None;
        self.finish_freeze();
        self.playing = None;
        self.frame = None;
    }

    fn finish_freeze(&mut self) {
        if let Some(start) = self.quality.freeze.take() {
            self.quality.freezes += 1;
            self.quality.freeze_seconds += start.elapsed().as_secs_f64();
            self.quality.note("freeze", "Восстановлен непрерывный поток кадров.");
        }
    }

    fn guard_silence(&mut self) {
        if self.playing.is_none() || self.pending.is_some() || self.paused || self.quality.freeze.is_some() {
            return;
        }
        let Some(last) = self.last_emit else { return; };
        let Some(cache) = self.standby.as_ref() else { return; };
        let silent = last.elapsed().as_secs_f64();
        if silent < 0.65 { return; }
        // Cover a stalled origin instead of starving the viewers for the
        // entire reconnect timeout. Fill the uncommitted timestamps and keep
        // listening for a fresh IDR from the original encoder.
        let position = self.elapsed_at(self.playhead(last));
        if let Some(source) = &mut self.wanted { source.seek(position); }
        self.started = None;
        self.frame = None;
        self.picture_gap = None;
        self.quality.freeze = Some(last);
        self.still = Some(cache.start(self.mux.next(cache.profile.frame_ticks())));
        self.publish_status(true);
    }

    fn invalidate(&mut self) {
        self.queue_issue=None;
        self.join_audio=false;
        self.revision = self.revision.wrapping_add(1);
        self.controls = None;
        self.window = None;
        self.retry = None;
        self.freeze = None;
        self.pause_started = None;
        self.first_still_pts = None;
        self.preroll = None;
        self.pending = None;
    }

    fn stop(&mut self) {
        self.audio_tail=None;
        self.invalidate();
        self.clear_playing();
        self.started = None;
        self.wanted = None;
        self.next = None;
        self.advanced = false;
        self.paused = false;
        self.frozen_source = None;
        self.limits = Limits::default();
        self.gpu_failed = false;
        self.state.preview.close();
        self.state.monitor.broadcast(false, false);
        self.prepare();
        self.fallback();
    }

    fn open(&mut self, source: Source, advanced: bool, preroll: Option<Producer>) {
        self.invalidate();
        self.state.monitor.broadcast(true, false);
        if self.playing.is_none() {
            self.outgoing_clock=None;
        } else if let (Some(anchor),Some(outgoing))=(self.started,&self.wanted) {
            self.outgoing_clock=Some((outgoing.position(),anchor));
        }
        // Never continue showing a desktop after a switch away from screen.
        let leaving_screen=self.playing.as_ref().is_some_and(|p| p.source.capture().is_some())
            && source.capture().is_none();
        let local_cut=leaving_screen && self.quality.freeze.is_none() && self.still.is_none()
            && self.last_emit.is_some_and(|last|last.elapsed()<Duration::from_millis(100))
            && source.local_clip();
        if self.quality.freeze.is_some() || leaving_screen {
            self.clear_playing();
            if !local_cut { self.fallback(); }
        }
        self.advanced = advanced;
        self.paused = false;
        self.frozen_source = None;
        self.started = None;
        self.last_error.clear();
        #[cfg(windows)]
        if let Some(active)=self.playing.as_ref().filter(|old|old.published)
            && let Some(clock)=&active.window_clock
            && active.source.capture()==source.capture() {
            clock.observe.notify_one();
        }
        let mut incoming = preroll.unwrap_or_else(|| {
            let mut setup=self.setup();
            if local_cut {setup.pacing=ffmpeg::Pacing::CatchUp;}
            Producer::open(setup,source.clone())
        });
        incoming.opened = Instant::now();
        if local_cut {
            // The desktop and its queued frame are already gone. Let a
            // local IDR take the very next PTS instead of inserting a few
            // poster frames. A slow disk still gets a bounded fallback.
            incoming.poster_deadline=Some(incoming.opened+Duration::from_millis(280));
        }
        self.wanted = Some(source);
        self.pending = Some(incoming);
    }

    fn restart(&mut self) {
        if self.paused { return; }
        if let Some(mut source) = self.wanted.clone() {
            // A second edit supersedes an uncommitted cut, including one
            // whose target is now too close to the end of the video.
            if self.playing.is_some() && self.pending.as_ref().is_some_and(|p|p.handoff.is_some()) {
                self.pending=None;
            }
            // A missed local cut used to cost two cold opens on every
            // subsequent edit. Reuse the measured preparation time for
            // this session only, and never lengthen a near-end cut.
            let local=source.local_clip();
            let active=self.playing.as_ref().map(|p|p.profile);
            if self.quality.prepare_light(local,self.profile(),self.settings["autoQuality"]!=false,active) {
                #[cfg(test)]
                println!("ENCODER_PREPARE_LIGHT lead_ms={} fps={} height={} kbps={}",
                    self.quality.handoff_lead(local).as_millis(),self.profile().fps,self.profile().height,self.profile().bitrate);
                self.reduce_encoder_effort();
            }
            let lead=self.quality.transition_lead(local,active,self.profile());
            #[cfg(test)]
            let lead=if self.settings["fixtureLegacyDownshift"]==true {self.quality.handoff_lead(local)}else{lead};
            let lead=if source.duration().is_some_and(|end|
                end-self.elapsed()<lead.as_secs_f64()*self.playing.as_ref().map_or(1.,|p|p.tempo)+0.25
            ){Duration::from_millis(300)}else{lead};
            if self.timed_handoff(lead,0).is_some() {return;}
            if self.pending.is_none() && self.started.is_some()
                && let Some(active)=self.playing.as_ref()
                && active.published && active.source.id()==source.id()
                && source.duration().is_some_and(|d|d-self.elapsed()<0.5*active.tempo+0.15)
            {
                // There is no complete replacement window left. Preserve
                // the final pictures and pre-roll the successor with the
                // requested settings instead of replaying the outgoing tail.
                self.preroll=None;
                self.prefetch();
                return;
            }
            source.seek(self.elapsed());
            self.open(source, self.advanced, None);
        }
    }

    fn timed_handoff(&mut self, lead:Duration, attempt:u8) -> Option<()> {
        let mut source=self.wanted.clone()?;
        // A finite HTTP asset (including separate audio/video URLs) has
        // the same timeline as a local copy. Live inputs have no duration.
        let length=source.duration()?;
        let active=self.playing.as_ref()?;
        if !active.published || active.source.id()!=source.id()
            || self.quality.freeze.is_some() || self.pending.as_ref().is_some_and(|p|p.handoff.is_none())
            || self.still.is_some()
        {
            return None;
        }
        let step=active.profile.frame_ticks();
        let last=self.mux.video?;
        let ahead=(lead.as_secs_f64()*TICKS as f64).round() as i64;
        // A replacement is cut at an *outgoing video PTS*, not a wall
        // deadline. Include the current fraction of a frame, never old
        // backlog. Otherwise a 3 s late encoder has to encode those same
        // 3 s before it can even reach the switch to a cheaper profile.
        let backlog=self.clock()-last;
        let frames=(backlog.clamp(0,step)+ahead+step-1)/step;
        let target=last+frames*step;
        // Anchor to presentation instants. Measuring from encoder startup
        // instead can count an already scheduled standby frame as playback.
        let due=self.origin?.checked_add(Duration::from_secs_f64(target as f64/TICKS as f64))?;
        let mut position=source.position()+due.checked_duration_since(self.started?)?.as_secs_f64()*active.tempo;
        if active.tempo!=1. && speed(&self.settings)==1. {
            // Same phase alignment as the live setpts command on FFmpeg
            // builds where speed changes need a new encoder.
            let fps=f64::from(self.profile().fps);
            position=(position*fps).round()/fps;
        }
        if position+0.15>=length { return None; }
        source.seek(position);
        self.invalidate();
        self.last_error.clear();
        let mut setup=self.setup();
        setup.planned_cut=true;
        if backlog>TICKS/5 && source.local_clip() {
            // Return up to 300 ms of pacing headroom to a late stream.
            // The new producer must still emit every original PTS.
            setup.pacing=ffmpeg::Pacing::CatchUp;
        }
        let mut incoming=Producer::open(setup,source);
        if attempt==0 {self.quality.handoff_ready_ms=None;}
        incoming.handoff=Some(Handoff{
            target,attempt,
            #[cfg(test)]
            release:(attempt==0).then(||self.settings["fixtureHandoffDelayMs"].as_u64()).flatten()
                .map(|ms|Instant::now()+Duration::from_millis(ms.min(3000))),
        });
        self.pending=Some(incoming);
        Some(())
    }

    fn defer_handoff(&mut self) {
        self.pending=None;
        self.quality.handoff_deferred+=1;
        // A failed reopen must not reset the running producer's time base
        // or strand the next item behind a dead HTTP request. Roll back only
        // unapplied track settings, keeping the desired profile for the queue.
        if let Some(active)=&self.playing && let Some(wanted)=&mut self.wanted
            && let Source::Queue{media,id,..}=&active.source
        {
            wanted.replace_tracks(id,&ffmpeg::tracks(media));
        }
        self.quality.note("handoff","Не удалось подготовить замену. Текущий ролик продолжает играть.");
        self.prefetch();
        self.publish_status(true);
    }

    fn replace_due(&mut self, time:i64) -> bool {
        let Some(pending)=self.pending.as_mut() else { return false; };
        let Some(plan)=pending.handoff else { return false; };
        if time<plan.target { return false; }
        #[cfg(test)]
        let read=if plan.release.is_some_and(|at|Instant::now()<at) {
            Err(mpsc::error::TryRecvError::Empty)
        } else {
            pending.receiver.try_recv()
        };
        #[cfg(not(test))]
        let read=pending.receiver.try_recv();
        let message=match read {
            Ok(message)=>message,
            Err(mpsc::error::TryRecvError::Empty)=>{
                if self.next.is_some() && self.playing.as_ref().is_some_and(|old|
                    retry_before_preroll(plan,time,&pending.source,old.tempo)
                ) {
                    #[cfg(test)]
                    println!("ENCODER_CUT stale_open waited_ms={} missed_ms={} retry_before_preroll=true",
                        pending.opened.elapsed().as_millis(),(time-plan.target)/90);
                    self.retry_handoff(plan);
                } else if time-plan.target>=3*TICKS {
                    self.defer_handoff();
                }
                return false;
            }
            Err(mpsc::error::TryRecvError::Disconnected)=>Message::Error("Источник остановился.".into(),false),
        };
        let Message::First(_,_,_,_,_,ready)=&message else {
            self.arrival(message);
            return false;
        };
        let prepared=ready.saturating_duration_since(pending.opened).as_millis() as u64;
        self.quality.handoff_ready_ms=Some(prepared);
        #[cfg(test)]
        println!("ENCODER_CUT fps={} height={} effort_light={} attempt={} waited_ms={} missed_ms={} ready_ms={prepared}",
            pending.profile.fps,pending.profile.height,pending.profile.light,plan.attempt,
            pending.opened.elapsed().as_millis(),(time-plan.target)/90);
        if time==plan.target {
            self.arrival(message);
            return true;
        }
        // A slow origin or a cold subtitle/font cache made this IDR
        // obsolete. Publishing it would replay both tracks. Keep the old
        // producer on air and request a later frame with a measured lead.
        // A newly selected origin may already have returned a usable IDR.
        // Keep that resolution for the retry, but keep the original position
        // and clock. Otherwise every retry fetches the same URL again.
        if let Message::First(_,_,_,_,Some(fresh),_)=message
            && let Some(Source::Queue{id,media,..})=&mut self.wanted
            && id.as_str()==pending.source.id() {
            *media=*fresh;
        }
        self.retry_handoff(plan);
        false
    }

    fn retry_handoff(&mut self, plan:Handoff) {
        let Some(pending)=self.pending.take() else {return;};
        let mut lead=(pending.opened.elapsed()+Duration::from_millis(130)).min(Duration::from_secs(3));
        if pending.source.local_clip() {
            let duration=pending.source.duration();
            self.quality.remember_local_miss(lead);
            // Reuse the fresh measurement for the retry that already needs
            // a new process. Waiting for in-flight pressure would require
            // another encoder to overlap the expensive rendition.
            let active=self.playing.as_ref().map(|p|p.profile);
            if plan.attempt<2 && self.quality.prepare_light(true,pending.profile,self.settings["autoQuality"]!=false,active) {
                self.reduce_encoder_effort();
            }
            if plan.attempt==0 && let Some(end)=duration && let Some(old)=&self.playing {
                lead=self.quality.local_retry_lead(lead,end-self.elapsed(),old.tempo);
            }
        }
        drop(pending);
        self.quality.handoff_retries+=1;
        if plan.attempt>=2 || self.timed_handoff(lead,plan.attempt+1).is_none() {
            self.defer_handoff();
        } else {
            self.publish_status(true);
        }
    }

    fn prefetch(&mut self) {
        if self.preroll.is_some() || self.pending.is_some() || self.paused || self.playing.is_none() { return; }
        let Some(next) = self.next.clone() else { return; };
        let Some(duration) = self.wanted.as_ref().and_then(Source::duration) else { return; };
        let remaining=(duration - self.elapsed()) / speed(&self.settings);
        if remaining <= PREROLL_SECONDS {
            let mut setup=self.setup();
            if remaining>=1.5 && setup.profile.encoder==Encoder::Cpu && setup.profile.light
                && next.local_clip()
            {
                setup.pacing=ffmpeg::Pacing::Preload;
            }
            self.preroll = Some(Producer::open(setup, next));
        }
    }

    fn pause(&mut self, position: f64, from_file: bool) -> Result<()> {
        let mut source = self.wanted.clone().context("Нет активного видео.")?;
        ensure!(matches!(source, Source::Queue { .. }), "Пауза доступна только в очереди.");
        source.seek(position);
        // A newly selected file can still be opening while the previous
        // source (possibly a window) is the last GOP in the public buffer.
        // Only freeze that GOP if it belongs to the confirmed current file.
        let gop = if !from_file && self.pending.is_none() && self.still.is_none()
            && self.playing.as_ref().is_some_and(|p|p.published && p.source.id() == source.id())
        {
            self.hls.last_gop()
        } else { None };
        self.invalidate();
        self.clear_playing();
        self.started = None;
        self.paused = true;
        self.wanted = Some(source.clone());
        // Do not flash the standby logo while extracting the paused picture.
        // Readers have a short jitter buffer; backfill exactly the missing
        // timestamps once the frozen loop is available.
        self.pause_started = Some(Instant::now());
        let setup = self.setup();
        let tx = self.signals.clone();
        let revision = self.revision;
        self.freeze = Some(abort_on_drop(tokio::spawn(async move {
            let first = tx.clone();
            let result = producer::frozen(setup, source, gop, from_file,move |frame| {
                let _ = first.send(Signal::FirstStill(revision,frame));
            }).await;
            let _ = tx.send(Signal::Paused(revision, result));
        })));
        Ok(())
    }

    fn configure(&mut self, config: Value, retry_fps:bool) -> Result<()> {
        let old_profile = self.profile();
        let old_position = self.elapsed();
        let old_speed = speed(&self.settings);
        let old_volume = level(&self.settings);
        if old_volume!=level(&config) {self.audio_tail=None;}
        let selected = self.wanted.as_ref().and_then(Source::capture).cloned();
        let gain_restart = selected.as_ref().is_some_and(|s| screen::gain_restart(s,&self.settings,&config));
        let controls_changed = ["captureVolume","localAppVolume","muteLocalApp"].into_iter()
            .any(|k| self.settings[k] != config[k]);
        if controls_changed || gain_restart || old_volume!=level(&config) {
            for producer in self.playing.iter_mut().chain(self.pending.iter_mut()) {
                producer.audio_unchanged=false;
            }
        }
        let quality_changed = ["quality", "fps", "mediaQuality", "mediaFps", "encoderMode", "outputMode", "videoBitrate", "autoQuality"]
            .iter().any(|k| self.settings[*k] != config[*k]);
        if quality_changed {
            // Explicit edits always remove resolution/rate caps. Retain the
            // cheaper x264 preset on the same overloaded CPU for this show.
            let light=self.limits.light && config["autoQuality"]!=false
                && config["encoderMode"]==self.settings["encoderMode"];
            self.limits=Limits{light,..Limits::default()};
        }else if retry_fps {
            // Selecting the saved 60 FPS again is intentional. Keep all
            // independent channel and resolution limits intact.
            self.limits.max_fps=None;
        }
        let changed_route = ["activeServerId", "remotePushUrl", "remoteBindAddress"]
            .iter().any(|k| self.settings[*k] != config[*k]);
        if quality_changed || changed_route {
            self.limits.uplink = None;
            self.quality.last_pressure = if changed_route { 0 } else { self.outputs.remote_stats().congestion };
            self.quality.rate_change = None;
            self.quality.last_unstable = None;
        }
        if self.settings["encoderMode"] != config["encoderMode"] { self.gpu_failed = false; }
        self.settings = config;
        *self.state.settings.write().unwrap_or_else(|e| e.into_inner()) = self.settings.clone();
        self.state.hls.configure(&self.settings);
        self.state.monitor.configure(&self.settings);
        self.prepare();
        if self.paused {
            if !self.profile().same_encoding(old_profile) { self.pause(old_position, true)?; }
            return Ok(());
        }
        if self.wanted.is_none() { return Ok(()); }
        let new_speed = speed(&self.settings);
        let new_volume = level(&self.settings);
        let tempo = (new_speed != old_speed).then_some(new_speed);
        let volume = (new_volume != old_volume).then_some(new_volume);
        if !old_profile.same_encoding(self.profile()) || gain_restart {
            self.restart();
        } else if let Some(selected) = selected {
            if controls_changed {
                let mut live = self.settings.clone();
                screen::apply_selection(&mut live,&selected);
                self.audio.adjust(&live);
            }
        } else if tempo.is_some() || volume.is_some() {
            self.preroll = None;
            if self.pending.is_none() && self.controls.is_none()
                && let Some(control) = self.playing.as_ref().and_then(|p| p.control)
            {
                let revision = self.revision;
                let tx = self.signals.clone();
                let fps=self.profile().fps;
                self.controls = Some(abort_on_drop(tokio::spawn(async move {
                    let ok = control.apply(tempo, volume, fps).await.is_ok();
                    let _ = tx.send(Signal::Hot(revision, ok));
                })));
            } else {
                self.restart();
            }
        }
        Ok(())
    }

    fn start(&mut self, source: Source, advanced:bool) -> Result<()> {
        ensure!(self.state.tools.path("ffmpeg").is_file(), "FFmpeg ещё не установлен.");
        self.next = None;
        self.source_failures = Failures::default();
        if self.wanted.is_none() { self.quality = Quality::default(); self.prepare(); }
        self.open(source, advanced, None);
        Ok(())
    }

    fn recover_video(&mut self, revision:u64) -> Result<()> {
        ensure!(self.wanted.is_some(), "Нет активного видео.");
        ensure!(revision == self.revision, "Источник уже изменился.");
        ensure!(self.pending.as_ref().is_none_or(|p|p.opened.elapsed() >= Duration::from_secs(3)),
            "Видео уже запускается.");
        if self.paused {
            // Re-extract the selected picture without starting playback.
            self.pause(self.elapsed(),true)?;
        } else {
            // Keep the session clock, mux, outputs, route, next item and the
            // last working encoder until a complete replacement IDR arrives.
            // Finite sources switch on the exact next scheduled cut.
            self.restart();
            ensure!(self.pending.is_some(), "Ролик уже заканчивается.");
        }
        self.quality.manual_restarts += 1;
        self.quality.note("video-restart","Запрошен перезапуск видео без смены ссылки.");
        Ok(())
    }

    fn action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Play(source) => self.start(source,false)?,
            Action::Advance(source) => {
                ensure!(self.wanted.is_none(),"Выбран другой источник.");
                self.start(source,true)?;
            }
            Action::Screen => {
                screen::validate(&self.settings)?;
                self.start(Source::Screen(screen::selection(&self.settings)),false)?;
            }
            Action::Next(next) => {
                self.next = next;
                self.preroll = None;
                self.prefetch();
            }
            Action::Tracks(id, selection) => {
                self.state.monitor.replace_tracks(&id,&selection);
                if self.next.as_mut().is_some_and(|s|s.replace_tracks(&id,&selection)) {
                    self.preroll = None;
                }
                if self.wanted.as_mut().is_some_and(|s|s.replace_tracks(&id,&selection)) {
                    if self.paused { self.pause(self.elapsed(),true)?; }
                    else { self.restart(); }
                }
                self.prefetch();
            }
            Action::Pause if !self.paused => self.pause(self.elapsed(), false)?,
            Action::Resume if self.paused => {
                if let Some(source) = self.wanted.clone() { self.open(source, self.advanced, None); }
            }
            Action::Pause | Action::Resume => {}
            Action::RecoverVideo(revision) => self.recover_video(revision)?,
            Action::Seek(position) => {
                let mut source = self.wanted.clone().context("Нет активного видео.")?;
                ensure!(source.duration().is_some(), "У прямого эфира нет перемотки.");
                source.seek(position);
                if self.paused { self.pause(position, true)?; } else { self.open(source, self.advanced, None); }
            }
            Action::Stop => self.stop(),
            Action::Configure(config,retry_fps) => self.configure(config,retry_fps)?,
            Action::Shutdown => unreachable!(),
        }
        Ok(())
    }

    fn same_capture(&self,incoming:&Producer)->Option<Profile> {
        self.playing.as_ref().filter(|old|
            old.published && old.source.capture().is_some() && old.source.capture()==incoming.source.capture()
            && self.still.is_none() && self.picture_gap.is_none() && !self.paused
        ).map(|old|old.profile)
    }

    // At a cut the exact AAC unit *before* the incoming IDR can still be in
    // the outgoing pipe. Allow one packet period per missing slot. Only use real
    // samples from the same capture or from the still-playing finite clip
    // being replaced by a manual choice. No replay, seek or mute bridging.
    async fn finish_outgoing_audio(&mut self) {
        let Some(incoming)=self.pending.as_ref() else {return;};
        let Some(old)=self.playing.as_ref() else {return;};
        if !old.audio_unchanged || !incoming.audio_unchanged {return;}
        let (profile,limit)=if let Some(profile)=self.same_capture(incoming) {
            (profile,Mux::capture_packet_limit(profile.frame_ticks()))
        } else if old.published && !self.advanced && incoming.handoff.is_none()
            && old.source.duration().is_some() && incoming.source.duration().is_some()
            && old.source.id()!=incoming.source.id() && !self.paused && self.still.is_none()
            && self.picture_gap.is_none() && self.quality.freeze.is_none()
            && self.last_emit.is_some_and(|t|t.elapsed()<Duration::from_millis(300)) {
            (incoming.profile,2)
        } else {return;};
        let target=self.mux.next_source(self.clock(),profile.frame_ticks(),false);
        let Some(slots)=self.mux.outgoing_audio_slots(target,limit) else {return;};
        let start=tokio::time::Instant::now();
        let deadline=start+Duration::from_secs_f64((slots.end-slots.start) as f64/TICKS as f64);
        let mut slot=slots.start;
        for _ in 0..6 {
            let Some(old)=self.playing.as_mut() else {break;};
            let (time,unit) = if let Some(frame)=self.frame.take() {frame}
                else if let Ok(Some(Message::Unit{frame,due}))=tokio::time::timeout_at(deadline,old.receiver.recv()).await {
                    (old.delta+due,frame)
                }
                else {break;};
            if unit.video {continue;}
            let Some(due)=self.mux.audio_slot(time) else {continue;};
            if due==slot {
                #[cfg(test)]
                println!("CAPTURE_AUDIO_CUT queued={time} slot={slot} target={target} waited_us={}",start.elapsed().as_micros());
                self.commit(slot,unit);
                slot+=AUDIO_TICKS;
                if slot<slots.end {continue;}
            }
            break;
        }
        #[cfg(all(feature="qa",not(test)))]
        if std::env::var("VRCAST_QA_LINKS").as_deref()==Ok("1") {
            println!("LINK_DRAIN first={} target={} remaining={} waited_us={} expired={}",
                slots.start,target,(slots.end-slot)/AUDIO_TICKS,start.elapsed().as_micros(),tokio::time::Instant::now()>=deadline);
        }
    }

    fn arrival(&mut self, message: Message) {
        #[cfg(all(test,windows))]
        let held=self.window_hold();
        let Some(mut incoming) = self.pending.take() else { return; };
        match message {
            #[cfg(windows)]
            Message::WindowClock(clock)=>{
                incoming.window_clock=Some(clock);
                self.pending=Some(incoming);
            }
            Message::First(frame, control, visibility, encoder, replacement, _) => {
                if let Some(new)=replacement && let Source::Queue{media,..}=&mut incoming.source {
                    // Keep the new transport addresses for reopens, seeks and
                    // track edits. Never persist a temporary URL in the queue.
                    *media=*new;
                    self.wanted=Some(incoming.source.clone());
                    self.quality.note("source-refresh","Получена новая ссылка на поток ролика.");
                }
                #[cfg(windows)]
                {incoming.first_input_pts=frame.pts;}
                if encoder!=incoming.requested_encoder {
                    incoming.profile.encoder=encoder;
                    self.quality.concurrent_fallbacks+=1;
                    self.quality.note("encoder","Второй кодировщик видеокарты недоступен. Для этого запуска выбран процессор.");
                }
                let handoff = incoming.handoff.take();
                #[cfg(all(feature="qa",not(test)))]
                if std::env::var("VRCAST_QA_LINKS").as_deref()==Ok("1") && incoming.source.duration().is_some() {
                    let queued=self.frame.as_ref().map(|(t,f)|(*t,f.video));
                    println!("LINK_CUT video={:?} audio={:?} next={queued:?} step={} planned={} auto={} active={}",
                        self.mux.video,self.mux.audio,incoming.profile.frame_ticks(),handoff.is_some(),
                        self.advanced,self.playing.is_some());
                }
                self.join_audio=(self.advanced || handoff.is_some()) && self.still.is_none()
                    && incoming.source.duration().is_some() && self.audio_tail.is_some();
                if !self.join_audio {self.audio_tail=None;}
                let same_capture=self.same_capture(&incoming);
                let target=if let Some(plan)=handoff && self.playing.is_some() {
                    plan.target
                } else {
                    // Finish the outgoing picture at its own cadence. The new
                    // period starts at the incoming IDR, including 60 -> 30.
                    let continuous=self.advanced && self.still.is_none() && incoming.source.duration().is_some()
                        && self.last_emit.is_some_and(|t|t.elapsed()<Duration::from_millis(300));
                    // A change from a 30 Hz poster to a 60 Hz live source
                    // must not cut the last still short and reuse an AAC
                    // slot that was already sent as silence.
                    let outgoing=self.still.as_ref().map(Loop::profile).or(same_capture);
                    let next=self.target(outgoing.unwrap_or(incoming.profile),continuous);
                    #[cfg(test)]
                    if continuous && self.clock()-next>TICKS/10 {
                        println!("ENCODER_JOIN lag_ms={} video_step={} audio_phase={}",
                            (self.clock()-next)*1000/TICKS,next-self.mux.video.unwrap_or(next),
                            next-self.mux.audio.unwrap_or(next));
                    }
                    next
                };
                #[cfg(all(feature="qa",not(test)))]
                if incoming.source.capture().is_some() && std::env::var("VRCAST_QA_LIVE_SOURCES").as_deref()==Ok("1") {
                    println!("LIVE_SWITCH video={:?} audio={:?} target={target} incoming={} lag_ms={}",
                        self.mux.video,self.mux.audio,frame.pts,(self.clock()-target)/90);
                }
                #[cfg(test)]
                if self.still.is_some() && incoming.source.capture().is_some() {
                    println!("CAPTURE_ONSET video={:?} audio={:?} target={target} nearest_available={:?}",
                        self.mux.video,self.mux.audio,self.mux.audio_slot(target));
                }
                #[cfg(test)]
                if incoming.source.capture().is_some() && self.playing.is_some() {
                    #[cfg(windows)]
                    println!("CAPTURE_GUARD waiting={} remaining_ms={}",
                        held.is_some(),held.map_or(0,|t|t.saturating_duration_since(Instant::now()).as_millis()));
                    let queued=self.frame.as_ref().map(|(t,f)|(*t,f.video));
                    println!("CAPTURE_CUT previous_v={:?} previous_a={:?} queued={queued:?} target={target} incoming_pts={}",
                        self.mux.video,self.mux.audio,frame.pts);
                    if let (Some(old),Some(last))=(&self.playing,self.mux.video) {
                        println!("CAPTURE_CLOCK outgoing_frame={} queue_late_us={} wall_us={}",
                            (last-old.delta)/old.profile.frame_ticks(),(self.clock()-target)*1_000_000/TICKS,
                            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_micros());
                    }
                }
                if handoff.is_some() {
                    self.quality.handoff_applied+=1;
                    self.wanted=Some(incoming.source.clone());
                }
                incoming.delta = target - frame.pts;
                incoming.control = control;
                incoming.visibility = visibility;
                incoming.opened = Instant::now();
                self.clear_playing();
                self.still = None;
                self.frame = Some((target, frame));
                self.playing = Some(incoming);
                self.started=self.origin.and_then(|t|t.checked_add(Duration::from_secs_f64(target as f64/TICKS as f64)));
                self.last_emit = Some(Instant::now());
                self.quality.lag_spells = 0;
                self.quality.pressure=EncoderPressure::default();
                self.last_error.clear();
                self.publish_status(true);
                if self.advanced {
                    self.advanced = false;
                    if let Some(source) = &self.wanted { self.event(Event::Advanced(source.id().to_owned())); }
                }
                self.prefetch();
            }
            Message::Error(error, gpu) => self.failure(incoming, error, gpu),
            _ => self.failure(incoming, "Нет первого кадра.".into(), false),
        }
    }

    fn failure(&mut self, failed: Producer, error: String, gpu: bool) {
        let id = failed.source.id().to_owned();
        if gpu && !self.gpu_failed {
            self.gpu_failed = true;
            self.quality.note("encoder", "Ошибка видеокарты. Продолжаю на процессоре.");
            self.restart();
            self.publish_status(true);
            return;
        }
        if failed.handoff.is_some() && self.playing.is_some() {
            self.defer_handoff();
            return;
        }
        // A failed screen selection must not stop a previously playing video.
        if self.playing.is_some() && self.pending.is_none() {
            if let Some(previous) = &self.playing {
                let mut source = previous.source.clone();
                let (position,anchor)=self.outgoing_clock.take()
                    .unwrap_or_else(||(source.position(),previous.opened));
                source.seek(position);
                self.wanted = Some(source);
                self.started = Some(anchor);
                self.advanced = false;
            }
        } else if failed.source.capture().is_some() && let Some(delay)=self.source_failures.capture_retry() {
            self.fallback();
            self.retry = Some(Instant::now() + delay);
            self.last_error = error;
            self.publish_status(true);
            return;
        } else {
            self.stop();
        }
        self.last_error = error.clone();
        if !id.is_empty() {
            self.queue_issue=Some(match error.as_str() {
                producer::UNREACHABLE=>"timeout",
                producer::REJECTED|producer::AUTH_REQUIRED=>"denied",
                producer::RATE_LIMITED=>"limited",
                _=>"open",
            });
        }
        self.publish_status(true);
        self.event(Event::Failed(id, error));
    }

    fn next_frame(&mut self, message: Message) {
        #[cfg(windows)]
        if let Message::ReplaceCapture=message {
            // This signal is scoped to the current producer's own pipe.
            // Respect a pending user edit and the same retry limit as EOF.
            if self.pending.is_none() && !self.paused
                && let Some(old)=self.playing.as_ref().filter(|p|p.published)
                && let Some(window)=old.source.capture()
                && window["captureMode"]=="window"
                && self.wanted.as_ref().and_then(Source::capture)==Some(window)
                && self.source_failures.retry()
            {
                self.quality.note("capture-recovery","Восстанавливаю захват окна без остановки звука.");
                self.restart();
                self.publish_status(true);
            }
            return;
        }
        if let Message::Unit{frame:unit,due} = message {
            if self.quality.freeze.is_some() {
                if !unit.key { return; }
                let target = self.target(self.profile(),false);
                if let Some(source) = &mut self.playing { source.delta = target - unit.pts; }
                self.still = None;
                self.started = Some(Instant::now());
                self.last_emit = Some(Instant::now());
                self.finish_freeze();
                self.publish_status(true);
            }
            if let Some(source) = &self.playing {
                let time = source.delta + due;
                let last = if unit.video { self.mux.video } else { self.mux.audio };
                if last.is_none_or(|last| time > last) {
                    self.frame = Some((time, unit));
                }
            }
            return;
        }
        let Some(previous) = self.playing.take() else { return; };
        self.picture_gap = None;
        self.frame = None;
        if self.pending.as_ref().is_some_and(|p|p.handoff.is_some()) && matches!(message,Message::End) {
            // Metadata can overestimate a clip's duration. Never resurrect
            // a finished file or consume the intended successor's first IDR.
            self.pending=None;
        }
        if self.pending.is_some() {
            self.fallback();
            return;
        }
        match message {
            Message::End if matches!(previous.source, Source::Queue { .. }) => {
                let ended = previous.source.id().to_owned();
                if let Some(next) = self.next.take() {
                    let preroll = self.preroll.take();
                    self.open(next, true, preroll);
                    // Do not insert standby between two pre-rolled files.
                    // Give even an unprepared local file one short opening
                    // window. The health tick fills any longer wait.
                } else {
                    self.stop();
                    self.publish_status(true);
                    self.event(Event::Ended(ended));
                }
            }
            Message::Error(error, gpu) => self.failure(previous, error, gpu),
            _ => self.failure(previous, "Захват экрана остановился.".into(), false),
        }
    }

    fn signal(&mut self, event: Signal) {
        match event {
            Signal::Features(revision, features) if revision==self.tool_revision => {
                self.features = features;
                self.probed = true;
                self.probe = None;
            }
            Signal::Hardware(revision, encoder) if revision==self.tool_revision => {
                self.hardware = encoder;
                if encoder != Encoder::Cpu && self.wanted.is_some() && !self.gpu_failed && profile::gpu_allowed(&self.settings) {
                    self.restart();
                }
            }
            Signal::Standby(generation, result) if generation == self.still_generation => {
                self.build = None;
                match result {
                    Ok(still) => {
                        let p = self.profile();
                        if still.compatible(p) {
                            self.standby_error.clear();
                            self.standby = Some(still);
                            if !self.paused { self.fallback(); }
                        } else { self.prepare(); }
                    }
                    Err(error) => {
                        self.standby_error = error.to_string();
                        self.quality.note("standby", &self.standby_error);
                    }
                }
            }
            Signal::FirstStill(revision,frame) if self.paused && revision==self.revision => {
                // A fresh freeze needs only the complete first IDR to keep
                // the viewer supplied. Prepare the remainder of this very
                // same GOP concurrently. A seek on an existing pause already
                // has a picture, so it remains transactional until complete.
                if self.still.is_some() || self.freeze.is_none() { return; }
                let p=self.profile();
                self.origin.get_or_insert_with(Instant::now);
                let at=self.mux.next(p.frame_ticks());
                if self.clock()-at > TICKS/2 { return; }
                self.first_still_pts=Some(at);
                self.state.monitor.broadcast(true,true);
                self.write(at,frame);
                if let Some(silence)=self.standby.as_ref().and_then(Still::silence) {
                    self.write(at,silence);
                }
                return;
            }
            Signal::Paused(revision, result) if self.paused && revision == self.revision => {
                self.freeze = None;
                self.pause_started = None;
                let first=self.first_still_pts.take().filter(|at|self.mux.video==Some(*at) && self.still.is_none());
                match result {
                    Ok(still) => {
                        self.last_error.clear();
                        self.frozen_source = self.wanted.clone();
                        self.origin.get_or_insert_with(Instant::now);
                        self.still = if let Some(at)=first {
                            let mut cached=still.start(at);
                            cached.take();
                            Some(cached)
                        } else {
                            self.state.monitor.broadcast(true,true);
                            Some(still.start(self.mux.next(still.profile.frame_ticks())))
                        };
                    }
                    Err(error) => {
                        self.last_error = error.to_string();
                        self.quality.note("pause", &self.last_error);
                        // Failed paused seeks are transactional. Do not move
                        // the playhead away from the image viewers still see
                        // or clear the last good frame in the GPUI window.
                        if let Some(held) = self.frozen_source.clone() {
                            self.wanted = Some(held);
                        } else {
                            self.state.monitor.broadcast(true,true);
                            if self.still.is_none() { self.fallback(); }
                        }
                    }
                }
            }
            Signal::Hot(revision, ok) if revision == self.revision => {
                let mut anchor=self.playhead(Instant::now());
                let mut elapsed=self.elapsed_at(anchor);
                let tempo=speed(&self.settings);
                if ok && let Some(active)=self.playing.as_mut() && active.tempo!=tempo {
                    if tempo==1. && let (Some(epoch),Some(last))=(self.origin,self.mux.video)
                        && let Some(at)=epoch.checked_add(Duration::from_secs_f64(last as f64/TICKS as f64))
                        && let Some(delay)=anchor.checked_duration_since(at)
                    {
                        let fps=f64::from(active.profile.fps);
                        elapsed=((elapsed-delay.as_secs_f64()*active.tempo)*fps).round()/fps;
                        anchor=at;
                    }
                    active.tempo=tempo;
                    if let Some(source)=self.wanted.as_mut() { source.seek(elapsed); }
                    if self.started.is_some() { self.started=Some(anchor); }
                }
                self.controls = None;
                if !ok { self.restart(); }
            }
            Signal::Window(revision, visibility) if revision == self.revision => {
                self.window = None;
                if self.playing.as_ref().is_some_and(|p| p.visibility != visibility) && self.pending.is_none() {
                    self.restart();
                }
            }
            _ => return,
        }
        self.publish_status(true);
    }

    fn pending_pause_audio(&self) -> Option<i64> {
        if self.paused && self.freeze.is_some() && self.still.is_none() && self.standby.is_some() {
            self.mux.pause_silence()
        }else{None}
    }

    #[cfg(windows)]
    fn window_hold(&self)->Option<Instant> {
        let pending=self.pending.as_ref()?;
        let replacement=pending.window_clock.as_ref()?;
        let (time,picture)=self.frame.as_ref()?;
        if !picture.video || self.paused || self.still.is_some() {return None;}
        let active=self.playing.as_ref()?;
        let old=active.window_clock.as_ref()?;
        if !active.published || active.source.capture()!=pending.source.capture(){return None;}
        let step=active.profile.frame_ticks();
        let seq=(picture.pts-active.first_input_pts+step/2)/step;
        let due=self.origin?.checked_add(Duration::from_secs_f64((*time).max(0) as f64/TICKS as f64))?;
        old.hold_until(u64::try_from(seq).ok()?,replacement,due)
    }

    fn due(&self) -> Option<Instant> {
        let origin = self.origin?;
        let time = if let Some((pts, _)) = self.frame {
            pts
        } else if let Some(time)=self.pending_pause_audio() {
            time
        } else if self.playing.is_none() && self.still.is_none() && self.standby.is_some() {
            return self.pending.as_ref()?.poster_deadline;
        } else if self.playing.is_none() || self.quality.freeze.is_some() {
            self.still.as_ref()?.time()
        } else { return None; };
        let due=origin.checked_add(Duration::from_secs_f64(time.max(0) as f64 / TICKS as f64))?;
        #[cfg(windows)]
        if let Some(limit)=self.window_hold(){return Some(due.max(limit));}
        Some(due)
    }

    fn write(&mut self, time: i64, frame: Frame) {
        if frame.video {
            self.commit(time, frame);
            return;
        }
        let Some(slot) = self.mux.audio_slot(time) else { return; };
        // A finite clip can end between AAC units. Filling that one slot
        // with encoded silence also zeros the overlap of the next MDCT
        // window. Conceal only this exact, scheduled join using the tail
        // of the outgoing clip. Never replay a capture, seek, mute, pause,
        // an arbitrary missing packet within a clip or a longer gap.
        let join=std::mem::take(&mut self.join_audio);
        if let Some(last) = self.mux.audio
            && (2*AUDIO_TICKS..=5*AUDIO_TICKS).contains(&(slot-last))
        {
            let tail=if join && slot-last==2*AUDIO_TICKS {
                self.audio_tail.take().filter(|unit|unit.pts==last)
            } else {None};
            let fill=tail.or_else(||self.standby.as_ref().and_then(Still::silence));
            #[cfg(all(feature="qa",not(test)))]
            if std::env::var("VRCAST_QA_LINKS").as_deref()==Ok("1") {
                println!("LINK_AUDIO_PAD last={last} slot={slot} video={:?} scheduled={join} padding={}",
                    self.mux.video,(slot-last)/AUDIO_TICKS-1);
            }
            #[cfg(test)]
            if self.playing.as_ref().is_some_and(|p|p.source.capture().is_some()) {
                println!("CAPTURE_AUDIO_PAD previous={last} incoming={time} slot={slot} video={:?} padding={}",
                    self.mux.video,(slot-last)/AUDIO_TICKS-1);
            }
            let mut next = last + AUDIO_TICKS;
            if let Some(fill)=fill {
                while next < slot {
                    self.commit(next, fill.clone());
                    next += AUDIO_TICKS;
                }
            }
        }
        self.commit(slot, frame);
    }

    fn commit(&mut self, time: i64, mut frame: Frame) {
        debug_assert_eq!(frame.key,frame.config.is_some());
        let idr=frame.config.take().map(|headers|{
            if self.still.is_none() && let Some(p) = self.playing.as_mut() { p.published = true; }
            let profile = self.still.as_ref().map(Loop::profile)
                .or_else(|| self.playing.as_ref().map(|p| p.profile)).unwrap_or_else(||self.profile());
            // In-band SPS/PPS precede the validated IDR, even after a
            // resize. Replacing the RTSP publisher here disconnects all
            // readers in MediaMTX and resets both RTP sequence spaces.
            ((profile.height,profile.fps),headers)
        });
        let audio=!frame.video;
        let bytes = self.mux.emit(frame, time);
        if audio {
            self.audio_tail=(self.still.is_none() && (self.next.is_some()
                || self.pending.as_ref().is_some_and(|p|p.handoff.is_some()))
                && self.playing.as_ref().is_some_and(|p|p.source.duration().is_some()))
                .then(|| Frame::emitted_audio(time,bytes.clone()));
        }
        self.hls.push(time,idr,&bytes);
        let _ = self.state.transport.send(bytes);
        self.last_emit = Some(Instant::now());
    }

    // Detect a missing track, never a static image. Normal mux interleaving
    // is bounded to 150 ms. Use media ticks rather than a wall-clock timeout
    // so a busy scheduler or a slow viewer cannot trigger an encoder restart.
    fn cover_picture_gap(&mut self,time:i64,frame:&Frame) -> bool {
        if self.picture_gap.is_none() {
            if frame.video { return false; }
            let Some(last) = self.mux.video else { return false; };
            if time-last < TICKS*2/5 { return false; }
            let Some(active) = self.playing.as_ref().filter(|p|p.published) else { return false; };
            let Some(cache) = self.standby.as_ref().filter(|s|s.compatible(active.profile)) else { return false; };
            self.picture_gap = Some(PictureGap {
                last, cover:cache.start(last+active.profile.frame_ticks()), attempted:false,
            });
            self.quality.video_gaps+=1;
            self.quality.note("video-gap","Звук идёт, но нет новых кадров видео.");
        }
        // Never mix old P-frames with the reference frames of the standby
        // encoder. Resume on an independent picture or a scheduled cut.
        // Bound the loop even if a damaged input jumps far into the future.
        for _ in 0..96 {
            let Some(gap)=self.picture_gap.as_mut() else { return false; };
            let at=gap.cover.time();
            if at>time || (frame.key && at==time) { break; }
            let picture=gap.cover.take();
            if !picture.video { continue; }
            if self.replace_due(at) {
                if let Some((at,key))=self.frame.take() { self.write(at,key); }
                return true;
            }
            self.quality.covered_frames+=1;
            self.write(at,picture);
        }
        if frame.key {
            self.picture_gap=None;
            return false;
        }
        if let Some(gap)=self.picture_gap.as_mut()
            && !gap.attempted && time-gap.last>=TICKS && self.pending.is_none()
        {
            gap.attempted=true;
            if self.source_failures.retry() {
                self.quality.video_repairs+=1;
                self.quality.note("video-repair","Восстанавливаю видео без смены ссылки.");
                self.restart();
            }
        }
        frame.video
    }

    fn emit(&mut self) {
        // The helper may have signalled the cut while the previous frame
        // timer was asleep. Recheck before publishing an irreversible PES.
        #[cfg(windows)]
        if self.window_hold().is_some_and(|limit|Instant::now()<limit) {return;}
        if let Some((time, frame)) = self.frame.take() {
            if self.cover_picture_gap(time,&frame) { return; }
            if frame.video && self.replace_due(time) {
                if let Some((at,key))=self.frame.take() { self.write(at,key); }
            } else {
                self.write(time, frame);
            }
            return;
        }
        if self.playing.is_some() && self.quality.freeze.is_none() { return; }
        // A pause followed immediately by a seek can otherwise delay the
        // next AAC packet by the entire cold FFmpeg startup. Use the existing
        // 48 kHz clock and let audio_slot discard overlap when the IDR arrives.
        if let Some(time)=self.pending_pause_audio()
            && let Some(silence)=self.standby.as_ref().and_then(Still::silence)
        {
            self.write(time,silence);
            return;
        }
        if self.still.is_none() && self.pending.as_ref().is_some_and(|p|p.poster_deadline.is_some()) {
            self.fallback();
        }
        // Idle standby and pause need no frame timer per audio sample block.
        // One wake-up delivers up to 40 ms of the same pre-encoded image.
        let limit = self.clock() + 3600;
        for i in 0..8 {
            let Some(still) = &mut self.still else { return; };
            let Some((time, frame)) = still.take_due(&self.mux, limit, 8 - i) else { break; };
            self.write(time, frame);
        }
    }

    fn tick(&mut self) {
        if self.paused && self.still.is_none() && self.pause_started.is_some_and(|t|t.elapsed().as_millis() >= 350) {
            self.fallback();
        }
        self.guard_silence();
        if self.next.is_some() && self.playing.is_some()
            && let Some(plan)=self.pending.as_ref().and_then(|p|p.handoff)
            && self.mux.video.is_some_and(|last|last>plan.target+TICKS/5)
            && self.wanted.as_ref().and_then(Source::duration).is_some_and(|d|d-self.elapsed()<0.9*speed(&self.settings))
        {
            // A non-seekable server may leave the second GET waiting
            // indefinitely. Prefer pre-rolling the next file at the tail.
            self.defer_handoff();
        }
        if let Some(pending) = &self.pending {
            let wait = pending.opened.elapsed().as_secs_f64();
            let stalled=self.last_emit.is_some_and(|t|t.elapsed()>=Duration::from_millis(650));
            // A slow first picture is not an outage in the active stream.
            // Keep a healthy clip or same-screen producer until the cut.
            // Never extend a previous desktop after a selection change.
            let other_screen=self.playing.as_ref().and_then(|p|p.source.capture())
                .is_some_and(|s|Some(s)!=pending.source.capture());
            let replace=stalled || (other_screen && wait>4.);
            if replace && self.playing.is_some() {
                self.clear_playing();
                self.fallback();
            }
            if self.playing.is_none() && self.still.is_none() && wait >= 0.15 { self.fallback(); }
            if wait > 18. {
                if let Some(late) = self.pending.take() {
                    self.failure(late, "Источник не прислал кадры вовремя.".into(), false);
                }
                return;
            }
        }
        if self.retry.is_some_and(|t| t <= Instant::now()) { self.restart(); }
        self.check_encoder_pressure();
        self.prefetch();
        let check = self.last_check.elapsed() >= Duration::from_millis(950);
        if check {
            self.last_check = Instant::now();
            self.monitor();
        }
        if check || self.wanted.is_some() { self.publish_status(false); }
    }

    fn check_encoder_pressure(&mut self) {
        // Do not wait for five complete slow HLS segments after an eight
        // second warmup. That policy can miss an entire short title.
        // First cut CPU cost without changing the selected profile.
        let Some(active)=self.playing.as_ref().filter(|p|
            p.published && p.profile.encoder==Encoder::Cpu && p.profile.light==self.limits.light
            && (!p.profile.light || (p.profile.height>=1080 && p.profile.fps>30 && self.limits.max_fps.is_none()))
            && self.settings["autoQuality"]!=false
            && self.pending.is_none() && self.controls.is_none() && self.retry.is_none()
            && !self.paused && self.still.is_none() && self.quality.freeze.is_none()
            && self.picture_gap.is_none() && self.last_emit.is_some_and(|t|t.elapsed()<Duration::from_millis(300))
            && p.source.duration().is_some()
        ) else {
            self.quality.pressure=EncoderPressure::default();
            return;
        };
        let lag=self.edge_lag();
        let (Some(video),Some(audio))=(self.mux.video,self.mux.audio) else {return;};
        if !self.quality.pressure.observe(lag,video,audio) || !active.source.local_clip() {return;}
        #[cfg(test)]
        println!("ENCODER_PRESSURE lag_ms={:.0} height={} fps={} light={} rising={}",lag*1000.,
            active.profile.height,active.profile.fps,active.profile.light,self.quality.pressure.rising);
        if active.profile.light {
            // A second independent run of rising audio AND video debt
            // after the cheapest preset. Do not retry on a one-off stall,
            // an already warming next clip or a cut too close to the end.
            if !self.quality.pressure.needs_fps_cap(lag,active.profile) || self.preroll.is_some() {return;}
            let Some(end)=active.source.duration() else {return;};
            let remaining=(end-self.elapsed())/active.tempo;
            let lead=self.quality.transition_lead(true,Some(active.profile),Profile{fps:30,..active.profile});
            if !EncoderPressure::can_finish_cut(remaining,self.next.is_some(),lead) {
                #[cfg(test)]
                println!("ENCODER_KEEP_TAIL remaining_ms={:.0} queued={} lead_ms={}",
                    remaining*1000.,self.next.is_some(),lead.as_millis());
                return;
            }
            self.limits.max_fps=Some(30);
            self.quality.last_change=Some(Instant::now());
            self.quality.lag_spells=0;
            self.quality.slow+=1;
            self.quality.note("degrade","Процессор не успевает. Временно снижаю частоту до 30 к/с.");
            #[cfg(test)]
            println!("ENCODER_AUTO_FPS lag_ms={:.0} at={:.3}",lag*1000.,self.elapsed());
            self.prepare();
            self.restart();
            return;
        }
        self.reduce_encoder_effort();
        // Never discard an already warmed successor for the trailing
        // fraction of a title. The new effort applies to subsequent opens.
        if self.preroll.is_none() { self.restart(); }
    }

    fn reduce_encoder_effort(&mut self) {
        self.limits.light=true;
        self.quality.slow+=1;
        self.quality.note("degrade","Уменьшаю нагрузку на процессор без смены разрешения и частоты кадров.");
    }

    fn monitor(&mut self) {
        if self.standby.is_none() && self.build.is_none() && self.last_error.is_empty() && self.standby_error.is_empty() {
            self.prepare();
        }
        let Some(playing) = self.playing.as_ref() else { return; };
        if self.pending.is_some() || self.paused { return; }
        let age = playing.opened.elapsed().as_secs_f64();
        let screen = playing.source.capture().is_some();
        let active_profile = playing.profile;
        let idle = self.quality.freeze.map_or(0.0, |time| time.elapsed().as_secs_f64());
        if let Some(selected) = playing.source.capture()
            && selected["captureMode"] == "window" && self.window.is_none()
        {
            let settings = selected.clone();
            let tx = self.signals.clone();
            let revision = self.revision;
            let previous = playing.visibility;
            self.window = Some(abort_on_drop(tokio::spawn(async move {
                let mut visibility = screen::visibility(&settings).await.unwrap_or(previous);
                if visibility != previous {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    visibility = screen::visibility(&settings).await.unwrap_or(previous);
                }
                let _ = tx.send(Signal::Window(revision, visibility));
            })));
        }
        let edge_lag = self.edge_lag();
        self.quality.max_lag = self.quality.max_lag.max(edge_lag.abs());
        if idle >= 8. || (age > 8. && edge_lag.abs() > 5. && (screen || edge_lag < 0.)) {
            if self.source_failures.retry() {
                self.quality.corrections += 1;
                self.quality.note("drift", "Возвращаю поток к живому краю.");
                self.clear_playing();
                self.fallback();
                self.restart();
            } else {
                let id = self.wanted.as_ref().map(|s| s.id().to_owned()).unwrap_or_default();
                self.stop();
                self.last_error = "Источник перестал выдавать кадры.".into();
                if !id.is_empty() {self.queue_issue=Some("stopped");}
                self.event(Event::Failed(id, self.last_error.clone()));
            }
            return;
        }
        if idle > 0. { return; }
        if age >= 2. && self.settings["outputMode"] == "remote" && self.adapt_uplink(active_profile) {
            return;
        }
        if age < 8. { return; }
        let health = self.state.hls.health();
        let recent = self.quality.last_change.map_or(f64::MAX, |t| t.elapsed().as_secs_f64());
        let ratio = health.ratio;
        self.quality.worst_ratio = Some(self.quality.worst_ratio.unwrap_or(1.).min(ratio));
        if self.settings["autoQuality"] != false && ratio < 0.90 && health.age.is_some_and(|s| s < 3.) {
            self.quality.lag_spells += 1;
        } else {
            self.quality.lag_spells = 0;
        }
        if self.quality.lag_spells >= 5 && recent > 60. && self.limits.reduce(active_profile) {
            self.quality.last_change = Some(Instant::now());
            self.quality.lag_spells = 0;
            self.quality.slow += 1;
            self.quality.note("degrade", "Снижаю нагрузку только до конца эфира.");
            self.prepare();
            self.restart();
        }
    }

    fn adapt_uplink(&mut self, active: Profile) -> bool {
        let remote = self.outputs.remote_stats();
        if !remote.pushing || !remote.live || remote.backlog >= 0.2 {
            self.quality.last_unstable=Some(Instant::now());
        }
        if !remote.pushing { return false; }
        let recent = self.quality.rate_change.map_or(f64::MAX, |t| t.elapsed().as_secs_f64());
        // A new server connection may start its counters from zero.
        if remote.congestion < self.quality.last_pressure { self.quality.last_pressure = 0; }
        if remote.congestion > self.quality.last_pressure {
            self.quality.last_pressure = remote.congestion;
            self.quality.last_unstable=Some(Instant::now());
            if recent < 10. { return false; }
            self.quality.rate_change = Some(Instant::now());
            if self.settings["autoQuality"]==false && number(&self.settings["videoBitrate"], 0.) > 0. {
                self.quality.note("remote-congestion", "Канал до сервера перегружен. Уменьшите битрейт или выберите автоматический режим.");
                self.event(Event::Changed);
                return false;
            }
            let rate = (active.bitrate * 7 / 10).max(800);
            if rate >= active.bitrate { return false; }
            self.limits.uplink = Some(rate);
            self.quality.slow += 1;
            self.quality.note("remote-congestion", "Снижаю битрейт под канал до сервера.");
        } else if let Some(cap) = self.limits.uplink && remote.live && remote.backlog < 0.2 && recent > 60.
            && self.quality.last_unstable.is_none_or(|t|t.elapsed()>Duration::from_secs(60)) {
            self.limits.uplink = None;
            let target = self.profile().bitrate;
            if cap * 5 / 4 < target { self.limits.uplink = Some(cap * 5 / 4); }
            self.quality.rate_change = Some(Instant::now());
            if self.profile() == active { return false; }
            self.quality.note("remote-recovery", "Канал стабилен. Возвращаю битрейт.");
        } else {
            return false;
        }
        if !self.standby.as_ref().is_some_and(|s|s.compatible(self.profile())) { self.prepare(); }
        self.restart();
        true
    }

    fn edge_lag(&self) -> f64 {
        let last = self.mux.video.unwrap_or_default().max(self.mux.audio.unwrap_or_default());
        (self.clock() - last) as f64 / TICKS as f64
    }

    fn publish_status(&mut self, notify: bool) {
        let settings = &self.settings;
        let kind = self.wanted.as_ref().map(Source::kind);
        let id = self.wanted.as_ref().map(Source::id).filter(|id| !id.is_empty());
        let duration = self.wanted.as_ref().and_then(Source::duration);
        let busy = self.pending.is_some() || self.retry.is_some() || self.quality.freeze.is_some();
        let progress = id.map(|_| json!({"elapsed":self.elapsed(),"duration":duration,"buffered":null}));
        let playback = json!({
            "paused":self.paused, "busy":busy, "buffering":self.quality.freeze.is_some(), "revision":self.revision,
            "stillReady":self.paused && self.freeze.is_none() && self.frozen_source.is_some(),
            "speed":speed(settings), "loopMode":settings["loopMode"].as_str().unwrap_or("once"),
            "canSeek":kind == Some("queue") && duration.is_some(),
        });
        let db = self.audio.level();
        let applied = self.playing.as_ref().and_then(|p| p.source.capture())
            .or_else(|| self.wanted.as_ref().and_then(Source::capture)).unwrap_or(settings);
        let capture_dirty = kind == Some("screen") && screen::changed(applied,settings);
        let sound = kind == Some("screen") && applied["audioMode"] != "none";
        let phase = if !sound { "idle" } else if busy { "initializing" }
            else if cfg!(windows) && applied["audioMode"] != "device" && db < -70. { "silent" } else { "capturing" };
        let audio = json!({
            "levelDb": db,"silent":db < -70., "phase":phase,
            "requestedPid":if sound && applied["audioMode"] == "process" { applied["audioProcessId"].clone() } else { json!("") },
            "helperRunning":cfg!(windows) && sound && applied["audioMode"] != "device" && !busy,
            "localMuted":sound && applied["audioMode"] == "process" && settings["muteLocalApp"] == true,
        });
        let q = &self.quality;
        let quality = json!({
            "freezes":q.freezes, "freezeSeconds":q.freeze_seconds, "driftCorrections":q.corrections,
            "handoffRetries":q.handoff_retries,"handoffApplied":q.handoff_applied,
            "handoffReadyMs":q.handoff_ready_ms,
            "handoffDeferred":q.handoff_deferred,
            "manualRestarts":q.manual_restarts,
            "concurrentFallbacks":q.concurrent_fallbacks,
            "videoGaps":q.video_gaps, "videoRepairs":q.video_repairs,
            "coveredFrames":q.covered_frames, "waitingForVideo":self.picture_gap.is_some(),
            "slowSpells":q.slow, "worstRatio":q.worst_ratio.unwrap_or(1.0),
            "fpsLimited":self.limits.max_fps.is_some(),
            "currentFreezeSec":q.freeze.map_or(0.,|t|t.elapsed().as_secs_f64()),
        });
        let health = self.state.hls.health();
        let error=if self.last_error.is_empty() {&self.standby_error} else {&self.last_error};
        let desired = self.profile();
        // A previous 60 fps standby is still fresh while the tunnel is
        // switching to 30 fps. Advertise readiness only after a complete
        // segment of the selected format has actually reached the ring.
        let hls_ready=health.ready() && health.shape==(desired.height,desired.fps);
        // Existing viewers can still download the previous rendition while
        // the first complete segment of a new profile is being encoded.
        // Do not withdraw an on-air link, or promote an idle/stale segment.
        let serving=hls_ready || (health.ready() && self.wanted.is_some() && self.playing.is_some()
            && self.still.is_none() && self.last_emit.is_some_and(|t|t.elapsed()<Duration::from_millis(650)));
        let stream = json!({
            "ready":hls_ready, "serving":serving, "segmentCount":health.count, "latest":health.latest, "updatedAt":health.updated,
            "state":if hls_ready { "ready" } else if serving { "switching" }
                else if health.age.is_some_and(|age|age >= 4.) { "stalled" }
                else if error.is_empty() { "starting" } else { "offline" },
            "error":error, "queueIssue":self.queue_issue,
        });
        let current = self.playing.as_ref().map_or(desired, |p| p.profile);
        let requested = self.playing.as_ref().map_or(desired, |p|Profile{encoder:p.requested_encoder,..p.profile});
        let gpu = self.hardware;
        let perf = json!({
            "encoder":current.encoder.label(), "hardware":current.encoder != Encoder::Cpu, "continuousQueue":true,
            "outputProfile":current.describe(settings), "desiredProfile":desired.describe(settings),
            "pendingProfile":!requested.same_encoding(desired), "targetBitrateKbps":desired.bitrate,
            "bitrateLimited":f64::from(desired.bitrate) < number(&settings["videoBitrate"],0.),
            "remoteRateLimited":settings["outputMode"]=="remote" && self.limits.uplink.is_some(),
            "remoteBacklogSec":self.outputs.remote_stats().backlog,
            "remoteBudgetKbps":self.limits.uplink.unwrap_or_else(||number(&settings["remoteBudgetKbps"],0.) as u32),
            "remoteCapacityKbps":number(&settings["remoteCapacityKbps"],0.),
            "encoderMode":settings["encoderMode"].as_str().unwrap_or("auto"),
            "gpuLabel":if gpu == Encoder::Cpu { "" } else { gpu.label() },
            "streamClock":self.clock() as f64 / TICKS as f64,
            "edgeLagSec":self.edge_lag(), "realtimeRatio":health.ratio, "segmentAge":health.age,
            "liveLatencySec":self.edge_lag().abs(), "maxLiveLatencySec":q.max_lag,
            "quality":quality, "events":q.events,
        });
        #[cfg(test)]
        let perf={
            let mut value=perf;
            value["sourceStartSec"]=json!(self.playing.as_ref().map(|p|p.source.position()));
            value
        };
        let rtsp = self.outputs.status(settings);
        let ready = (hls_ready, rtsp["live"] == true, rtsp["remote"]["live"] == true, serving);
        let port = output::http_port(settings);
        let hls = format!("http://127.0.0.1:{port}/stream/live.m3u8");
        let address = if ready.1 { rtsp["url"].as_str().unwrap_or(&hls) } else { &hls };
        let local = settings["outputMode"] != "remote" && settings["outputMode"] != "tunnel";
        let status = json!({
            "activeKind":kind, "running":kind.is_some(), "currentId":id, "progress":progress, "captureDirty":capture_dirty,
            "playback":playback, "performance":perf, "audio":audio, "stream":stream, "rtsp":rtsp,
            "linkReady":local && (ready.1 || (serving && rtsp["url"] == "")),
            "localPlaybackUrl":hls, "playbackUrl":address, "webrtcUrl":"",
        });
        *self.state.status.write().unwrap_or_else(|e| e.into_inner()) = status;
        let fresh_segment = self.last_segment_ms != health.updated;
        self.last_segment_ms = health.updated;
        if notify || self.last_ready != ready || (!local && fresh_segment) {
            self.last_ready = ready;
            self.event(Event::Changed);
        }
    }
}

fn abort_on_drop(task: JoinHandle<()>) -> Worker { AbortOnDropHandle::new(task) }

#[test]
fn retry_an_unready_local_cut_only_in_its_last_usable_window() {
    let path=std::env::temp_dir().join("subtitle-handoff.mp4");
    let clip=|v| Source::from_media("film".into(),v,3.).unwrap();
    let local=clip(json!({"combinedUrl":path,"duration":6.}));
    let plan=Handoff{target:3*TICKS,attempt:0,release:None};
    let due=|ms:i64| plan.target + ms*TICKS/1000;
    assert!(!retry_before_preroll(plan,due(900),&local,1.));
    assert!(retry_before_preroll(plan,due(1250),&local,1.));
    assert!(!retry_before_preroll(plan,due(2000),&local,1.));
    assert!(!retry_before_preroll(Handoff{attempt:1,..plan},due(1250),&local,1.));
    assert!(!retry_before_preroll(plan,due(1250),&local,0.5));
    assert!(!retry_before_preroll(plan,due(150),&local,2.));
    assert!(retry_before_preroll(plan,due(400),&local,2.));
    for media in [
        json!({"combinedUrl":"https://example.test/movie","duration":6.}),
        json!({"videoUrl":path,"audioUrl":"https://example.test/sound","duration":6.}),
        json!({"combinedUrl":path,"duration":6.,"live":true}),
        json!({"combinedUrl":path}),
    ] {
        assert!(!retry_before_preroll(plan,due(1250),&clip(media),1.));
    }
}

#[test]
fn cold_local_subtitles_leave_time_for_the_next_edit_on_a_short_clip() {
    let mut quality=Quality::default();
    let measured=Duration::from_millis(1432+130);
    quality.remember_local_miss(measured);
    let short=quality.local_retry_lead(measured,1.83,1.);
    assert_eq!(short,Duration::from_millis(650));
    assert_eq!(quality.local_retry_lead(measured,3.,1.),measured);
    assert_eq!(quality.local_retry_lead(measured,1.83,0.5),measured);
    assert_eq!(quality.local_retry_lead(measured,3.,2.),short);
    assert_eq!(quality.local_retry_lead(Duration::from_millis(500),0.7,1.).as_millis(),500);
}

#[test]
fn repeated_missed_cuts_protect_1080p_rate_doubling_before_a_viewer_drains() {
    let high=Profile{height:1080,fps:60,encoder:Encoder::Cpu,remote:false,bitrate:4200,light:false};
    let hd30=Profile{fps:30,bitrate:3600,..high};
    let mut q=Quality::default();
    // Recorded 720p60 then 1080p30 misses, including the 130 ms guard.
    q.remember_local_miss(Duration::from_millis(377+130));
    assert!(!q.prepare_light(true,high,true,Some(hd30)));
    q.remember_local_miss(Duration::from_millis(563+130));
    assert!(q.prepare_light(true,high,true,Some(hd30)));
    assert!(!q.prepare_light(true,high,true,None));
    assert!(!q.prepare_light(false,high,true,Some(hd30)));
    assert!(!q.prepare_light(true,high,false,Some(hd30)));
    for source in [high,Profile{height:720,..hd30},Profile{encoder:Encoder::Nvenc,..hd30}] {
        assert!(!q.prepare_light(true,high,true,Some(source)));
    }
    for target in [hd30,Profile{height:720,..high},Profile{light:true,..high},Profile{encoder:Encoder::Qsv,..high}] {
        assert!(!q.prepare_light(true,target,true,Some(hd30)));
    }
    q.local_lead=Some((Instant::now()-Duration::from_secs(46),Duration::from_millis(693)));
    assert!(!q.prepare_light(true,high,true,Some(hd30)));
    q.remember_local_miss(Duration::from_secs(2));
    assert!(!q.prepare_light(true,high,true,Some(hd30)));
}

#[test]
fn warmed_local_lead_excludes_slow_origins_and_expires() {
    let path=std::env::temp_dir().join("clip.mp4");
    let clip=|v| Source::from_media("film".into(),v,0.).unwrap().local_clip();
    assert!(clip(json!({"combinedUrl":path})));
    assert!(!clip(json!({"combinedUrl":path,"live":true})));
    assert!(!clip(json!({"videoUrl":path,"audioUrl":"https://example.test/track"})));
    assert!(!clip(json!({"combinedUrl":r"\\example\share\clip.mp4"})));
    let mut q=Quality::default();
    assert_eq!(q.handoff_lead(true).as_millis(),300);
    q.remember_local_miss(Duration::from_millis(504));
    assert_eq!(q.handoff_lead(true).as_millis(),504);
    assert_eq!(q.handoff_lead(false).as_millis(),300);
    q.local_lead=None;
    q.handoff_retries=12; // unrelated network timeouts
    q.remember_local_miss(Duration::from_secs(3));
    assert_eq!(q.handoff_lead(true).as_millis(),650);
    let high=Profile{height:1080,fps:60,encoder:Encoder::Cpu,remote:false,bitrate:4200,light:false};
    assert!(!q.prepare_light(true,high,true,None));
    q.remember_local_miss(Duration::from_secs(3));
    assert!(q.prepare_light(true,high,true,None));
    assert_eq!(q.handoff_lead(true).as_millis(),950);
    assert!(!q.prepare_light(true,high,false,None));
    assert!(!q.prepare_light(false,high,true,None));
    assert!(!q.prepare_light(true,Profile{fps:30,..high},true,None));
    assert!(!q.prepare_light(true,Profile{encoder:Encoder::Nvenc,..high},true,None));
    let active=Profile{light:true,..high};
    let low=Profile{height:480,fps:30,..active};
    let fresh=Quality::default();
    let hd30=Profile{fps:30,..high};
    assert_eq!(q.transition_lead(true,Some(hd30),active).as_millis(),1300);
    let mut once=Quality::default();
    once.remember_local_miss(Duration::from_secs(1));
    assert_eq!(once.transition_lead(true,Some(hd30),active).as_millis(),1300);
    assert_eq!(fresh.transition_lead(true,Some(hd30),active).as_millis(),300);
    assert_eq!(q.transition_lead(false,Some(hd30),active).as_millis(),300);
    for (from,to) in [(hd30,high),(low,active),(active,active),
        (hd30,Profile{encoder:Encoder::Nvenc,..active}),(Profile{encoder:Encoder::Qsv,..hd30},active)] {
        assert_eq!(q.transition_lead(true,Some(from),to).as_millis(),950);
    }
    assert_eq!(fresh.transition_lead(true,Some(active),low).as_millis(),1100);
    for (local,current,next) in [(false,active,low),(true,high,low),(true,active,active),
        (true,active,Profile{light:false,..low}),(true,active,Profile{encoder:Encoder::Nvenc,..low}),
        (true,Profile{fps:30,..active},low)] {
        assert_eq!(fresh.transition_lead(local,Some(current),next).as_millis(),300);
    }

    // The loaded browser run arrived late at the 1080p60 edit. Its prior
    // local sample was too short to qualify until the missed cut itself.
    let mut retry=Quality::default();
    retry.remember_local_miss(Duration::from_millis(650));
    retry.remember_local_miss(Duration::from_millis(613+130));
    assert!(!retry.prepare_light(true,high,true,None));
    retry.remember_local_miss(Duration::from_millis(781+130));
    assert!(retry.prepare_light(true,high,true,None));
    assert!(!retry.prepare_light(true,high,false,None));

    q.local_lead=Some((Instant::now()-Duration::from_secs(46),Duration::from_secs(3)));
    assert_eq!(q.handoff_lead(true).as_millis(),300);
    assert!(!q.prepare_light(true,high,true,None));
    q.remember_local_miss(Duration::from_secs(3));
    assert_eq!(q.handoff_lead(true).as_millis(),650);
    assert!(!q.prepare_light(true,high,true,None));
}
