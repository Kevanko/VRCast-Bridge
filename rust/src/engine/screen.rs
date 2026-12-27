//! Native screen capture inputs. A selected window never falls back to the
//! entire desktop, nor does a failed per-application audio input open loopback.

use std::{
    process::Stdio,
    sync::{Arc, atomic::{AtomicI32, Ordering}},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tokio::{process::Child, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    ffmpeg::{self, Features, Tools, command, push},
    profile::{Encoder, Profile, number},
    sources,
};

#[derive(Default, Clone)]
pub(super) struct Audio {
    level: Arc<AtomicI32>,
    #[cfg(windows)]
    hub: Arc<std::sync::Mutex<std::sync::Weak<windows_audio::Hub>>>,
}

impl Audio {
    #[cfg(windows)]
    pub async fn restore(tools: &Tools) {
        if tools.data.join("audio-restore.json").is_file() || tools.data.join("routed-apps.txt").is_file() {
            let mut helper = command(tools.path("VRCast.AudioCapture"));
            helper.env("VRCAST_DATA_DIR", &tools.data).arg("--unroute-pending");
            let _ = ffmpeg::collect(helper, None, 4).await;
        }
    }

    pub fn level(&self) -> f64 {
        (self.level.load(Ordering::Relaxed) - 960) as f64 / 10.0
    }

    pub fn adjust(&self, _settings: &Value) {
        #[cfg(windows)]
        if let Some(hub) = self.hub.lock().unwrap_or_else(|e| e.into_inner()).upgrade() {
            hub.adjust(_settings);
        }
    }
}

pub(super) fn setting<'a>(config: &'a Value, key: &str, default: &'a str) -> &'a str {
    config[key].as_str().unwrap_or(default)
}

fn mode(settings: &Value) -> &str { setting(settings, "captureMode", "monitor") }

fn audio_mode(settings: &Value) -> &str { setting(settings, "audioMode", "system") }

fn id(settings: &Value, name: &str) -> Option<u64> {
    settings[name].as_u64().or_else(|| settings[name].as_str()?.parse().ok()).filter(|n| *n > 0)
}

pub(super) fn validate(settings: &Value) -> Result<()> {
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1"), "Захват экрана отключён в режиме VRCAST_NO_GPU.");
    validate_source(settings)?;
    match audio_mode(settings) {
        "process" => ensure!(id(settings, "audioProcessId").is_some_and(|v| v <= u32::MAX as u64),
            "Для звука приложения выберите окно с работающим процессом."),
        "device" => ensure!(!setting(settings, "captureAudioDevice", "").is_empty(), "Выберите микрофон."),
        "output" => ensure!(!setting(settings, "audioOutputId", "").is_empty(), "Выберите устройство вывода."),
        "none" | "system" => {}
        _ => bail!("Неизвестный источник звука."),
    }
    Ok(())
}

fn validate_source(settings: &Value) -> Result<()> {
    match mode(settings) {
        "window" => ensure!(id(settings, "captureWindowHandle").is_some(), "Выберите окно для захвата."),
        "monitor" | "region" | "desktop" => {}
        _ => bail!("Неизвестный источник захвата."),
    }
    Ok(())
}

const SELECTION: [&str; 12] = [
    "captureMode", "captureMonitorId", "captureWindowHandle", "regionX", "regionY",
    "regionWidth", "regionHeight", "audioMode", "captureAudioDevice", "audioOutputId",
    "audioProcessId", "muteDevice",
];

/// Selection belongs to the explicit start/apply command. Config saves may
/// update an incomplete draft while the previous window remains on air.
pub(super) fn selection(config: &Value) -> Value {
    Value::Object(SELECTION.into_iter().map(|k|(k.to_owned(),config[k].clone())).collect())
}

pub(super) fn apply_selection(config: &mut Value, selected: &Value) {
    for key in SELECTION { config[key] = selected[key].clone(); }
}

pub(super) fn changed(selected: &Value, draft: &Value) -> bool {
    SELECTION.into_iter().any(|key| selected[key] != draft[key])
}

pub(super) fn gain_restart(selected: &Value, before: &Value, after: &Value) -> bool {
    audio_mode(selected) != "none" && (!cfg!(windows) || audio_mode(selected) == "device")
        && before["captureVolume"] != after["captureVolume"]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Visibility {
    Visible,
    Minimized,
    Missing,
}

pub(super) async fn visibility(settings: &Value) -> Result<Visibility> {
    if mode(settings) != "window" { return Ok(Visibility::Visible); }
    let handle = id(settings, "captureWindowHandle").context("Выберите окно.")?;
    let pid = id(settings,"audioProcessId");
    #[cfg(windows)]
    { Ok(sources::window_state(handle,pid)) }
    #[cfg(not(windows))]
    {
        let windows = sources::windows().await?;
        let handle = handle.to_string();
        Ok(match windows.iter().find(|row| row["handle"] == handle) {
            None => Visibility::Missing,
            Some(row) if pid.is_some() && pid != id(row,"id") => Visibility::Missing,
            Some(row) if row["minimized"] == true => Visibility::Minimized,
            Some(_) => Visibility::Visible,
        })
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Rect {
    async fn select(config: &Value) -> Result<Self> {
        if mode(config) == "region" {
            return Ok(Self {
                x: number(&config["regionX"], 0.) as i32, y: number(&config["regionY"], 0.) as i32,
                width: number(&config["regionWidth"], 1280.).clamp(64., 16384.) as u32,
                height: number(&config["regionHeight"], 720.).clamp(64., 16384.) as u32,
            });
        }
        let monitors = sources::monitors().await?;
        Self::for_monitors(config,&monitors)
    }

    fn for_monitors(config: &Value, monitors: &[Value]) -> Result<Self> {
        if mode(config) == "desktop" {
            ensure!(!monitors.is_empty(), "Система не вернула список мониторов.");
            let (mut left, mut top) = (i32::MAX, i32::MAX);
            let (mut right, mut bottom) = (i32::MIN, i32::MIN);
            for display in monitors {
                let x = number(&display["x"],0.) as i32;
                let y = number(&display["y"],0.) as i32;
                left = left.min(x);
                top = top.min(y);
                right = right.max(x.saturating_add(number(&display["width"],0.) as i32));
                bottom = bottom.max(y.saturating_add(number(&display["height"],0.) as i32));
            }
            ensure!(right > left && bottom > top, "Пустая область рабочего стола.");
            return Ok(Self { x:left, y:top, width:right.abs_diff(left), height:bottom.abs_diff(top) });
        }
        let requested = setting(config, "captureMonitorId", "");
        let selected = if requested.is_empty() || requested == "desktop" {
            monitors.iter().find(|m| m["primary"] == true).or(monitors.first())
        } else {
            monitors.iter().find(|m| m["id"] == requested)
        }.context("Монитор отключён. Выберите доступный экран.")?;
        Ok(Self {
            x: number(&selected["x"], 0.) as i32,
            y: number(&selected["y"], 0.) as i32,
            width: number(&selected["width"], 0.) as u32,
            height: number(&selected["height"], 0.) as u32,
        })
    }
}

// The first picture of a new window encoder can already be older than
// the last picture in the old pipe. Both WGC sessions use the same QPC.
// Retain only a small ring of timestamps during a requested transition.
#[cfg(windows)]
#[derive(Default)]
pub(super) struct WindowClock {
    pub observe:tokio::sync::Notify,
    pending:std::sync::OnceLock<(i64,std::time::Instant)>,
    first:std::sync::OnceLock<(i64,std::time::Instant)>,
    recent:std::sync::Mutex<[(u64,i64);32]>,
}

#[cfg(windows)]
impl WindowClock {
    fn announce(&self,stamp:i64,now:std::time::Instant) {
        if stamp>0 {let _=self.pending.set((stamp,now));}
    }

    fn record(&self,index:u64,stamp:i64,now:std::time::Instant) {
        if stamp<=0 {return;}
        if index==0 {let _=self.first.set((stamp,now));}
        self.recent.lock().unwrap()[index as usize%32]=(index,stamp);
    }

    pub fn hold_until(&self,index:u64,replacement:&Self,due:std::time::Instant)->Option<std::time::Instant> {
        // The first complete surface may still be in the GPU readback.
        // A confirmed frame overrides its estimate, without restarting
        // the deadline if conversion was slow.
        let pending=replacement.pending.get();
        let &(first,mut arrived)=replacement.first.get().or(pending)?;
        if let Some((_,start))=pending {arrived=arrived.min(*start);}
        let (seq,stamp)=self.recent.lock().unwrap()[index as usize%32];
        if seq!=index || stamp<first {return None;}
        // The new surface can precede the outgoing packet by multiple
        // frames. Its readback and encode time do not count as a stall.
        // Bound both the actual deferral of this packet and the entire
        // observation, even if the new encoder never supplies an IDR.
        Some((arrived+Duration::from_millis(180)).min(due+Duration::from_millis(110)))
    }
}

/// Closing the input allows the capture helper to release WGC and the audio
/// helper to restore application volume. Forced termination is the last resort.
pub(super) struct Guards {
    cancel: CancellationToken,
    #[cfg(windows)]
    audio: Option<Arc<windows_audio::Hub>>,
    #[cfg(windows)]
    window_events: Option<(tokio::process::ChildStderr,tokio::process::ChildStdin)>,
}

impl Drop for Guards {
    fn drop(&mut self) { self.cancel.cancel(); }
}

impl Guards {
    fn new() -> Self {
        Self {
            cancel: CancellationToken::new(),
            #[cfg(windows)]
            audio: None,
            #[cfg(windows)]
            window_events:None,
        }
    }

    #[cfg(windows)]
    pub fn watch_window(&mut self,sender:&tokio::sync::mpsc::Sender<super::producer::Message>)
    {
        use tokio::io::{AsyncBufReadExt,AsyncWriteExt,BufReader};
        let Some((events,control))=self.window_events.take() else {return;};
        let clock=Arc::new(WindowClock::default());
        // Before FFmpeg starts pumping, this producer's channel is empty.
        if sender.try_send(super::producer::Message::WindowClock(clock.clone())).is_err(){return;}
        let cancel=self.cancel.clone();
        let mut lines=BufReader::new(events).lines();
        let trace=std::env::var("VRCAST_CAPTURE_STATS").as_deref()==Ok("1");
        // The helper pipe is closed by the child reaper below. A weak
        // sender cannot keep an ended producer alive while draining stats.
        let sender=sender.downgrade();
        tokio::spawn(async move {
            let mut requested=false;
            let mut input=Some(control);
            loop {
                let line=tokio::select!{
                    _=cancel.cancelled(),if input.is_some()=>{input=None;continue;}
                    _=clock.observe.notified(),if input.is_some()=>{
                        if let Some(pipe)=&mut input {let _=pipe.write_all(b"T").await;}
                        continue;
                    }
                    line=lines.next_line()=>match line {Ok(Some(line))=>line,_=>break}
                };
                if let Some(value)=line.strip_prefix("capture_pending ") {
                    if let Ok(stamp)=value.parse() {clock.announce(stamp,std::time::Instant::now());}
                    continue;
                }
                if let Some(values)=line.strip_prefix("capture_time ") {
                    if let Some((seq,stamp))=values.split_once(' ')
                        && let (Ok(seq),Ok(stamp))=(seq.parse(),stamp.parse()) {
                        clock.record(seq,stamp,std::time::Instant::now());
                    }
                    continue;
                }
                if trace {eprintln!("{line}");}
                if line=="capture_pool replace" && !requested {
                    requested=true;
                    let Some(sender)=sender.upgrade() else {break;};
                    if sender.send(super::producer::Message::ReplaceCapture).await.is_err(){break;}
                }
            }
        });
    }

    fn pipe(&self, mut helper: Child) -> Result<Stdio> {
        let stdout = helper.stdout.take().context("Источник захвата не открыл выход.")?;
        let stdin = helper.stdin.take();
        let cancel = self.cancel.clone();
        let pipe: Stdio = stdout.try_into()?;
        tokio::spawn(async move {
            tokio::select! {
                _ = helper.wait() => return,
                _ = cancel.cancelled() => {}
            }
            drop(stdin);
            if timeout(Duration::from_millis(650), helper.wait()).await.is_err() {
                let _ = helper.kill().await;
            }
        });
        Ok(pipe)
    }
}

struct Input {
    args: Vec<String>,
    stdin: Option<Stdio>,
    guards: Guards,
    filter: String,
    visibility: Visibility,
}

#[cfg(windows)]
async fn gpu_output(tools: &Tools, rect: Rect, name: &str) -> Option<u32> {
    let mut cmd = command(tools.path("VRCast.WindowCapture"));
    cmd.args(["--monitor-index","--x",&rect.x.to_string(),"--y",&rect.y.to_string(),
        "--width",&rect.width.to_string(),"--height",&rect.height.to_string(),"--device",name]);
    let result = ffmpeg::collect(cmd,None,2).await.ok()?;
    if !result.status.success() { return None; }
    std::str::from_utf8(&result.stdout).ok()?.trim().parse::<u32>().ok().filter(|idx| *idx < 32)
}

async fn video(_tools: &Tools, settings: &Value, p: Profile, _stage: &str) -> Result<Input> {
    validate_source(settings)?;
    let mut input = Input {
        args: ffmpeg::base(), stdin: None, guards: Guards::new(), filter: p.scale(),
        visibility: visibility(settings).await?,
    };
    let fps = p.fps.to_string();
    if input.visibility != Visibility::Visible {
        push(&mut input.args, &["-re", "-f", "lavfi", "-i",
            &format!("color=c=0x24202c:s={}x{}:r={fps}", p.width(), p.height)]);
        return Ok(input);
    }
    let handle = id(settings, "captureWindowHandle").unwrap_or_default();
    #[cfg(windows)]
    {
        if mode(settings) == "window" {
            let width = p.width().to_string();
            let height = p.height.to_string();
            let mut helper = command(_tools.path("VRCast.WindowCapture"));
            helper.args(["--hwnd", &handle.to_string(), "--width", &width, "--height", &height, "--fps", &fps]);
            #[cfg(test)]
            if std::env::var("VRCAST_SYNTHETIC_WGC_WARP_CAPTURE").as_deref()==Ok("1") {
                helper.arg("--warp");
            }
            if let Some(pid) = id(settings,"audioProcessId") {
                helper.arg("--owner-pid").arg(pid.to_string());
            }
            let stderr = if std::env::var("VRCAST_CAPTURE_STATS").as_deref() == Ok("1") {
                helper.args(["--stats", "--stats-stage", _stage]);
                Stdio::inherit()
            } else {
                Stdio::null()
            };
            // Only a supervised broadcast may request a soft handoff.
            // Previews, snapshots and helpers without a verified owner
            // retain the original EOF semantics.
            let handoff=_stage=="broadcast" && id(settings,"audioProcessId").is_some();
            #[cfg(test)]
            let handoff=handoff && std::env::var("VRCAST_SYNTHETIC_WGC_HARD_STOP").as_deref()!=Ok("1");
            let stderr=if handoff {
                helper.arg("--handoff-on-close");
                Stdio::piped()
            }else{stderr};
            let mut helper = helper.stdin(Stdio::piped()).stderr(stderr).spawn().context("Не найден компонент захвата окна.")?;
            if handoff {input.guards.window_events=helper.stderr.take().zip(helper.stdin.take());}
            input.stdin = Some(input.guards.pipe(helper)?);
            push(&mut input.args, &["-f", "rawvideo", "-pixel_format", "nv12", "-video_size", &format!("{width}x{height}"),
                "-framerate", &fps, "-i", "pipe:0"]);
            input.filter = "setsar=1".to_owned();
        } else {
            let rect = Rect::select(settings).await?;
            if mode(settings) == "monitor" && p.encoder != Encoder::Cpu
                && let Some(index) = gpu_output(_tools, rect, setting(settings,"captureMonitorId","")).await
            {
                push(&mut input.args, &["-f", "lavfi", "-i", &format!("ddagrab=output_idx={index}:framerate={fps}")]);
                input.filter = format!("hwdownload,format=bgra,{}", p.scale());
            } else {
                push(&mut input.args, &["-f", "gdigrab", "-draw_mouse", "1", "-framerate", &fps,
                    "-offset_x", &rect.x.to_string(), "-offset_y", &rect.y.to_string(), "-video_size",
                    &format!("{}x{}", rect.width, rect.height), "-i", "desktop"]);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_owned());
        push(&mut input.args, &["-f", "x11grab", "-draw_mouse", "1", "-framerate", &fps]);
        if mode(settings) == "window" {
            push(&mut input.args, &["-window_id", &format!("0x{handle:x}"), "-i", &display]);
        } else {
            let rect = Rect::select(settings).await?;
            push(&mut input.args, &["-video_size", &format!("{}x{}", rect.width, rect.height),
                "-i", &format!("{display}+{},{}", rect.x, rect.y)]);
        }
    }
    Ok(input)
}

#[cfg(target_os = "linux")]
async fn per_process_audio(config: &Value, guards: &Guards) -> Result<Stdio> {
    let pid = id(config, "audioProcessId").context("Не выбрано приложение.")?;
    let mut info = command("pactl");
    info.args(["--format=json", "list", "sink-inputs"]);
    let result = ffmpeg::collect(info, None, 4).await?;
    let streams: Vec<Value> = serde_json::from_slice(&result.stdout)?;
    let stream = streams.iter().find(|s| number(&s["properties"]["application.process.id"], 0.) as u64 == pid)
        .and_then(|s| s["index"].as_u64()).context("В приложении пока нет звукового потока.")?;
    // The server's default power-saving buffer can withhold PCM for much
    // longer than a video GOP. Request about two AAC packets of headroom
    // and feed the encoder in 20 ms blocks, without a second pacing clock.
    let helper = command("parec")
        .args([&format!("--monitor-stream={stream}"), "--raw", "--format=s16le", "--rate=48000", "--channels=2",
            "--latency-msec=40", "--process-time-msec=20"])
        .stderr(Stdio::null()).spawn()?;
    guards.pipe(helper)
}

#[cfg(all(windows,test))]
async fn trace_wgc_encoder(args: &mut Vec<String>, cancel: CancellationToken) -> Result<()> {
    use std::time::Instant;
    use tokio::{io::{AsyncBufReadExt,BufReader}, net::TcpListener};

    // Controlled VM diagnostics. Each stats writer needs its own AVIO stream.
    let started = Instant::now();
    for (option, format, stage, stream) in [
        ("-stats_enc_pre:v","-stats_enc_pre_fmt:v","encode","video"),
        ("-stats_enc_pre:a","-stats_enc_pre_fmt:a","encode","audio"),
        ("-stats_mux_pre:v","-stats_mux_pre_fmt:v","mux","video"),
        ("-stats_mux_pre:a","-stats_mux_pre_fmt:a","mux","audio"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = format!("tcp://{}?tcp_nodelay=1",listener.local_addr()?);
        push(args,&[option,&target,format,"{n} {t}"]);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let report = async {
                let (socket,_) = listener.accept().await?;
                let mut rows = BufReader::new(socket).lines();
                let mut prior: Option<(Instant,f64)> = None;
                while let Some(row) = rows.next_line().await? {
                    let mut fields = row.split_ascii_whitespace();
                    let Some(index) = fields.next().and_then(|v|v.parse::<u64>().ok()) else { continue };
                    let Some(pts) = fields.next().and_then(|v|v.parse::<f64>().ok()).filter(|v|v.is_finite()) else { continue };
                    let now = Instant::now();
                    let before = prior.replace((now,pts));
                    let wall_gap = before.map_or(0,|(time,_)|now.duration_since(time).as_millis());
                    if index < 3 || wall_gap >= 150 {
                        let pts_gap = before.map_or(0.,|(_,old)|1000.*(pts-old));
                        eprintln!("WGC_FFMPEG stage={stage} stream={stream} frame={index} elapsed_ms={} pts_seconds={pts:.6} wall_gap_ms={wall_gap} pts_gap_ms={pts_gap:.3}",
                            now.duration_since(started).as_millis());
                    }
                }
                Ok::<_,std::io::Error>(())
            };
            tokio::select! {
                _ = cancel.cancelled()=>{},
                _ = report=>{},
            }
        });
    }
    Ok(())
}

pub(super) async fn spawn(tools: &Tools, settings: &Value, p: Profile, features: Features, _audio: &Audio) -> Result<(Child, Guards, Visibility)> {
    validate(settings)?;
    let mut input = video(tools, settings, p, "broadcast").await?;
    let args = &mut input.args;
    let mut gain = number(&settings["captureVolume"], 1.5).clamp(0., 6.);
    let audio_at=args.len();
    match audio_mode(settings) {
        "none" => {
            gain = 1.;
            // The desktop input (including the hidden-window fallback) already
            // supplies the clock. A second -re clock here can block both encoders
            // for the default -shortest buffer on the second WGC picture.
            let signal = ffmpeg::SILENCE;
            #[cfg(all(windows,test))]
            let signal = if settings["fixtureWgcTone"] == true {
                "sine=frequency=1000:sample_rate=48000,pan=stereo|c0=c0|c1=c0"
            } else { signal };
            push(args, &["-f", "lavfi", "-i", signal]);
        }
        #[cfg(windows)]
        "device" => push(args, &["-f", "dshow", "-i", &format!("audio={}", setting(settings, "captureAudioDevice", ""))]),
        #[cfg(windows)]
        _ => {
            gain = 1.;
            let hub = windows_audio::Hub::acquire(tools, settings, _audio)?;
            let address = hub.attach(input.guards.cancel.clone())?;
            input.guards.audio = Some(hub);
            // Audio-helper is paced by its own sample clock. Re-timestamping
            // PCM reads against the wall clock creates feedback in aresample.
            push(args, &["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", &address]);
        }
        #[cfg(target_os = "linux")]
        "process" => {
            input.stdin = Some(per_process_audio(settings, &input.guards).await?);
            push(args, &["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"]);
        }
        #[cfg(target_os = "linux")]
        other => {
            let device = match other {
                "device" => setting(settings, "captureAudioDevice", "").to_owned(),
                "output" => format!("{}.monitor", setting(settings, "audioOutputId", "")),
                _ => "@DEFAULT_MONITOR@".to_owned(),
            };
            // Pulse delivers paced PCM. Its initial wall-clock estimates
            // can jump while the monitor negotiates latency, making SWR
            // insert >100 ms of silence into otherwise continuous samples.
            // Read the first buffer before starting X11. Skipping input
            // discovery entirely allows AAC to run ahead again, while
            // default probing can add another two seconds of warmup.
            push(args, &["-f","pulse","-wallclock","0","-analyzeduration","1",
                "-probesize","32","-i",&device]);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        _ => bail!("Захват звука на этой платформе недоступен."),
    }
    // On gdigrab, an unclocked lavfi input can put 35 future AAC units
    // on the wire before the first desktop IDR. Pace that synthetic
    // input at the filter only. WGC and real PCM have their own clocks.
    let pace=if cfg!(windows) && audio_mode(settings)=="none"
        && args.windows(2).any(|w|w[0]=="-f" && w[1]=="gdigrab")
    {",arealtime=limit=8"}else{""};
    let audio_filter = format!("aresample=48000:async=1:first_pts=0:min_hard_comp=0.100,volume={gain:.3},alimiter=limit=0.97:level=disabled:latency=1{pace}");
    // FFmpeg opens inputs in order. Starting X11's wall clock before
    // Pulse / parec has negotiated its buffer creates a long first-frame
    // gap. AAC can then precede the next picture by more than a second,
    // even with regular PTS in each track. Keep video first in the output.
    let (video,audio)=if cfg!(target_os="linux") && audio_mode(settings)!="none" {
        let audio_len=args.len()-audio_at;
        args[ffmpeg::base().len()..].rotate_right(audio_len);
        ("1:v:0","0:a:0")
    }else{("0:v:0","1:a:0")};
    push(args, &["-map",video,"-map",audio,"-shortest","-vf",&input.filter,"-af",&audio_filter]);
    #[cfg(all(windows,test))]
    if mode(settings) == "window" && input.visibility == Visibility::Visible {
        if std::env::var("VRCAST_ENCODER_TRACE").as_deref() == Ok("1") {
            trace_wgc_encoder(args,input.guards.cancel.clone()).await?;
        }
    }
    let kind=if cfg!(windows) && mode(settings)=="window" && input.visibility==Visibility::Visible {
        ffmpeg::Video::WindowNv12
    }else{
        ffmpeg::Video::Motion
    };
    ffmpeg::output(args, p, kind, features);
    let mut cmd = tools.ffmpeg();
    if let Some(stdin) = input.stdin { cmd.stdin(stdin); }
    let child = cmd.args(args).spawn().context("Захват экрана не запустился.")?;
    Ok((child, input.guards, input.visibility))
}

pub(super) async fn preview(tools: &Tools, config: &Value) -> Result<Vec<u8>> {
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1"), "Захват экрана отключён.");
    let p = Profile { height:480, fps:30, encoder:Encoder::Cpu, bitrate:1500, remote:false, light:true };
    let mut input = video(tools, config, p, "snapshot").await?;
    ensure!(input.visibility == Visibility::Visible, "Выбранное окно недоступно.");
    push(&mut input.args, &["-vf", &input.filter, "-frames:v", "1", "-c:v", "mjpeg", "-threads", "1",
        "-q:v", "4", "-f", "image2pipe", "pipe:1"]);
    let mut cmd = tools.ffmpeg();
    if let Some(stdin) = input.stdin { cmd.stdin(stdin); }
    cmd.args(input.args);
    let result = ffmpeg::collect(cmd, None, 6).await?;
    ensure!(result.status.success() && result.stdout.starts_with(&[0xff, 0xd8]), "Не удалось получить кадр.");
    Ok(result.stdout)
}

pub(super) const PREVIEW_WIDTH: u32 = 960;
pub(super) const PREVIEW_HEIGHT: u32 = 540;

/// One private raw stream for the foreground source picker. Never start an
/// audio source, publish a packet or create a preview file for this view.
pub(super) async fn preview_stream(tools: &Tools, config: &Value) -> Result<(Child,Guards)> {
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1"), "Захват экрана отключён.");
    let profile = Profile { height:PREVIEW_HEIGHT, fps:15, encoder:Encoder::Cpu, bitrate:1500, remote:false, light:true };
    let mut input = video(tools,config,profile,"private").await?;
    ensure!(input.visibility == Visibility::Visible, "Выбранное окно недоступно.");
    push(&mut input.args, &["-map","0:v:0","-an","-sn","-dn","-vf",&input.filter,
        "-threads","1","-pix_fmt","bgra","-f","rawvideo","pipe:1"]);
    let mut cmd = tools.ffmpeg();
    if let Some(stdin) = input.stdin { cmd.stdin(stdin); }
    let child = cmd.args(input.args).stderr(Stdio::null()).spawn()?;
    Ok((child,input.guards))
}

#[cfg(windows)]
#[path = "audio.rs"]
mod windows_audio;

#[cfg(all(test,windows))]
pub(super) fn test_tone_block()->Vec<u8> {
    let mut tone=Vec::with_capacity(3840);
    for n in 0..960 {
        let x=(4096.*(std::f64::consts::TAU*(n%48) as f64/48.).sin()) as i16;
        tone.extend_from_slice(&x.to_le_bytes());
        tone.extend_from_slice(&x.to_le_bytes());
    }
    tone
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use super::*;

    #[cfg(windows)]
    #[test]
    fn window_clock_only_defers_pictures_that_would_overtake_a_replacement() {
        let old=WindowClock::default();
        let new=WindowClock::default();
        let now=std::time::Instant::now();
        old.record(496,6563593750,now);
        assert_eq!(old.hold_until(496,&new,now),None);
        new.announce(0,now);
        assert_eq!(old.hold_until(496,&new,now),None);
        new.announce(6563437500,now);
        old.record(495,6563437500,now);
        old.record(497,6563750000,now);
        let limit=Some(now+Duration::from_millis(110));
        assert_eq!(old.hold_until(495,&new,now),limit);
        new.announce(6563593750,now+Duration::from_millis(12));
        new.record(0,6563593750,now+Duration::from_millis(65));
        assert_eq!(old.hold_until(495,&new,now),None);
        assert_eq!(old.hold_until(496,&new,now),limit);
        assert_eq!(old.hold_until(497,&new,now),limit);
        assert_eq!(old.hold_until(497,&new,now+Duration::from_millis(50)),
            Some(now+Duration::from_millis(160)));
        assert_eq!(old.hold_until(497,&new,now+Duration::from_millis(110)),
            Some(now+Duration::from_millis(180)));
        // A late duplicate cannot extend the deadline. Never rely on
        // timestamps from a previous use of the same ring slot.
        new.record(0,6563437500,now+Duration::from_secs(3));
        assert_eq!(old.hold_until(497,&new,now),limit);
        old.record(528,6563750000,now);
        assert_eq!(old.hold_until(496,&new,now),None);
    }

    #[test]
    fn desktop_spans_all_displays_and_missing_display_never_changes_the_selection() {
        let displays = [
            json!({"id":"left","x":-1920,"y":-80,"width":1920,"height":1080}),
            json!({"id":"right","x":0,"y":0,"width":1920,"height":1080,"primary":true}),
        ];
        let all = Rect::for_monitors(&json!({"captureMode":"desktop"}),&displays).unwrap();
        assert_eq!((all.x,all.y,all.width,all.height),(-1920,-80,3840,1160));
        let selected = json!({"captureMode":"monitor","captureMonitorId":"left"});
        let only = Rect::for_monitors(&selected,&displays).unwrap();
        assert_eq!((only.x,only.y,only.width,only.height),(-1920,-80,1920,1080));
        assert!(Rect::for_monitors(&selected,&displays[1..]).is_err());
    }

    #[test]
    fn incomplete_capture_settings_never_fall_back_to_desktop_or_default_audio() {
        for handle in [json!(""), json!("0"), json!("123x"), json!(-1), Value::Null] {
            assert!(validate_source(&json!({"captureMode":"window","captureWindowHandle":handle})).is_err());
            assert!(id(&json!({"pid":handle}),"pid").is_none());
        }
        assert!(validate_source(&json!({"captureMode":"window","captureWindowHandle":"18400"})).is_ok());
        let a = json!({"captureMode":"window","captureWindowHandle":"18400","audioMode":"process","audioProcessId":"12"});
        let mut b = a.clone();
        b["videoBitrate"] = json!(8000);
        assert!(!changed(&a, &b));
        b["audioProcessId"] = json!("13");
        assert!(changed(&a, &b));
        let selected = selection(&a);
        for field in SELECTION {
            let mut draft = a.clone();
            draft[field] = json!("different");
            draft["captureVolume"] = json!(1.75);
            assert!(changed(&selected, &draft));
            apply_selection(&mut draft,&selected);
            assert!(!changed(&a,&draft));
            assert_eq!(draft["captureVolume"],1.75);
        }
    }
}
