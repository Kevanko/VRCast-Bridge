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

pub(super) fn needs_restart(previous: &Value, next: &Value) -> bool {
    let keys = ["captureMode", "captureMonitorId", "captureWindowHandle", "regionX", "regionY",
        "regionWidth", "regionHeight", "audioMode", "captureAudioDevice", "audioOutputId",
        "audioProcessId", "muteDevice"];
    keys.iter().any(|key| previous[*key] != next[*key])
        || ((!cfg!(windows) || audio_mode(next) == "device") && previous["captureVolume"] != next["captureVolume"])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Visibility {
    Visible,
    Minimized,
    Missing,
}

pub(super) async fn visibility(settings: &Value) -> Result<Visibility> {
    if mode(settings) != "window" { return Ok(Visibility::Visible); }
    let handle = id(settings, "captureWindowHandle").context("Выберите окно.")?.to_string();
    let windows = sources::windows().await?;
    Ok(match windows.iter().find(|row| row["handle"] == handle) {
        None => Visibility::Missing,
        Some(row) if row["minimized"] == true => Visibility::Minimized,
        Some(_) => Visibility::Visible,
    })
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

/// Closing the input allows the capture helper to release WGC and the audio
/// helper to restore application volume. Forced termination is the last resort.
pub(super) struct Guards {
    cancel: CancellationToken,
    #[cfg(windows)]
    audio: Option<Arc<windows_audio::Hub>>,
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
        }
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
async fn gpu_output(tools: &Tools, rect: Rect) -> Option<u32> {
    // Desktop Duplication reports the output index, not its desktop offset.
    // Only select by size when unambiguous. Avoid capturing another monitor.
    let all = sources::monitors().await.ok()?;
    if all.iter().filter(|m| m["width"] == rect.width && m["height"] == rect.height).count() != 1 {
        return None;
    }
    let expected = format!("{}x{}", rect.width, rect.height);
    for index in 0..all.len().min(4) {
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-f", "lavfi", "-i", &format!("ddagrab=output_idx={index}:framerate=10"),
            "-frames:v", "1", "-f", "null", "-"]);
        let result = timeout(Duration::from_millis(2000), ffmpeg::collect(cmd, None, 3)).await.ok()?;
        if let Ok(o) = result
            && o.status.success()
            && String::from_utf8_lossy(&o.stderr).lines().any(|line| line.contains("Video:") && line.contains(&expected))
        { return Some(index as u32); }
    }
    None
}

async fn video(_tools: &Tools, settings: &Value, p: Profile) -> Result<Input> {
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
            let helper = command(_tools.path("VRCast.WindowCapture"))
                .args(["--hwnd", &handle.to_string(), "--width", &width, "--height", &height, "--fps", &fps])
                .stdin(Stdio::piped()).stderr(Stdio::null()).spawn().context("Не найден компонент захвата окна.")?;
            input.stdin = Some(input.guards.pipe(helper)?);
            push(&mut input.args, &["-f", "rawvideo", "-pixel_format", "nv12", "-video_size", &format!("{width}x{height}"),
                "-framerate", &fps, "-i", "pipe:0"]);
            input.filter = "setsar=1".to_owned();
        } else {
            let rect = Rect::select(settings).await?;
            if mode(settings) == "monitor" && p.encoder != Encoder::Cpu
                && let Some(index) = gpu_output(_tools, rect).await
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
    let helper = command("parec")
        .args([&format!("--monitor-stream={stream}"), "--raw", "--format=s16le", "--rate=48000", "--channels=2"])
        .stderr(Stdio::null()).spawn()?;
    guards.pipe(helper)
}

pub(super) async fn spawn(tools: &Tools, settings: &Value, p: Profile, features: Features, _audio: &Audio) -> Result<(Child, Guards, Visibility)> {
    validate(settings)?;
    let mut input = video(tools, settings, p).await?;
    let args = &mut input.args;
    let mut gain = number(&settings["captureVolume"], 1.5).clamp(0., 6.);
    match audio_mode(settings) {
        "none" => {
            gain = 1.;
            push(args, &["-re", "-f", "lavfi", "-i", ffmpeg::SILENCE]);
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
            push(args, &["-f", "pulse", "-i", &device]);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        _ => bail!("Захват звука на этой платформе недоступен."),
    }
    let audio_filter = format!("aresample=48000:async=1:first_pts=0:min_hard_comp=0.100,volume={gain:.3},alimiter=limit=0.97:level=disabled:latency=1");
    push(args, &["-map", "0:v:0", "-map", "1:a:0", "-shortest", "-vf", &input.filter, "-af", &audio_filter]);
    ffmpeg::output(args, p, false, features);
    let mut cmd = tools.ffmpeg();
    if let Some(stdin) = input.stdin { cmd.stdin(stdin); }
    let child = cmd.args(args).spawn().context("Захват экрана не запустился.")?;
    Ok((child, input.guards, input.visibility))
}

pub(super) async fn preview(tools: &Tools, config: &Value) -> Result<Vec<u8>> {
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1"), "Захват экрана отключён.");
    let p = Profile { height:480, fps:30, encoder:Encoder::Cpu, bitrate:1500, remote:false, light:true };
    let mut input = video(tools, config, p).await?;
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

#[cfg(windows)]
#[path = "audio.rs"]
mod windows_audio;

#[cfg(test)]
mod tests {
    use serde_json::json;
    use super::*;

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
        assert!(!needs_restart(&a, &b));
        b["audioProcessId"] = json!("13");
        assert!(needs_restart(&a, &b));
    }
}
