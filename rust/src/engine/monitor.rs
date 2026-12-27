//! GPUI monitor. A private file never enters the public publisher, HLS,
//! remote control preview or the TS fan-out. A single BGRA slot replaces
//! previous frames instead of accumulating a UI playback queue.

#[path = "monitor_audio.rs"]
mod audio;

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, Weak, atomic::{AtomicBool, AtomicUsize, Ordering}},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::ChildStdout,
    runtime::Handle,
    sync::broadcast,
    time::{sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use super::{Event, PreviewUpdate, ffmpeg::{self, Tools}, screen::{self, Visibility}};

const WIDTH: u32 = 800;
const HEIGHT: u32 = 450;
const SIZE: usize = WIDTH as usize * HEIGHT as usize * 4;

#[derive(Default)]
struct FrameRead {
    started: AtomicBool,
    bytes: AtomicUsize,
}

/// Read directly into spare capacity. A zero-fill before every frame is
/// unnecessary. Limit the reader so a partial read can never eat the first
/// pixels of the next frame, even when the allocator reserved extra space.
#[cfg(any(not(windows),test))]
async fn picture<R:AsyncRead+Unpin>(reader:&mut R, size:usize, progress:Option<&FrameRead>) -> io::Result<Bytes> {
    let mut frame=Vec::with_capacity(size);
    let mut input=reader.take(size as u64);
    if let Some(progress)=progress { progress.started.store(true,Ordering::Relaxed); }
    while frame.len()<size {
        if input.read_buf(&mut frame).await?==0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(progress)=progress { progress.bytes.store(frame.len(),Ordering::Relaxed); }
    }
    Ok(Bytes::from(frame))
}

struct Pictures {
    #[cfg(not(windows))]
    input:ChildStdout,
    #[cfg(windows)]
    input:Option<std::fs::File>,
}

impl Pictures {
    fn new(input:ChildStdout) -> io::Result<Self> {
        #[cfg(windows)]
        let input=Some(std::fs::File::from(input.into_owned_handle()?));
        Ok(Self{input})
    }

    async fn next(&mut self, size:usize) -> io::Result<Bytes> {
        self.next_traced(size,None).await
    }

    #[cfg(not(windows))]
    async fn next_traced(&mut self, size:usize, progress:Option<Arc<FrameRead>>) -> io::Result<Bytes> {
        picture(&mut self.input,size,progress.as_deref()).await
    }

    #[cfg(windows)]
    async fn next_traced(&mut self, size:usize, progress:Option<Arc<FrameRead>>) -> io::Result<Bytes> {
        // A 1.44 MB frame can require hundreds of reads from an anonymous
        // Windows pipe. Dispatch a single blocking task per complete picture.
        // Dropping the owner kills the child, waking a pending read at EOF.
        let mut input=self.input.take().ok_or_else(||io::Error::from(io::ErrorKind::BrokenPipe))?;
        let (input,frame)=tokio::task::spawn_blocking(move || {
            let frame=if let Some(progress)=progress {
                progress.started.store(true,Ordering::Relaxed);
                let mut traced=TracedRead { reader: &mut input, progress: &progress };
                read_picture(&mut traced,size)
            } else {
                read_picture(&mut input,size)
            };
            (input,frame)
        }).await.map_err(io::Error::other)?;
        self.input=Some(input);
        frame
    }
}

#[cfg(windows)]
struct TracedRead<'a, R> {
    reader: R,
    progress: &'a FrameRead,
}

#[cfg(windows)]
impl<R: io::Read> io::Read for TracedRead<'_, R> {
    fn read(&mut self, buffer:&mut [u8]) -> io::Result<usize> {
        let bytes=self.reader.read(buffer)?;
        self.progress.bytes.fetch_add(bytes,Ordering::Relaxed);
        Ok(bytes)
    }
}

#[cfg(any(windows,test))]
fn read_picture(reader:&mut impl io::Read,size:usize) -> io::Result<Bytes> {
    use std::io::Read;
    let mut buffer=Vec::with_capacity(size);
    match reader.take(size as u64).read_to_end(&mut buffer) {
        Ok(n) if n==size=>Ok(Bytes::from(buffer)),
        Err(e) if e.kind()!=io::ErrorKind::BrokenPipe=>Err(e),
        _=>Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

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
    tracks: Value,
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
    closed: bool,
    selection: u64,
    visible: bool,
    sound: bool,
    capture: bool,
    target: Value,
    live: bool,
    frozen: bool,
    local: Option<Clip>,
    image: Option<(u32,u32,Bytes)>,
    fresh: bool,
    shared: bool,
    ready: bool,
    error: &'static str,
    audio_error: &'static str,
    local_failure: Value,
    generation: u64,
    decoder: Option<AbortOnDropHandle<()>>,
    #[cfg(test)]
    source_pid: Option<u32>,
}

impl Panel {
    fn cancel(&mut self, reset: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.decoder = None;
        #[cfg(test)]
        { self.source_pid = None; }
        if let Some(clip) = self.local.as_mut() { clip.suspend(); }
        self.audio_error = "";
        self.error = "";
        self.local_failure = Value::Null;
        if reset {
            self.image = None;
            self.fresh = false;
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
            "decodeFailure":p.local_failure,
        }));
        out["previewAudioError"] = json!((!p.audio_error.is_empty()).then_some(p.audio_error));
        out["previewError"] = json!((!p.error.is_empty()).then_some(p.error));
        out["capturePreview"] = json!(p.capture && !p.live && p.visible);
    }

    pub fn frame(&self) -> Option<(u32, u32, Bytes)> {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        // A non-consuming observer still needs future snapshots to be kept.
        p.shared=true;
        if !p.visible { return None; }
        p.image.clone()
    }

    pub fn poll(&self) -> PreviewUpdate {
        let frame={
            let mut p=self.panel.lock().unwrap_or_else(|e|e.into_inner());
            if !p.visible || !p.ready || p.local.as_ref().is_some_and(|c|!c.video) {
                return PreviewUpdate::Clear;
            }
            if !p.fresh { return PreviewUpdate::Unchanged; }
            p.fresh=false;
            // Screen selection can also supply the phone's one-shot image.
            // Only clone shared pixel buffers, outside the UI upload path.
            if p.shared || (p.capture && !p.live) { p.image.clone() } else { p.image.take() }
        };
        match frame {
            Some((w,h,bytes)) => PreviewUpdate::Frame(w,h,bytes.into()),
            None => PreviewUpdate::Clear,
        }
    }

    pub fn capture_frame(&self) -> Option<(u32,u32,Bytes)> {
        let p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if !p.visible || p.live || !p.capture { return None; }
        p.image.clone()
    }

    #[cfg(test)]
    pub fn source_pid(&self) -> Option<u32> {
        self.panel.lock().unwrap().source_pid
    }

    pub fn configure(&self, config: &Value) {
        let target = Value::Object(["captureMode","captureMonitorId","captureWindowHandle",
            "audioProcessId","regionX","regionY","regionWidth","regionHeight"].into_iter()
            .filter_map(|key| config.get(key).map(|v| (key.to_owned(), v.clone()))).collect());
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.closed || p.target == target { return; }
        p.target = target;
        if !p.live && p.capture { self.restart(&mut p,true); }
    }

    pub fn capture(&self, enabled: bool) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        let enabled = enabled && p.visible && !p.closed;
        if p.capture == enabled { return; }
        p.capture = enabled;
        if p.live { return; }
        if enabled {
            p.selection = p.selection.wrapping_add(1);
            p.local = None;
        }
        self.restart(&mut p,true);
        let _ = self.events.send(Event::Changed);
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
        decoder.decode(true, Some(&device), None).await?;
        Ok(device.peak())
    }

    pub async fn open(&self, id: String, media: Value) -> Result<()> {
        let path = PathBuf::from(media["combinedUrl"].as_str().unwrap_or_default());
        ensure!(!id.is_empty() && media["live"] != true && path.is_absolute(),
            "Для предпросмотра нужен локальный файл.");
        let selection = {
            let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(!p.closed, "Эфир завершён.");
            ensure!(!p.live, "Остановите эфир перед локальным просмотром.");
            p.selection = p.selection.wrapping_add(1);
            p.selection
        };
        ensure!(tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()),
            "Файл не найден.");
        let clip = Clip {
            id, path, position: 0., started: None, paused: true,
            video: media["hasVideo"] != false, audio: media["hasAudio"] != false,
            tracks: ffmpeg::tracks(&media),
            duration: media["duration"].as_f64().unwrap_or_default().max(0.),
        };
        ensure!(clip.video || clip.audio, "В файле нет звука или видео.");
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.selection != selection || p.closed { return Ok(()); }
        ensure!(!p.live, "Остановите эфир перед локальным просмотром.");
        p.capture = false;
        p.local = Some(clip);
        self.restart(&mut p, true);
        let _ = self.events.send(Event::Changed);
        Ok(())
    }

    pub fn replace_tracks(&self, id: &str, selection: &Value) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        let audible = p.sound;
        let Some(clip) = p.local.as_mut() else { return; };
        if clip.id != id || clip.tracks == *selection { return; }
        let refresh = (clip.video && (clip.tracks["subtitle"] != selection["subtitle"]
            || clip.tracks["subStyle"] != selection["subStyle"]))
            || (clip.audio && audible && !clip.paused);
        clip.tracks = selection.clone();
        if refresh { self.restart(&mut p,true); }
    }

    pub fn control(&self, action: &str, position: f64) -> Result<()> {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if action == "stop" {
            p.selection = p.selection.wrapping_add(1);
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
        if p.closed || (p.visible == visible && p.sound == sound) { return; }
        let keep_capture = p.capture && !p.live && visible && p.visible;
        p.visible = visible;
        p.sound = sound;
        if !visible { p.capture = false; }
        if keep_capture { return; }
        self.restart(&mut p, !visible);
    }

    pub fn broadcast(&self, live: bool, frozen: bool) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        if p.live == live && p.frozen == frozen && !frozen { return; }
        p.selection = p.selection.wrapping_add(1);
        p.local = None;
        p.live = live;
        p.frozen = frozen;
        self.restart(&mut p, true);
    }

    pub fn close(&self) {
        let mut p = self.panel.lock().unwrap_or_else(|e| e.into_inner());
        p.cancel(true);
        *p = Panel { generation:p.generation, closed:true, ..Panel::default() };
    }

    fn restart(&self, p: &mut Panel, reset: bool) {
        p.cancel(reset);
        if !p.visible || (!p.live && p.local.is_none() && !p.capture) { return; }
        let paused = p.frozen || p.local.as_ref().is_some_and(|c| c.paused);
        if paused && p.ready { return; }
        let job = Decoder {
            owner: Arc::downgrade(&self.panel), generation: p.generation,
            tools: self.tools.clone(), stream: self.stream.clone(), events: self.events.clone(),
            clip: p.local.clone(), sound: p.sound && !paused && p.local.as_ref().is_none_or(|c| c.audio),
            paused,
        };
        let worker = if p.capture && !p.live {
            self.runtime.spawn(job.capture(p.target.clone()))
        } else {
            // A pause can publish its only fresh IDR synchronously after
            // this method returns. Subscribe before scheduling the decoder
            // or it can miss the frame and wait for the next 400 ms GOP.
            let input=p.live.then(||self.stream.subscribe());
            self.runtime.spawn(job.run(input))
        };
        p.decoder = Some(AbortOnDropHandle::new(worker));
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
            p.image = image.map(|bytes| (WIDTH,HEIGHT,bytes));
            p.fresh = true;
            if let Some(c) = p.local.as_mut()
                && !c.paused && c.started.is_none()
            {
                c.started = Some(Instant::now());
            }
            changed
        });
    }

    async fn capture(self, config: Value) {
        // A fast tab change may invalidate the request before the first
        // scheduled read. Defer opening the device for two UI frames.
        sleep(Duration::from_millis(40)).await;
        if self.capture_until_hidden(&config).await.is_err() {
            self.update(|p| {
                p.ready = false;
                p.image = None;
                p.error = "Источник предпросмотра недоступен. Проверьте выбор окна или монитора.";
                true
            });
        }
    }

    async fn capture_until_hidden(&self, settings: &Value) -> Result<()> {
        use screen::{PREVIEW_HEIGHT as H, PREVIEW_WIDTH as W};
        ensure!(std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1"), "Захват экрана отключён.");
        ensure!(settings["captureMode"].as_str().is_some(), "Не выбран режим захвата.");
        loop {
            match screen::visibility(settings).await? {
                Visibility::Missing => bail!("Окно закрыто."),
                Visibility::Minimized => {
                    self.update(|p| {
                        let changed = p.error.is_empty();
                        p.image = None;
                        p.ready = false;
                        p.error = "Окно свёрнуто.";
                        changed
                    });
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
                Visibility::Visible => {}
            }
            let (mut child, _guards) = screen::preview_stream(&self.tools,settings).await?;
            #[cfg(test)]
            self.update(|p| { p.source_pid = child.id(); false });
            let mut pipe = Pictures::new(child.stdout.take().context("Нет входа предпросмотра.")?)?;
            let receive = async {
                loop {
                    let pixels=timeout(Duration::from_secs(5),pipe.next((W*H*4) as usize)).await??;
                    self.update(|p| {
                        let changed = !p.ready;
                        p.image = Some((W,H,pixels));
                        p.fresh = true;
                        p.error = "";
                        p.ready = true;
                        changed
                    });
                }
                #[allow(unreachable_code)]
                Ok::<_,anyhow::Error>(())
            };
            let hidden = async {
                loop {
                    sleep(Duration::from_millis(400)).await;
                    if screen::visibility(settings).await? != Visibility::Visible { break; }
                }
                Ok::<_,anyhow::Error>(())
            };
            tokio::select! {
                status = receive => {
                    if screen::visibility(settings).await? == Visibility::Visible { return status; }
                }
                status = hidden, if settings["captureMode"] == "window" => status?,
            }
            // Drop this child's pipes and guards before re-checking visibility.
        }
    }

    async fn run(self, mut input: Option<broadcast::Receiver<Bytes>>) {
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
            if !video && speaker.is_none()
                && let Some(c) = source && c.duration > c.position
            {
                // Muted audio-only preview is purely a clock, with no decoder
                // or file I/O until the user actually enables listening.
                sleep(Duration::from_secs_f64((c.duration-c.position).min(31_536_000.))).await;
                break Ok(());
            }
            let result = self.decode(video, speaker.as_ref(), input.take()).await;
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

    async fn decode(&self, video: bool, speaker: Option<&audio::Speaker>,
        subscribed: Option<broadcast::Receiver<Bytes>>) -> Result<()> {
        let private_still = self.paused && video && self.clip.is_some();
        let mut command = self.tools.ffmpeg();
        command.args(["-hide_banner","-nostdin","-nostats","-loglevel",
            if private_still && cfg!(feature="qa") { "verbose" }
            else if private_still { "error" } else { "quiet" },
            "-filter_threads","1","-filter_complex_threads","1","-threads","1"]);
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
                Some(subscribed.unwrap_or_else(||self.stream.subscribe()))
            }
        };
        if video {
            let (prefix,bitmap) = self.clip.as_ref().map(|clip|
                ffmpeg::preview_subtitles(&clip.tracks,&clip.path.to_string_lossy(),clip.position))
                .unwrap_or_default();
            let filter = format!(
                "{prefix}{}scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,\
                 pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=bgra",
                if self.paused { "" } else { "fps=30," }
            );
            let mut args = Vec::new();
            ffmpeg::map_preview(&mut args,&filter,bitmap);
            command.args(args).args(["-an","-threads","1"]);
            if self.paused { command.args(["-frames:v","1"]); }
            command.args(["-pix_fmt","bgra","-f","rawvideo","pipe:1"]);
        } else { command.stdout(Stdio::null()); }
        if private_still { return self.decode_private_still(command).await; }
        let track = format!("0:a:{}", self.clip.as_ref().and_then(|c|c.tracks["audioTrack"].as_u64()).unwrap_or_default());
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
        let stdout = child.stdout.take().map(Pictures::new).transpose()?;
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
                    // This unit starts with PAT/PMT and contains a whole
                    // independent video picture. EOF completes demux probing
                    // immediately. No second GOP or silent audio is needed.
                    if stdin.write_all(&unit).await.is_err() || self.paused { break; }
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let frames = async {
            if let Some(mut out) = stdout {
                let mut first = true;
                loop {
                    let result = timeout(Duration::from_secs(8),out.next(SIZE)).await?;
                    match result {
                        Ok(frame) => self.present(Some(frame)),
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
            if let (Some(device), Some(mut pipe)) = (speaker, stderr)
                && device.receive(&mut pipe).await.is_err()
            {
                self.update(|p| {
                    p.audio_error = "Потеряно устройство вывода звука.";
                    true
                });
                // A disconnected speaker must never stop the picture.
                tokio::io::copy(&mut pipe,&mut tokio::io::sink()).await?;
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

    fn local_failure(&self, failure: Value) {
        self.update(|p| {
            p.local_failure = failure;
            false
        });
    }

    fn local_io_failure(&self, stage: &'static str, error: io::Error) -> io::Error {
        self.local_failure(json!({
            "stage":stage, "ioKind":format!("{:?}",error.kind()), "osCode":error.raw_os_error(),
        }));
        error
    }

    async fn decode_private_still(&self, mut command: tokio::process::Command) -> Result<()> {
        let started = Instant::now();
        let mut child = command.spawn().map_err(|err| self.local_io_failure("spawn",err))?;
        let spawn_ms = started.elapsed().as_millis() as u64;
        let stdout = child.stdout.take().ok_or_else(||
            self.local_io_failure("stdout-handle",io::ErrorKind::BrokenPipe.into()))?;
        let mut pipe = Pictures::new(stdout).map_err(|err| self.local_io_failure("stdout-handle",err))?;
        let stderr = child.stderr.take();
        let read = Arc::new(FrameRead::default());
        let mut trace = PausedStderr::default();
        let mut stdout_finished = false;
        let mut child_exited = false;
        let picture = async {
            let result = pipe.next_traced(SIZE, Some(read.clone())).await;
            stdout_finished = true;
            match result {
                Ok(frame) => {
                    self.present(Some(frame));
                    Ok::<_,anyhow::Error>(true)
                }
                // FFmpeg can close stdout before the process status is
                // available. Keep the exit code and its error category.
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
                Err(err) => Err(self.local_io_failure("frame-read",err).into()),
            }
        };
        let finish = async {
            let wait = async {
                let status = child.wait().await;
                child_exited = status.is_ok();
                status.map_err(|err| self.local_io_failure("child-wait",err))
            };
            let drain = async {
                if let Some(stderr) = stderr { paused_stderr_trace(stderr, &mut trace, started).await; }
            };
            let (status,()) = tokio::join!(wait,drain);
            status.map_err(anyhow::Error::from)
        };
        // The first-frame budget also bounds waiting for the child and stderr
        // after an incomplete read, so diagnostics cannot leave a worker stuck.
        let result = timeout(Duration::from_secs(8),async { tokio::try_join!(picture,finish) }).await;
        let diagnostics = |stage, exit_code: Option<i32>| {
            let bytes = read.bytes.load(Ordering::Relaxed);
            self.local_failure(json!({
                "stage":stage, "exitCode":exit_code, "hint":trace.hint(),
                "elapsedMs":started.elapsed().as_millis() as u64, "spawnMs":spawn_ms,
                "stdoutStarted":bytes > 0 || read.started.load(Ordering::Relaxed),
                "stdoutBytes":bytes, "childExited":child_exited, "stderrEof":trace.eof,
                "ffmpegMs":trace.phases, "fontLoads":trace.font_loads,
            }));
        };
        let (complete,status) = result.map_err(|err| {
            let stage = if stdout_finished { "child-timeout" } else { "first-frame-timeout" };
            diagnostics(stage,None);
            err
        })??;
        if !status.success() {
            diagnostics("child-exit",status.code());
            bail!("Не удалось открыть предпросмотр.");
        }
        if !complete {
            diagnostics("incomplete-frame",status.code());
            bail!("Предпросмотр не вернул целый кадр.");
        }
        Ok(())
    }
}

#[derive(Default)]
struct PausedStderr {
    phases: BTreeMap<&'static str, u64>,
    font_loads: u32,
    hint: Option<&'static str>,
    seen: bool,
    eof: bool,
}

impl PausedStderr {
    fn observe(&mut self, line: &[u8], elapsed_ms: u64) {
        if line.is_empty() { return; }
        self.seen = true;
        let message = String::from_utf8_lossy(line);
        let phase = if message.starts_with("Input #0,") {
            "input"
        } else if message.starts_with("Stream mapping:") {
            "mapping"
        } else if message.starts_with("Output #0, rawvideo,") {
            "rawOutput"
        } else if message.starts_with("[out#0/rawvideo @") && message.contains("video:") {
            "muxSummary"
        } else if message.starts_with("[Parsed_subtitles_") {
            if message.contains("Loading font file") {
                self.font_loads = self.font_loads.saturating_add(1);
                self.phases.insert("lastFontLoad",elapsed_ms);
                "firstFontLoad"
            } else if message.contains("Using font provider") {
                "fontProvider"
            } else if message.contains("fontselect:") {
                "fontSelect"
            } else if message.contains("libass API version") {
                "libass"
            } else {
                "subtitles"
            }
        } else if message.starts_with("[Parsed_scale_") {
            "scale"
        } else {
            ""
        };
        if !phase.is_empty() { self.phases.entry(phase).or_insert(elapsed_ms); }
        if self.hint.is_none() { self.hint = stderr_hint(&message); }
    }

    fn hint(&self) -> Option<&'static str> {
        self.hint.or_else(|| self.seen.then_some("unclassified"))
    }
}

async fn paused_stderr_trace(mut stderr: impl AsyncRead + Unpin, trace: &mut PausedStderr, started: Instant) {
    // Keep draining stderr even past a long line. Only fixed labels, counts
    // and timings survive the reader. Paths, metadata and subtitle text do not.
    const LINE_LIMIT: usize = 512;
    let mut line = Vec::with_capacity(LINE_LIMIT);
    let mut buffer = [0; 4096];
    while let Ok(count) = stderr.read(&mut buffer).await {
        if count == 0 {
            trace.observe(&line,started.elapsed().as_millis() as u64);
            trace.eof = true;
            return;
        }
        for piece in buffer[..count].split_inclusive(|&byte|byte == b'\n') {
            line.extend_from_slice(&piece[..piece.len().min(LINE_LIMIT-line.len())]);
            if piece.ends_with(b"\n") {
                trace.observe(&line,started.elapsed().as_millis() as u64);
                line.clear();
            }
        }
    }
}

fn stderr_hint(message: &str) -> Option<&'static str> {
    let message = message.to_ascii_lowercase();
    [
        ("resource temporarily unavailable","resource-unavailable"),
        ("cannot allocate memory","allocation-failed"),
        ("permission denied","permission-denied"),
        ("no such file or directory","file-not-found"),
        ("unable to open","open-failed"),
        ("error opening input","input-open-failed"),
        ("invalid data found when processing input","invalid-input"),
        ("error while decoding","decode-failed"),
        ("matches no streams","stream-not-found"),
        ("output file is empty","empty-output"),
        ("error reinitializing filters","filter-reinit-failed"),
        ("error initializing","initialization-failed"),
        ("invalid argument","invalid-argument"),
        ("conversion failed","conversion-failed"),
    ].into_iter().find_map(|(signature, hint)| message.contains(signature).then_some(hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_preview_diagnostics_never_include_media_paths() {
        let mut trace = PausedStderr::default();
        assert_eq!(trace.hint(),None);
        trace.observe(b"Unknown error for C:\\Users\\private\\clip.mp4",1);
        assert_eq!(trace.hint(),Some("unclassified"));
        trace.observe(b"[Parsed_subtitles_1 @ 0x1234] Loading font file C:\\secret\\font.ttf",2);
        trace.observe(b"[Parsed_subtitles_1 @ 0x1234] Loading font file C:\\secret\\font2.ttf",3);
        trace.observe(b"Error opening input C:\\Users\\private\\clip.mp4",4);
        assert_eq!(json!({"ffmpegMs":trace.phases,"hint":trace.hint(),"fontLoads":trace.font_loads}),
            json!({"ffmpegMs":{"firstFontLoad":2,"lastFontLoad":3},"hint":"input-open-failed","fontLoads":2}));
    }

    #[tokio::test]
    async fn paused_preview_trace_survives_timeout_with_open_stderr() {
        let (mut output,input) = tokio::io::duplex(16);
        let mut trace = PausedStderr::default();
        let write = async {
            output.write_all(&[b'x'; 800]).await.unwrap();
            output.write_all(b"\n[Parsed_subtitles_1 @ 0x123] Using font provider directwrite\n").await.unwrap();
            // Extend past the pipe capacity so the reader has seen the line.
            output.write_all(&[b'x'; 800]).await.unwrap();
        };
        tokio::select! {
            () = write => {}
            () = paused_stderr_trace(input,&mut trace,Instant::now()) => panic!("stderr closed early"),
        }
        assert!(trace.phases.contains_key("fontProvider"));
        assert!(!trace.eof);
    }

    #[tokio::test]
    async fn gpui_takes_the_original_pixel_buffer_until_a_shared_observer_subscribes() {
        let monitor=Monitor::new(Handle::current(),Tools{data:PathBuf::new(),directory:PathBuf::new()},
            broadcast::channel(1).0,broadcast::channel(1).0);
        let raw=vec![0_u8;SIZE];
        let address=raw.as_ptr();
        {
            let mut p=monitor.panel.lock().unwrap();
            p.visible=true;
            p.live=true;
            p.ready=true;
            p.fresh=true;
            p.image=Some((WIDTH,HEIGHT,Bytes::from(raw)));
        }
        let PreviewUpdate::Frame(WIDTH,HEIGHT,pixels)=monitor.poll() else { panic!("no frame") };
        assert_eq!(pixels.as_ptr(),address);
        assert!(matches!(monitor.poll(),PreviewUpdate::Unchanged));
        {
            let mut p=monitor.panel.lock().unwrap();
            p.fresh=true;
            p.image=Some((WIDTH,HEIGHT,Bytes::from(pixels)));
        }
        let shared=monitor.frame().unwrap().2;
        assert!(matches!(monitor.poll(),PreviewUpdate::Frame(WIDTH,HEIGHT,p) if p[..]==shared[..]));
        assert_eq!(monitor.frame().unwrap().2.as_ptr(),shared.as_ptr());
        monitor.close();
        assert!(matches!(monitor.poll(),PreviewUpdate::Clear));
    }

    #[tokio::test]
    async fn partial_reads_stop_at_the_exact_raw_frame_boundary() {
        let (mut output,mut input)=tokio::io::duplex(3);
        let write=async move {
            output.write_all(b"0123456789abcdef!").await.unwrap();
            output.shutdown().await.unwrap();
        };
        let read=async move {
            let progress = FrameRead::default();
            assert_eq!(&picture(&mut input,8,Some(&progress)).await.unwrap()[..],b"01234567");
            assert!(progress.started.load(Ordering::Relaxed));
            assert_eq!(progress.bytes.load(Ordering::Relaxed),8);
            assert_eq!(&picture(&mut input,8,None).await.unwrap()[..],b"89abcdef");
            assert_eq!(picture(&mut input,8,None).await.unwrap_err().kind(),io::ErrorKind::UnexpectedEof);
        };
        tokio::join!(write,read);
    }

    #[test]
    fn synchronous_reader_never_crosses_a_picture_boundary() {
        let mut input=&b"abcdefghij"[..];
        assert_eq!(&read_picture(&mut input,4).unwrap()[..],b"abcd");
        assert_eq!(&read_picture(&mut input,4).unwrap()[..],b"efgh");
        assert_eq!(read_picture(&mut input,4).unwrap_err().kind(),io::ErrorKind::UnexpectedEof);
    }
}
