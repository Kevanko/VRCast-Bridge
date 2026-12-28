//! Native VRCast broadcast engine. UI control messages, source preparation,
//! the media clock and RTSP clients use separate bounded channels. No Node
//! service, browser or loopback API is required for the native desktop client.

mod control;
mod ffmpeg;
mod headers;
mod hls;
mod monitor;
mod output;
mod preview;
mod producer;
mod profile;
mod meter;
mod rtsp;
mod screen;
mod session;
mod sources;
mod transport;
#[cfg(test)]
mod tests;

use std::{path::PathBuf, sync::{Arc, RwLock}};

use anyhow::{Context, Result, ensure};
use axum::Router;
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

use ffmpeg::Tools;
use hls::Hls;
use preview::Preview;
use producer::Source;

#[derive(Clone, Debug)]
pub enum Event {
    Changed,
    Ended(String),
    Advanced(String),
    Failed(String, String),
}

/// One consumer can take ownership of GPUI pixels. On an unchanged frame
/// keep the existing RenderImage, including when a movie is paused.
#[derive(Debug)]
pub enum PreviewUpdate {
    Clear,
    Unchanged,
    Frame(u32,u32,Vec<u8>),
}

#[derive(Clone)]
pub struct Engine {
    state: Arc<Shared>,
    commands: mpsc::Sender<Command>,
}

struct Shared {
    tools: Tools,
    library: Option<crate::library::Library>,
    settings: RwLock<Value>,
    status: RwLock<Value>,
    events: broadcast::Sender<Event>,
    transport: broadcast::Sender<Bytes>,
    hls: Hls,
    preview: Preview,
    monitor: monitor::Monitor,
}

enum Action {
    Play(Source),
    Advance(Source),
    Screen,
    Next(Option<Source>),
    Tracks(String,Value),
    Pause,
    Resume,
    RecoverVideo(u64),
    Seek(f64),
    Stop,
    Configure(Value, bool),
    Shutdown,
}

struct Command {
    action: Action,
    done: oneshot::Sender<Result<()>>,
}

impl Engine {
    /// Construct inside the application's Tokio runtime. Heavy probe work runs
    /// after construction and cannot delay the initial GPUI window.
    pub fn new(data_dir: PathBuf, tools_dir: PathBuf, config: Value) -> Result<Self> {
        Self::with_library(data_dir,tools_dir,config,None)
    }

    pub(crate) fn with_library(data_dir:PathBuf,tools_dir:PathBuf,config:Value,
                               library:Option<crate::library::Library>) -> Result<Self> {
        let handle = tokio::runtime::Handle::try_current().context("Нет рабочего потока эфира.")?;
        let (commands, rx) = mpsc::channel(32);
        let tools = Tools { data: data_dir, directory: tools_dir };
        let events = broadcast::channel(64).0;
        let transport = broadcast::channel(128).0;
        let state = Arc::new(Shared {
            monitor: monitor::Monitor::new(handle.clone(), tools.clone(), transport.clone(), events.clone()),
            tools, events, transport, library,
            settings: RwLock::new(config.clone()),
            status: RwLock::new(json!({
                "activeKind":null,"running":false,"currentId":null,"progress":null,
                "playback":{"busy":false,"paused":false},
                "stream":{"ready":false,"state":"starting","segmentCount":0},
                "rtsp":{"available":false,"live":false,"url":""},
                "performance":{"hardware":false,"encoder":"Процессор"}
            })),
            hls: Hls::default(),
            preview: Preview::default(),
        });
        state.monitor.configure(&config);
        handle.spawn(session::run(state.clone(), config, rx));
        Ok(Self { state, commands })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.state.events.subscribe()
    }

    /// Complete TS access units, with PAT + PMT preceding every IDR.
    pub fn subscribe_transport(&self) -> broadcast::Receiver<Bytes> {
        self.state.transport.subscribe()
    }

    pub fn status(&self) -> Value {
        let mut status = self.state.status.read().unwrap_or_else(|e| e.into_inner()).clone();
        self.state.monitor.status(&mut status);
        status
    }

    pub fn routes(&self) -> Router { self.state.hls.routes() }

    async fn dispatch(&self, action: Action) -> Result<()> {
        let (done, result) = oneshot::channel();
        self.commands.send(Command { action, done }).await
            .map_err(|_| anyhow::anyhow!("Эфир завершён."))?;
        result.await.context("Компонент эфира остановлен.")?
    }

    pub async fn play(&self, id: String, media: Value, position: f64) -> Result<()> {
        self.dispatch(Action::Play(Source::from_media(id, media, position)?)).await
    }

    /// A fallback after EOF is still an automatic selection. Confirm it
    /// to the scheduler only when the replacement supplies a keyframe.
    pub(crate) async fn advance(&self,id:String,media:Value)->Result<()> {
        self.dispatch(Action::Advance(Source::from_media(id,media,0.)?)).await
    }

    /// Pre-open the successor near EOF, keeping only a short bounded pre-roll.
    /// Empty id + null clears the queued successor after a reorder or removal.
    pub async fn queue_next(&self, id: String, media: Value) -> Result<()> {
        let next = if id.is_empty() && media.is_null() {
            None
        } else {
            Some(Source::from_media(id, media, 0.)?)
        };
        self.dispatch(Action::Next(next)).await
    }

    pub async fn screen(&self) -> Result<()> { self.dispatch(Action::Screen).await }

    /// Apply a resolved track selection without replacing a source that was
    /// opened while the library was reading metadata or locating subtitles.
    pub async fn replace_tracks(&self, id: String, media: Value) -> Result<()> {
        ensure!(!id.is_empty() && media.is_object(), "Некорректный выбор дорожек.");
        self.dispatch(Action::Tracks(id,ffmpeg::tracks(&media))).await
    }

    pub async fn pause(&self) -> Result<()> { self.dispatch(Action::Pause).await }
    pub async fn resume(&self) -> Result<()> { self.dispatch(Action::Resume).await }

    /// Reopen only the media producer for the on-air selection the user saw.
    /// A queued click must never restart a newer source or a stopped show.
    pub async fn recover_video(&self, revision:u64) -> Result<()> {
        self.dispatch(Action::RecoverVideo(revision)).await
    }

    pub async fn seek(&self, position: f64) -> Result<()> {
        ensure!(position.is_finite(), "Некорректная позиция.");
        self.dispatch(Action::Seek(position)).await
    }

    pub async fn stop(&self) -> Result<()> { self.dispatch(Action::Stop).await }

    pub async fn configure(&self, config: Value) -> Result<()> {
        self.configure_selection(config,false).await
    }

    pub(crate) async fn configure_selection(&self, config: Value, retry_fps:bool) -> Result<()> {
        ensure!(config.is_object(), "Некорректные настройки эфира.");
        self.dispatch(Action::Configure(config,retry_fps)).await
    }

    pub async fn sources(&self) -> Result<Value> { sources::list(&self.state.tools).await }

    pub async fn windows(&self) -> Result<Value> {
        let windows=sources::windows().await?;
        #[cfg(windows)]
        let windows=sources::with_icons(windows).await;
        Ok(Value::Array(windows))
    }

    /// A snapshot of the selected capture target, only on explicit request.
    pub async fn capture_preview(&self) -> Result<Vec<u8>> {
        ensure!(!self.commands.is_closed(), "Эфир завершён.");
        let active = self.state.status.read().unwrap_or_else(|e|e.into_inner())["activeKind"].clone();
        if active == "screen" { return self.preview().await; }
        ensure!(active.is_null(), "Предпросмотр уже показывает эфир.");
        if let Some((w,h,pixels)) = self.state.monitor.capture_frame() {
            return tokio::task::spawn_blocking(move || {
                let mut rgb = Vec::with_capacity((w*h*3) as usize);
                for p in pixels.chunks_exact(4) { rgb.extend_from_slice(&[p[2],p[1],p[0]]); }
                let mut jpeg = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg,84)
                    .encode(&rgb,w,h,image::ExtendedColorType::Rgb8)?;
                Ok(jpeg)
            }).await?;
        }
        let config = self.state.settings.read().unwrap_or_else(|e| e.into_inner()).clone();
        screen::preview(&self.state.tools, &config).await
    }

    /// Local inspection is independent of every output, including the phone.
    pub async fn local_open(&self, id: String, media: Value) -> Result<()> {
        ensure!(!self.commands.is_closed(), "Эфир завершён.");
        self.state.monitor.open(id, media).await
    }

    pub async fn local_control(&self, action: &str, position: f64) -> Result<()> {
        ensure!(!self.commands.is_closed(), "Эфир завершён.");
        self.state.monitor.control(action, position)
    }

    pub fn preview_options(&self, visible: bool, sound: bool) {
        if !self.commands.is_closed() { self.state.monitor.options(visible, sound); }
    }

    /// Opt in only while the user is looking at the screen source picker.
    /// This stream never enters the public relay, even while on standby.
    pub fn capture_options(&self, enabled: bool) {
        if !self.commands.is_closed() { self.state.monitor.capture(enabled); }
    }

    /// Latest packed BGRA frame. Cloning Bytes keeps this call independent
    /// of the GPU upload time and never holds a lock during rendering.
    pub fn preview_frame(&self) -> Option<(u32, u32, Bytes)> {
        self.state.monitor.frame()
    }

    pub fn poll_preview(&self) -> PreviewUpdate {
        self.state.monitor.poll()
    }

    /// The broadcast preview uses the same TS as the viewer. Idle requests
    /// return the release artwork directly and never launch a decoder.
    pub async fn preview(&self) -> Result<Vec<u8>> {
        ensure!(!self.commands.is_closed(), "Эфир завершён.");
        let held = {
            let status = self.state.status.read().unwrap_or_else(|e| e.into_inner());
            if status["running"] != true { return Ok(ffmpeg::STANDBY.to_vec()); }
            let playback = &status["playback"];
            if playback["stillReady"] == true { playback["revision"].as_u64() } else { None }
        };
        self.state.preview.read(&self.state.tools, &self.state.transport,held).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        if self.commands.is_closed() { return Ok(()); }
        self.dispatch(Action::Shutdown).await
    }
}
