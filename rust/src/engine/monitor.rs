//! GPUI monitor. A private file never enters the public publisher, HLS,
//! remote control preview or the TS fan-out. A single BGRA slot replaces
//! previous frames instead of accumulating a UI playback queue.

#[path = "monitor_audio.rs"]
mod audio;

use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    runtime::Handle,
    sync::broadcast,
    time::{sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use super::{Event, ffmpeg::Tools};

const WIDTH: u32 = 800;
const HEIGHT: u32 = 450;
const SIZE: usize = WIDTH as usize * HEIGHT as usize * 4;

#[derive(Clone)]
struct Clip {
    id: String,
    path: PathBuf,
    duration: f64,
    position: f64,
    started: Option<Instant>,
    paused: bool,
    video: bool,
    audio: bool,
    track: u64,
}

impl Clip {
    fn elapsed(&self) -> f64 {
        let t = self.position + self.started.map_or(0., |t| t.elapsed().as_secs_f64());
        if self.duration > 0. { t.min(self.duration) } else { t }
    }

    fn suspend(&mut self) {
        self.position = self.elapsed();
        self.started = None;
    }
}

#[derive(Default)]
struct Panel {
    visible: bool,
    sound: bool,
    live: bool,
    frozen: bool,
    local: Option<Clip>,
    image: Option<Bytes>,
    ready: bool,
    error: &'static str,
    audio_error: &'static str,
    generation: u64,
    decoder: Option<AbortOnDropHandle<()>>,
}

impl Panel {
    fn cancel(&mut self, reset: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.decoder = None;
        if let Some(clip) = self.local.as_mut() { clip.suspend(); }
        self.audio_error = "";
        self.error = "";
        if reset {
            self.image = None;
            self.ready = false;
        }
    }
}

pub(super) struct Monitor {
    panel: Arc<Mutex<Panel>>,
    runtime: Handle,
    tools: Tools,
    stream: broadcast::Sender<Bytes>,
    events: broadcast::Sender<Event>,
}

impl Monitor {
    pub fn new(
        runtime: Handle, tools: Tools, stream: broadcast::Sender<Bytes>, events: broadcast::Sender<Event>,
    ) -> Self {
        Self { panel: Arc::default(), runtime, tools, stream, events }
    }

    pub fn status(&self, out: &mut Value) {
        let p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        out["localPreview"] = p.local.as_ref().map_or(Value::Null, |c| json!({
            "id":c.id, "paused":c.paused, "elapsed":c.elapsed(), "duration":c.duration,
            "ready":p.ready, "error":p.error, "hasVideo":c.video, "hasAudio":c.audio,
        }));
        out["previewAudioError"] = json!(p.audio_error);
        out["previewError"] = json!(p.error);
    }

    pub fn frame(&self) -> Option<(u32, u32, Bytes)> {
        let p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if !p.visible { return None; }
        Some((WIDTH, HEIGHT, p.image.clone()?))
    }

    #[cfg(test)]
    pub async fn test_audio(&self) -> Result<f32> {
        let mut clip = self.panel.lock().unwrap().local.clone().context("missing local clip")?;
        clip.position = (clip.duration - 0.6).max(0.);
        clip.paused = false;
        let device = audio::Speaker::simulated();
        let decoder = Decoder {
            owner: Weak::new(), generation:0, tools:self.tools.clone(), stream:self.stream.clone(),
            events:self.events.clone(), clip:Some(clip), paused:false, sound:true,
        };
        decoder.decode(true, Some(&device)).await?;
        Ok(device.peak())
    }

    pub async fn open(&self, id: String, media: Value) -> Result<()> {
        let path = PathBuf::from(media["combinedUrl"].as_str().unwrap_or_default());
        ensure!(!id.is_empty() && media["live"] != true && path.is_absolute(),
            "Для предпросмотра нужен локальный файл.");
        ensure!(tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()),
            "Файл не найден.");
        let clip = Clip {
            id, path, position: 0., started: None, paused: true,
            video: media["hasVideo"] != false, audio: media["hasAudio"] != false,
            track: media["audioTrack"].as_u64().unwrap_or_default().min(63),
            duration: media["duration"].as_f64().unwrap_or_default().max(0.),
        };
        ensure!(clip.video || clip.audio, "В файле нет звука или видео.");
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(!p.live, "Остановите эфир перед локальным просмотром.");
        p.local = Some(clip);
        self.restart(&mut p, true);
        let _ = self.events.send(Event::Changed);
        Ok(())
    }

    pub fn control(&self, action: &str, position: f64) -> Result<()> {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if action == "stop" {
            if p.local.take().is_some() {
                p.cancel(true);
                let _ = self.events.send(Event::Changed);
            }
            return Ok(());
        }
        let clip = p.local.as_mut().context("Выберите локальный файл.")?;
        match action {
            "play" | "pause" | "toggle" => {
                let paused = action == "pause" || (action == "toggle" && !clip.paused);
                if paused == clip.paused { return Ok(()); }
                clip.suspend();
                if !paused && clip.duration > 0. && clip.position >= clip.duration { clip.position = 0.; }
                clip.paused = paused;
            }
            "seek" => {
                ensure!(position.is_finite(), "Некорректная позиция.");
                let max = if clip.duration > 0. { (clip.duration - 0.05).max(0.) } else { 86400. };
                clip.position = position.clamp(0., max);
                clip.started = None;
            }
            _ => bail!("Неизвестная команда предпросмотра."),
        }
        self.restart(&mut p, action == "seek");
        let _ = self.events.send(Event::Changed);
        Ok(())
    }

    pub fn options(&self, visible: bool, sound: bool) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.visible == visible && p.sound == sound { return; }
        p.visible = visible;
        p.sound = sound;
        self.restart(&mut p, !visible);
    }

    pub fn broadcast(&self, live: bool, frozen: bool) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.live == live && p.frozen == frozen && !frozen { return; }
        p.local = None;
        p.live = live;
        p.frozen = frozen;
        self.restart(&mut p, true);
    }

    pub fn close(&self) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        p.cancel(true);
        *p = Panel { generation:p.generation, ..Panel::default() };
    }

    fn restart(&self, p: &mut Panel, reset: bool) {
        p.cancel(reset);
        if !p.visible || (!p.live && p.local.is_none()) { return; }
        let paused = p.frozen || p.local.as_ref().is_some_and(|c| c.paused);
        if paused && p.ready { return; }
        let job = Decoder {
            owner: Arc::downgrade(&self.panel), generation: p.generation,
            tools: self.tools.clone(), stream: self.stream.clone(), events: self.events.clone(),
            clip: p.local.clone(), sound: p.sound && !paused && p.local.as_ref().is_none_or(|c| c.audio),
            paused,
        };
        p.decoder = Some(AbortOnDropHandle::new(self.runtime.spawn(job.run())));
    }
}

struct Decoder {
    owner: Weak<Mutex<Panel>>,
    generation: u64,
    tools: Tools,
    stream: broadcast::Sender<Bytes>,
    events: broadcast::Sender<Event>,
    clip: Option<Clip>,
    paused: bool,
    sound: bool,
}

impl Decoder {
    // Aborting a Tokio worker does not preempt a synchronous callback. Never
    // allow a late frame from the previous generation to replace a new source.
    fn update(&self, f: impl FnOnce(&mut Panel) -> bool) {
        let Some(panel) = self.owner.upgrade() else { return; };
        let mut p = panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.generation == self.generation && f(&mut p) {
            let _ = self.events.send(Event::Changed);
        }
    }

    fn present(&self, image: Option<Bytes>) {
        self.update(|p| {
            let changed = !p.ready;
            p.ready = true;
            p.image = image;
            if let Some(c) = p.local.as_mut()
                && !c.paused && c.started.is_none()
            {
                c.started = Some(Instant::now());
            }
            changed
        });
    }

    async fn run(self) {
        let source = self.clip.as_ref();
        let video = source.is_none_or(|c| c.video);
        let speaker = if self.sound {
            match audio::Speaker::open().await {
                Ok(speaker) => Some(speaker),
                Err(_) => {
                    self.update(|p| {
                        p.audio_error = "Не удалось открыть устройство вывода звука.";
                        true
                    });
                    None
                }
            }
        } else { None };

        if !video {
            self.present(None);
            if self.paused { return; }
        }
        let mut retries = 0;
        let result = loop {
            let result = self.decode(video, speaker.as_ref()).await;
            if result.is_ok() || source.is_some() || retries >= 2 { break result; }
            retries += 1;
            sleep(Duration::from_millis(300)).await;
        };
        self.update(|p| {
            if result.is_err() { p.error = "Не удалось воспроизвести предпросмотр."; }
            if let Some(c) = p.local.as_mut() {
                c.suspend();
                if result.is_ok() && !c.paused {
                    c.position = if c.duration > 0. { c.duration } else { 0. };
                }
                c.paused = true;
            }
            result.is_err() || !self.paused
        });
    }

    async fn decode(&self, video: bool, speaker: Option<&audio::Speaker>) -> Result<()> {
        let mut command = self.tools.ffmpeg();
        command.args(["-hide_banner","-nostdin","-nostats","-loglevel","quiet",
            "-filter_threads","1","-threads","1"]);
        let input = match &self.clip {
            Some(clip) => {
                if clip.position > 0. { command.arg("-ss").arg(format!("{:.6}",clip.position)); }
                if !self.paused { command.arg("-re"); }
                command.args(["-protocol_whitelist","file,pipe","-i"]).arg(&clip.path);
                None
            }
            None => {
                command.stdin(Stdio::piped()).args(["-fflags","+discardcorrupt",
                    "-probesize","300000","-analyzeduration","150000","-f","mpegts","-i","pipe:0"]);
                Some(self.stream.subscribe())
            }
        };
        if video {
            let filter = format!(
                "{}scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,\
                 pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=bgra",
                if self.paused { "" } else { "fps=30," }
            );
            command.args(["-map","0:V:0","-an","-vf",&filter,"-threads","1"]);
            if self.paused { command.args(["-frames:v","1"]); }
            command.args(["-pix_fmt","bgra","-f","rawvideo","pipe:1"]);
        } else { command.stdout(Stdio::null()); }
        let track = format!("0:a:{}", self.clip.as_ref().map_or(0, |c| c.track));
        if let Some(device) = speaker {
            // Quiet logging is required: descriptor 2 carries only PCM.
            command.args(["-map",&track,"-vn","-ac","2","-ar",&device.rate.to_string(),
                "-flush_packets","1","-f","f32le","pipe:2"]);
        } else {
            command.stderr(Stdio::null());
            if !video {
                command.args(["-map",&track,"-vn","-c:a","copy","-f","null","-"]);
            }
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let feed = async {
            if let (Some(mut input), Some(mut stdin)) = (input, stdin) {
                let mut synced = false;
                loop {
                    let unit = match input.recv().await {
                        Ok(data) => data,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            input = input.resubscribe();
                            synced = false;
                            continue;
                        }
                        Err(_) => bail!("Эфир завершён."),
                    };
                    if !synced {
                        if unit.len() < 3*188 || unit[1] & 31 != 0 || unit[2] != 0 { continue; }
                        synced = true;
                    }
                    if stdin.write_all(&unit).await.is_err() { break; }
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let frames = async {
            if let Some(mut out) = stdout {
                let mut first = true;
                loop {
                    let mut frame = vec![0_u8; SIZE];
                    let result = timeout(Duration::from_secs(8),out.read_exact(&mut frame)).await?;
                    match result {
                        Ok(_) => self.present(Some(Bytes::from(frame))),
                        Err(e) if !first && e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                        Err(e) => return Err(e.into()),
                    }
                    if self.paused { break; }
                    first = false;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let sound = async {
            if let (Some(device), Some(pipe)) = (speaker, stderr) {
                device.receive(pipe).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let finish = async {
            let result = child.wait().await?;
            ensure!(result.success(), "Не удалось открыть предпросмотр.");
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(feed, frames, sound, finish)?;
        Ok(())
    }
}
