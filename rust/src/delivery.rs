//! Public delivery is independent from the local encoder. Reconfiguring or
//! restarting a tunnel must never reset the local timeline.
mod media;
mod measurements;
mod network;
#[cfg(windows)]
mod owned_flow;
mod provider;
mod servers;
mod speed;
mod ssh;
mod tunnel;
mod viewer;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use axum::Router;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

pub(crate) use network::{connect_peer, probe_channel, valid_channel};
use network::{Adapter, Reach, Route};

const PLAYER: &str = "LibVLC/3.0 VRCast";
const UNAVAILABLE: &str = "Служба доставки остановлена.";
const DISABLED: &str = "В автономном режиме сетевые операции отключены.";

fn now_ms() -> i64 { chrono::Utc::now().timestamp_millis() }

fn string(value: &Value) -> &str { value.as_str().unwrap_or_default() }

fn number(value: &Value) -> u32 {
    value.as_u64().and_then(|n| u32::try_from(n).ok())
        .or_else(|| value.as_str()?.parse().ok()).unwrap_or_default()
}

async fn limited_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(response.content_length().is_none_or(|n| n <= limit as u64), "Слишком большой ответ");
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(buffer.len().saturating_add(chunk.len()) <= limit, "Слишком большой ответ");
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

fn process(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

fn find_tool(dir: &Path, name: &str) -> Option<PathBuf> {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if name == "plink" && let Ok(current) = std::env::current_exe()
        && let Some(base) = current.parent()
        && base.join(".payload").is_file() {
        let bundled = base.join("tools").join(&exe);
        if bundled.is_file() { return Some(bundled); }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(dir.to_path_buf())
        .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()))
        .map(|p| p.join(&exe)).find(|p| p.is_file())
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Tools {
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    cloudflared: Option<PathBuf>,
    ssh: Option<PathBuf>,
    plink: Option<PathBuf>,
}

impl Tools {
    fn detect(dir: &Path) -> Self {
        Self {
            ffmpeg: find_tool(dir, "ffmpeg"), ffprobe: find_tool(dir, "ffprobe"),
            cloudflared: find_tool(dir, "cloudflared"), ssh: find_tool(dir, "ssh"),
            plink: find_tool(dir, "plink"),
        }
    }

    fn has_tunnel(&self) -> bool {
        self.cloudflared.is_some() || self.ssh.is_some() || self.plink.is_some()
    }
}

#[derive(Clone)]
struct Options {
    data_dir: PathBuf,
    tools_dir: PathBuf,
    tools: Tools,
    // This listener is public by design. It must expose only the stream,
    // disposable speed samples and the viewer, never the control API.
    port: u16,
    client: reqwest::Client,
    samples: speed::Samples,
    latest: watch::Sender<(u64, i64)>,
    offline: bool,
    #[cfg(all(test, any(windows, target_os = "linux")))]
    marker_stop: Option<tokio_util::sync::CancellationToken>,
}

impl Options {
    fn new(data_dir: PathBuf, tools_dir: PathBuf, port: u16, offline: bool) -> Result<Self> {
        ensure!(port != 0, "Не выбран порт трансляции");
        let client = network::http_client(None)?;
        Ok(Self {
            data_dir, port, client, offline,
            tools: if offline { Tools::default() } else { Tools::detect(&tools_dir) },
            tools_dir,
            samples: speed::Samples::default(), latest: watch::channel((0,0)).0,
            #[cfg(all(test, any(windows, target_os = "linux")))]
            marker_stop: None,
        })
    }

    fn refresh_tools(&mut self) -> bool {
        if self.offline { return false; }
        let mut changed = false;
        // The installer writes these exact names. Do not rescan PATH (which
        // can contain slow network shares) for every quality/volume edit.
        for (name, slot) in [
            ("cloudflared", &mut self.tools.cloudflared),
            ("ffmpeg", &mut self.tools.ffmpeg),
            ("ffprobe", &mut self.tools.ffprobe),
            ("plink", &mut self.tools.plink),
        ] {
            if name == "plink" && slot.as_ref().is_some_and(|p| p.is_file()) { continue; }
            let file = self.tools_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if slot.as_ref() != Some(&file) && file.is_file() {
                *slot = Some(file);
                changed = true;
            }
        }
        changed
    }

    fn latest_segment(&self) -> u64 { self.latest.borrow().0 }

    fn viewer(&self, bind: Route) -> Result<reqwest::Client> {
        if bind.is_some() { network::http_client(bind) } else { Ok(self.client.clone()) }
    }
}

/// Keep hot UI updates (clock, audio levels, queue and logs) out of the
/// delivery loop. Only transitions capable of affecting the route wake it.
#[derive(Clone, Default, PartialEq, Eq)]
struct Air {
    running: bool,
    paused: bool,
    revision: u64,
    source: String,
    ready: bool,
    local_url: String,
    local_available: bool,
    local_live: bool,
    local_error: String,
    local_reconnects: u64,
    remote_live: bool,
    remote_url: String,
    remote_bind: Route,
    remote_path: network::SocketPath,
    remote_error: String,
    remote_reconnects: u64,
    pushing: bool,
    rejected: bool,
    rate: u32,
    remote_budget: u32,
}

impl Air {
    fn read(value: &Value) -> Self {
        let rtsp = &value["rtsp"];
        let remote = &rtsp["remote"];
        let perf = &value["performance"];
        let rate = number(&perf["outputProfile"]["bitrateKbps"]);
        Self {
            running: value["running"] == true || !string(&value["activeKind"]).is_empty(),
            paused: value["playback"]["paused"] == true,
            revision: value["playback"]["revision"].as_u64().unwrap_or_default(),
            source: string(&value["currentId"]).to_owned(),
            ready: value["stream"]["ready"] == true ||
                (value["running"] == true && value["stream"]["serving"] == true),
            local_url: string(&rtsp["url"]).to_owned(),
            local_available: rtsp["available"] == true, local_live: rtsp["live"] == true,
            local_error: string(&rtsp["error"]).to_owned(),
            local_reconnects: rtsp["reconnects"].as_u64().unwrap_or(0),
            remote_live: remote["live"] == true, pushing: remote["pushing"] == true,
            remote_url: string(&remote["url"]).to_owned(),
            remote_bind: string(&remote["bindAddress"]).parse().ok(),
            remote_path: network::SocketPath {
                source: string(&remote["sourceAddress"]).parse().ok(),
                tun_peer: remote["tunPeer"] == true,
            },
            remote_error: string(&remote["error"]).to_owned(),
            remote_reconnects: remote["reconnects"].as_u64().unwrap_or(0),
            rejected: remote["channelRejected"] == true,
            rate: if rate != 0 { rate } else { number(&perf["targetBitrateKbps"]) },
            remote_budget: number(&perf["remoteBudgetKbps"]),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Demand {
    id: u64,
    observed_at: i64,
    latest: u64,
    updated_at: i64,
}

#[derive(Clone)]
struct Snapshot {
    revision: u64,
    public: Value,
    engine: Value,
    config: Arc<Value>,
    routes: Vec<Route>,
    reach: Reach,
    measurements: measurements::Measurements,
}

enum Action {
    Configure(Value, oneshot::Sender<()>),
    Attached(servers::Attachment),
    Measure(bool, oneshot::Sender<Result<()>>),
    Shutdown,
}

struct Handle {
    options: Options,
    actions: mpsc::Sender<Action>,
    air: watch::Sender<Air>,
    demand: watch::Sender<Demand>,
    current: watch::Receiver<Snapshot>,
    changed: broadcast::Sender<()>,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct Delivery(Arc<Handle>);

impl Delivery {
    pub fn new(data_dir: PathBuf, tools_dir: PathBuf, port: u16, config: Value) -> Result<Self> {
        let start = Self::prepare(data_dir, tools_dir, port, config)?;
        Ok(start())
    }

    /// Validate the HTTP client, tools and configuration without starting a
    /// connector. The installer can still roll back at this point.
    pub(crate) fn prepare(data_dir: PathBuf, tools_dir: PathBuf, port: u16, config: Value)
        -> Result<impl FnOnce() -> Self> {
        let offline = std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1");
        let options = Options::new(data_dir, tools_dir, port, offline)?;
        ensure!(config.is_object(), "Настройки доставки должны быть объектом");
        Ok(move || Self::start(options, config))
    }

    fn start(options: Options, config: Value) -> Self {
        let (actions, inbox) = mpsc::channel(16);
        let (air, air_rx) = watch::channel(Air::default());
        let (demand, demand_rx) = watch::channel(Demand::default());
        let (changed, _) = broadcast::channel(16);
        let runner = Runner::new(options.clone(), config, air_rx, demand_rx);
        let (output, current) = watch::channel(runner.snapshot());
        let task = tokio::spawn(runner.run(inbox, output, changed.clone()));
        Self(Arc::new(Handle {
            options, actions, air, demand, current, changed, task: Mutex::new(Some(task)),
        }))
    }

    pub fn status(&self) -> Value { self.0.current.borrow().public.clone() }

    /// Internal profile patch only. May include the existing private server
    /// records. Never expose it to control API responses or event listeners.
    pub fn measurement_patch(&self, config: &Value) -> Option<Value> {
        let view = self.0.current.borrow();
        view.measurements.patch(&view.config, config)
    }

    /// Private engine-only fields. remotePushUrl may contain a publishing key;
    /// never serialize this object as part of the UI or LAN snapshot.
    pub fn engine_overrides(&self) -> Value { self.0.current.borrow().engine.clone() }

    pub fn budget(&self) -> u32 {
        let view = self.0.current.borrow();
        match string(&view.engine["outputMode"]) {
            "tunnel" => number(&view.engine["tunnelBudgetKbps"]),
            "remote" => number(&view.engine["remoteBudgetKbps"]),
            _ => 0,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> { self.0.changed.subscribe() }

    pub fn routes(&self) -> Router { self.0.options.samples.routes() }

    pub fn on_engine_status(&self, status: Value) {
        let air = Air::read(&status);
        self.0.air.send_if_modified(|old| {
            if air == *old { return false; }
            *old = air;
            true
        });
        let latest = string(&status["stream"]["latest"]).rsplit('/').next()
            .and_then(|s| s.strip_prefix("segment-"))
            .and_then(|s| s.strip_suffix(".ts")).and_then(|s| s.parse().ok()).unwrap_or(0);
        let updated = status["stream"]["updatedAt"].as_i64().unwrap_or_default();
        self.0.options.latest.send_if_modified(|previous| {
            if *previous == (latest, updated) { return false; }
            *previous = (latest, updated);
            true
        });
    }

    /// Input from the public listener, excluding our own probes. No viewer IP,
    /// cookies or device identifiers are retained.
    pub fn on_segment(&self, id: u64) {
        let (latest, updated_at) = *self.0.options.latest.borrow();
        if self.0.air.borrow().running && latest >= id && latest - id < 12 {
            self.0.demand.send_replace(Demand { id, observed_at: now_ms(), latest, updated_at });
        }
    }

    pub async fn configure(&self, config: Value) -> Result<()> {
        ensure!(config.is_object(), "Настройки доставки должны быть объектом");
        let (tx, rx) = oneshot::channel();
        self.0.actions.send(Action::Configure(config, tx)).await.map_err(|_| anyhow!(UNAVAILABLE))?;
        rx.await.map_err(|_| anyhow!(UNAVAILABLE))
    }

    /// Called only by the local controller. Persist configPatch privately
    /// before calling configure. Neither configPatch nor /key may reach a LAN client.
    pub async fn request(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let mut current = self.0.options.clone();
        if path == "/api/link/check" && current.offline {
            // Offline operation disables public connectors and downloads,
            // not validation of the locally generated audio/video stream.
            current.tools.ffprobe = find_tool(&current.tools_dir, "ffprobe");
        } else if matches!(path, "/api/link/check" | "/api/servers") || path.ends_with("/remove") {
            current.refresh_tools();
        }
        let options = &current;
        let view = self.0.current.borrow().clone();
        match (method, path) {
            ("POST", "/api/delivery/auto") => {
                let mut out = view.public["delivery"].clone();
                out["configPatch"] = json!({"deliveryAuto": body["auto"] != false});
                Ok(out)
            }
            ("POST", "/api/link/check") => {
                viewer::check(options, &view.public).await
            }
            ("POST", "/api/tunnels/test" | "/api/servers/speedtest") => {
                ensure!(!options.offline, DISABLED);
                let (tx, rx) = oneshot::channel();
                self.0.actions.send(Action::Measure(path == "/api/tunnels/test", tx)).await
                    .map_err(|_| anyhow!(UNAVAILABLE))?;
                rx.await.map_err(|_| anyhow!(UNAVAILABLE))??;
                Ok(self.status())
            }
            ("POST", "/api/servers" | "/api/servers/attach") => {
                let (result, verified) = servers::attach(options, &view, &body, path == "/api/servers").await?;
                ensure!(view.revision == self.0.current.borrow().revision,
                    "Сеть или настройки изменились во время проверки. Повторите подключение.");
                if let Some(record) = verified {
                    self.0.actions.send(Action::Attached(record)).await.map_err(|_| anyhow!(UNAVAILABLE))?;
                }
                Ok(result)
            }
            _ if path.starts_with("/api/servers/") => {
                let result = servers::request(options, &view, method, path, body).await?;
                ensure!(view.revision == self.0.current.borrow().revision,
                    "Сеть или настройки изменились во время проверки. Повторите подключение.");
                Ok(result)
            }
            _ => bail!("Неизвестная команда доставки"),
        }
    }

    pub async fn shutdown(&self) {
        let Some(task) = self.0.task.lock().await.take() else { return };
        let _ = self.0.actions.send(Action::Shutdown).await;
        let _ = task.await;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Local,
    Remote,
    Tunnel,
}

impl Mode {
    fn parse(config: &Value) -> Self {
        match string(&config["outputMode"]) {
            "tunnel" => Self::Tunnel, "remote" => Self::Remote, _ => Self::Local,
        }
    }
    fn name(self) -> &'static str {
        match self { Self::Local => "local", Self::Remote => "remote", Self::Tunnel => "tunnel" }
    }
}

fn automatic(config: &Value) -> bool {
    config["deliveryAuto"].as_bool().unwrap_or_else(|| Mode::parse(config) == Mode::Local)
}

/// A pending OPTIONS check is not a failed server. Prefer the selected server
/// among the live ones, and never switch modes under an active encoder.
fn choice(config: &Value, reach: &Reach, available: bool) -> Option<(Mode, String)> {
    let id = string(&config["activeServerId"]);
    if !automatic(config) { return Some((Mode::parse(config), id.into())); }
    let servers = servers::list(config);
    let live = servers.iter().map(|s| string(&s["id"]))
        .filter(|key| reach.get(*key).is_some_and(|p| p.reachable))
        .min_by_key(|key| *key != id);
    if let Some(selected) = live { return Some((Mode::Remote, selected.to_owned())); }
    if servers.iter().any(|s| !reach.contains_key(string(&s["id"]))) { return None; }
    Some((if available { Mode::Tunnel } else { Mode::Local }, id.to_owned()))
}

struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) { self.0.abort(); }
}

enum Update {
    Adapters(Result<Vec<Adapter>>),
    Probed(u64, Reach),
    Tunnel(u64, Box<tunnel::Status>),
    Test(u64, Value),
    Capacity(u64, Result<(u32, network::SocketPath)>),
}

#[derive(Clone, Copy)]
enum RemoteStage { Checking, Publishing(Instant), Failed(Option<Instant>) }

struct RemoteChange {
    id: String,
    previous: network::Probe,
    stage: RemoteStage,
}

struct Runner {
    opts: Options,
    config: Arc<Value>,
    revision: u64,
    active: (Mode, String),
    adapters: Vec<Adapter>,
    reach: Reach,
    attachment: Option<servers::Attachment>,
    remote_change: Option<RemoteChange>,
    air: watch::Receiver<Air>,
    demand: watch::Receiver<Demand>,
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    adapters_job: Option<Task>,
    probes: Option<Task>,
    pool: Option<(Task, watch::Sender<tunnel::Settings>)>,
    pool_id: u64,
    tunnel: tunnel::Status,
    test: Value,
    test_id: u64,
    test_job: Option<Task>,
    capacity: servers::Capacity,
    measurements: measurements::Measurements,
    last_refresh: Option<Instant>,
}

impl Runner {
    fn new(opts: Options, config: Value, air: watch::Receiver<Air>, demand: watch::Receiver<Demand>) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let active = choice(&config, &Reach::default(), opts.tools.has_tunnel())
            .unwrap_or_else(|| (Mode::parse(&config), string(&config["activeServerId"]).to_owned()));
        Self {
            opts, config: Arc::new(config), revision: 0, active, adapters: Vec::new(),
            reach: Reach::default(), attachment: None, remote_change: None, air, demand, tx, rx,
            adapters_job: None, probes: None,
            pool: None, pool_id: 0, tunnel: tunnel::Status::default(),
            test: json!({"running":false, "current":"", "results":{}}), test_id: 0,
            test_job: None, capacity: servers::Capacity::default(), last_refresh: None,
            measurements: measurements::Measurements::default(),
        }
    }

    fn routes(&self) -> Vec<Route> { network::routes(&self.config, &self.adapters) }

    fn target(&self) -> Option<&Value> {
        if self.active.0 != Mode::Remote { return None; }
        servers::find(&self.config, &self.active.1)
    }

    fn bind(&self) -> Route {
        match self.active.0 {
            Mode::Remote => self.reach.get(&self.active.1).map(|p| p.bound)
                .unwrap_or_else(|| network::pinned(&self.config, &self.adapters)),
            Mode::Tunnel => self.tunnel.bind,
            _ => None,
        }
    }

    fn socket_path(&self, air: &Air) -> network::SocketPath {
        if self.active.0==Mode::Tunnel && self.tunnel.confirmed() && air.running {
            return self.tunnel.path;
        }
        let Some(server) = self.target() else { return network::SocketPath::default() };
        if air.pushing && air.remote_bind == self.bind() && air.remote_url == servers::play_url(server)
            && air.remote_path != network::SocketPath::default() {
            return air.remote_path;
        }
        self.reach.get(&self.active.1).filter(|p| p.reachable)
            .map(|p| p.path).unwrap_or_default()
    }

    fn pending_choice(&self, running: bool) -> bool {
        !running && !self.opts.offline && !self.tunnel.confirmed()
            && choice(&self.config, &self.reach, self.opts.tools.has_tunnel()).is_none()
    }

    fn reason(&self, visible: bool) -> String {
        if !automatic(&self.config) {
            return if self.active.0 == Mode::Local {
                "Режим «только я» — друзья эфир не увидят."
            } else if visible { "Выбрано вручную, ссылка для друзей работает." }
            else { "Выбрано вручную, ссылка для друзей ещё не готова." }.to_owned();
        }
        let servers = servers::list(&self.config);
        if servers.iter().any(|s| !self.reach.contains_key(string(&s["id"]))) && !visible {
            return "Проверяю свой сервер…".into();
        }
        let note = if servers.is_empty() || self.active.0 == Mode::Remote { "" } else { "Свой сервер не отвечает. " };
        let reason = match self.active.0 {
            Mode::Remote if visible => "Свой сервер отвечает — ссылка для друзей идёт через него.",
            Mode::Remote => "Соединение со своим сервером ещё готовится.",
            Mode::Tunnel if visible => "Публичная ссылка работает — друзья видят эфир.",
            Mode::Tunnel if self.tunnel.failed() => "Публичная ссылка пока не поднялась, пробую другие сервисы.",
            Mode::Tunnel => "Поднимаю публичную ссылку для друзей…",
            Mode::Local => "Публичную ссылку поднять нечем (нет компонентов туннеля) — эфир виден только на этом ПК.",
        };
        format!("{note}{reason}")
    }

    fn snapshot(&self) -> Snapshot {
        let air = self.air.borrow();
        let (mode, id) = &self.active;
        let public_port = number(&self.config["port"]);
        let port = u16::try_from(public_port).ok().filter(|n| *n > 0).unwrap_or(self.opts.port);
        let local = format!("http://127.0.0.1:{port}/stream/live.m3u8");
        let local_url = if air.local_url.is_empty() { &local } else { &air.local_url };
        let rtsp_port = url::Url::parse(&air.local_url).ok().and_then(|v| v.port()).unwrap_or(port.saturating_add(1));
        let mut rtsp = network::lan_links(&self.config, &self.adapters, rtsp_port);
        rtsp["available"] = air.local_available.into();
        rtsp["live"] = air.local_live.into();
        rtsp["url"] = air.local_url.clone().into();
        rtsp["error"] = air.local_error.clone().into();
        rtsp["reconnects"] = air.local_reconnects.into();
        let target = self.target();
        let reachable = self.reach.get(id).map(|s| s.reachable);
        let remote_url = target.map(servers::play_url).unwrap_or_default();
        let current_remote = (air.remote_url.is_empty() || air.remote_url == remote_url)
            && air.remote_bind == self.bind();
        let remote_live = air.remote_live && current_remote;
        rtsp["remote"] = if *mode == Mode::Remote {
            json!({"configured":target.is_some(), "live":remote_live,
                "pushing":air.pushing && current_remote, "reachable":reachable, "channelRejected":air.rejected && current_remote,
                "error":if current_remote { air.remote_error.as_str() } else { "" },
                "reconnects":if current_remote { air.remote_reconnects } else { 0 },
                "channel":target.map(servers::channel).unwrap_or_default(), "url":remote_url})
        } else { Value::Null };
        let tun = self.tunnel.public(&self.test, &self.config);
        let hls = string(&tun["url"]);
        // A saved local mode or a surviving idle RTSP process can become
        // ready before the first server check. Starting then would freeze
        // that provisional choice for the entire broadcast.
        let deciding = self.pending_choice(air.running);
        let ready = !deciding && match mode {
            Mode::Local => air.local_live || (air.ready && air.local_url.is_empty()),
            Mode::Remote => target.is_some() && reachable == Some(true) && remote_live && !air.rejected,
            Mode::Tunnel => tun["ready"] == true && air.ready,
        };
        let failed = !deciding && match mode {
            Mode::Tunnel => self.tunnel.failed(),
            Mode::Remote => reachable == Some(false) || (current_remote && air.rejected) || target.is_none(),
            Mode::Local => false,
        };
        let phase = if ready { "ready" } else if failed { "failed" }
            else if *mode == Mode::Tunnel && !hls.is_empty() { "verifying" } else { "preparing" };
        let error = match mode {
            _ if deciding => "",
            Mode::Tunnel => string(&tun["error"]),
            Mode::Remote if current_remote && air.rejected => "Сервер не принял канал.",
            Mode::Remote if failed => "Сервер не отвечает.",
            _ => "",
        };
        let visible = *mode != Mode::Local && ready;
        let mut delivery = json!({
            "mode":mode.name(), "phase":phase, "ready":ready, "error":error,
            "auto":automatic(&self.config), "friendsCanSee":visible,
            "activeServerId":id,
            "friendsReason":self.reason(visible), "quest":viewer::quest(*mode, hls, ready),
        });
        if *mode == Mode::Tunnel { self.tunnel.describe(&mut delivery); }
        if *mode == Mode::Remote && let Some(change) = &self.remote_change {
            let (stage, reason) = match change.stage {
                RemoteStage::Checking => ("checking","Проверяю новый маршрут. Пока работает прежнее подключение."),
                RemoteStage::Publishing(_) => ("checking","Проверяю публикацию по новому маршруту."),
                RemoteStage::Failed(_) if ready => ("failed","Новый маршрут не подошёл. Сохранил прежнее подключение."),
                RemoteStage::Failed(_) => ("failed","Новый маршрут не подошёл. Восстанавливаю прежнее подключение."),
            };
            delivery["routeChange"] = stage.into();
            delivery["friendsReason"] = reason.into();
        }
        let playback = match mode {
            Mode::Tunnel if !hls.is_empty() => hls,
            Mode::Remote if !remote_url.is_empty() => remote_url.as_str(),
            _ => local_url.as_str(),
        };
        let bound = self.bind();
        let path = self.socket_path(&air);
        let vpn = self.uses_vpn(path);
        let mut remote_performance = self.capacity.public(target, vpn);
        if target.is_some() && current_remote && air.running && air.remote_budget > 0 {
            remote_performance["remoteBudgetKbps"] = air.remote_budget.into();
        }
        let status = json!({
            "network":network::network_status(&self.config, &self.adapters, bound, path),
            "delivery":delivery, "linkReady":ready, "rtsp":rtsp, "tunnel":tun,
            "playbackUrl":playback, "localPlaybackUrl":local,
            "servers":servers::public_list(&self.config, &self.reach),
            "remotePerformance":remote_performance,
        });
        let waiting_for_nic = self.last_refresh.is_none()
            && (!string(&self.config["remoteBindName"]).is_empty()
                || !string(&self.config["remoteBindAddress"]).is_empty());
        let push = if self.opts.offline || waiting_for_nic || deciding {
            String::new()
        } else { target.map(|s| servers::push_url(s, None)).unwrap_or_default() };
        let engine = json!({
            "outputMode":mode.name(), "activeServerId":id, "remotePushUrl":push, "remotePlaybackUrl":remote_url,
            "remoteBindAddress":network::route_string(bound),
            "remoteBudgetKbps":self.capacity.budget(target, vpn),
            "remoteCapacityKbps":remote_performance["remoteCapacityKbps"],
            "tunnelBudgetKbps":self.tunnel.budget, "tunnelStartOffset":self.tunnel.offset(),
        });
        Snapshot { revision: self.revision, public: status, engine, config: self.config.clone(),
            routes:self.routes(), reach:self.reach.clone(), measurements:self.measurements.clone() }
    }

    fn uses_vpn(&self, path: network::SocketPath) -> bool {
        path.vpn(&self.adapters, self.bind())
            .unwrap_or_else(|| self.adapters.iter().any(|a| a.vpn))
    }

    fn via_vpn(&self) -> bool {
        self.uses_vpn(self.socket_path(&self.air.borrow()))
    }

    fn publish(&self, output: &watch::Sender<Snapshot>, signal: &broadcast::Sender<()>) {
        let snapshot = self.snapshot();
        let changed = {
            let prev = output.borrow();
            prev.public != snapshot.public || prev.engine != snapshot.engine
        };
        output.send_replace(snapshot);
        if changed { let _ = signal.send(()); }
    }

    fn refresh(&mut self) {
        if self.opts.offline || self.adapters_job.is_some() { return; }
        let tx = self.tx.clone();
        // Enumerate source addresses first so a pinned route is never opened
        // over the system path while its optional RTT check is still running.
        let check = self.last_refresh.is_some()
            && (self.active.0 != Mode::Local || !servers::list(&self.config).is_empty());
        self.adapters_job = Some(Task(tokio::spawn(async move {
            let _ = tx.send(Update::Adapters(network::refresh_adapters(check).await)).await;
        })));
    }

    /// The publisher has a dedicated DESCRIBE watchdog on the actual
    /// channel and source address. A background OPTIONS on a busy uplink
    /// is weaker evidence and must not tear down that live publication.
    fn confirmed_publisher(&self) -> Option<&network::Probe> {
        if self.active.0 != Mode::Remote || self.remote_change.as_ref().is_some_and(|change|
            !matches!(change.stage, RemoteStage::Failed(None))) { return None; }
        let air = self.air.borrow();
        if !air.running || !air.pushing || !air.remote_live || air.rejected { return None; }
        let sample = self.reach.get(&self.active.1)?;
        (sample.reachable && sample.bound == air.remote_bind
            && air.remote_url == servers::play_url(self.target()?)).then_some(sample)
    }

    fn probe(&mut self) {
        if self.opts.offline || self.last_refresh.is_none() || self.probes.is_some()
            || servers::list(&self.config).is_empty() { return; }
        let confirmed = self.confirmed_publisher().map(|_| self.active.1.clone());
        if confirmed.is_some() && servers::list(&self.config).len() == 1 { return; }
        let tx = self.tx.clone();
        let (config, mut reach, routes, rev) = (self.config.clone(), self.reach.clone(), self.routes(), self.revision);
        if let Some(change) = &self.remote_change && matches!(change.stage, RemoteStage::Checking) {
            // A remembered direct route must not override a new explicit
            // selection of the system route (or another network card).
            reach.remove(&change.id);
        }
        self.probes = Some(Task(tokio::spawn(async move {
            let result = servers::probe_all(&config, &routes, reach, confirmed.as_deref()).await;
            let _ = tx.send(Update::Probed(rev, result)).await;
        })));
    }

    fn cancel_test(&mut self) {
        self.test_job = None;
        self.test_id += 1;
        self.test["running"] = false.into();
        self.test["current"] = "".into();
        self.capacity.cancel();
    }

    fn measure(&mut self, tunnels: bool) -> Result<()> {
        ensure!(!self.opts.offline, DISABLED);
        ensure!(!self.air.borrow().running, "Остановите эфир — замер забьёт канал и помешает зрителям.");
        ensure!(self.test_job.is_none(), "Дождитесь окончания текущей проверки.");
        let (tx, opts) = (self.tx.clone(), self.opts.clone());
        self.test_id += 1;
        let n = self.test_id;
        self.test_job = Some(if tunnels {
            ensure!(opts.tools.has_tunnel(), "Компоненты публичной ссылки не найдены.");
            let routes = self.routes();
            self.test = json!({"running":true, "current":"all", "results":{}});
            Task(tokio::spawn(tunnel::test_all(opts, routes, tx, n)))
        } else {
            let target = self.target().cloned().ok_or_else(|| anyhow!("Сначала выберите свой сервер."))?;
            let bind = self.bind();
            self.capacity.begin();
            Task(tokio::spawn(async move {
                let result = speed::measure_server(&opts, &target, bind).await;
                let _ = tx.send(Update::Capacity(n, result)).await;
            }))
        });
        Ok(())
    }

    fn reset_pool(&mut self) {
        self.pool = None;
        self.pool_id += 1;
        self.tunnel = tunnel::Status::default();
    }

    fn select_card(&mut self, next: &Value, same_server: bool) {
        let routes = network::routes(next, &self.adapters);
        let air = self.air.borrow();
        let id = &self.active.1;
        let previous = self.reach.remove(id);
        self.reach.clear();
        self.remote_change = None;
        if same_server && self.active.0 == Mode::Remote && air.running && air.remote_live
            && let Some(previous) = previous.filter(|p| p.reachable && p.bound == air.remote_bind) {
            if previous.bound != routes[0] {
                self.remote_change = Some(RemoteChange {
                    id:id.clone(), previous:previous.clone(), stage:RemoteStage::Checking,
                });
            }
            self.reach.insert(id.clone(), previous);
        }
    }

    fn route_result(&mut self, reach: &mut Reach) {
        let Some(change) = &mut self.remote_change else { return };
        match change.stage {
            RemoteStage::Checking => {
                if let Some(result) = reach.get(&change.id).filter(|r| r.reachable) {
                    if result.bound == change.previous.bound {
                        self.remote_change = None;
                    } else {
                        // OPTIONS is necessary but does not confirm that the
                        // publisher actually started on the selected card.
                        change.stage = RemoteStage::Publishing(Instant::now() + Duration::from_secs(12));
                    }
                    return;
                }
                change.stage = RemoteStage::Failed(Some(Instant::now() + Duration::from_secs(12)));
            }
            RemoteStage::Publishing(_) => return,
            RemoteStage::Failed(_) => {}
        }
        reach.insert(change.id.clone(), change.previous.clone());
    }

    fn monitor_route(&mut self) {
        let Some(change) = &mut self.remote_change else { return };
        let air = self.air.borrow();
        if !air.running || self.active.0 != Mode::Remote || self.active.1 != change.id {
            self.remote_change = None;
            return;
        }
        if let RemoteStage::Failed(deadline) = change.stage {
            // Once the original publisher is back, it may serve indefinitely.
            // If it subsequently disappears, a historic "reachable" result
            // must not overwrite every future probe for this server.
            if air.remote_live && air.pushing && !air.rejected && air.remote_bind == change.previous.bound {
                change.stage = RemoteStage::Failed(None);
            } else if deadline.is_none_or(|until| Instant::now() >= until) {
                self.remote_change = None;
                drop(air);
                self.probe();
            }
            return;
        }
        let RemoteStage::Publishing(deadline) = change.stage else { return };
        let current = self.reach.get(&change.id).is_some_and(|p| p.bound == air.remote_bind);
        if current && air.remote_live && !air.rejected {
            self.remote_change = None;
        } else if Instant::now() >= deadline || current && air.rejected {
            self.reach.insert(change.id.clone(),change.previous.clone());
            change.stage = RemoteStage::Failed(Some(Instant::now() + Duration::from_secs(12)));
        }
    }

    fn reconcile(&mut self) {
        self.monitor_route();
        let running = self.air.borrow().running;
        if (!running || !automatic(&self.config))
            && let Some(next) = choice(&self.config, &self.reach, self.opts.tools.has_tunnel())
            && self.active != next {
            let leaving_local = self.active.0 == Mode::Local && next.0 != Mode::Local;
            self.active = next;
            self.cancel_test();
            self.capacity = servers::Capacity::default();
            // Local-only operation deliberately skips internet checks. Refresh
            // the adapter ranking now instead of waiting for the minute timer.
            if leaving_local { self.refresh(); }
        }
        if self.active.0 != Mode::Tunnel || self.opts.offline || !self.opts.tools.has_tunnel() {
            if self.pool.is_some() { self.reset_pool(); }
            if self.active.0 == Mode::Tunnel {
                self.tunnel = tunnel::Status::unavailable();
            } else { self.tunnel = tunnel::Status::default(); }
            return;
        }
        if self.last_refresh.is_none() || (self.pool.is_none() && self.pending_choice(running)) {
            self.tunnel = tunnel::Status::starting();
            return;
        }
        let mut settings = tunnel::Settings::new(&self.config, self.routes(), &self.reach,
            self.test_job.is_some(), &self.opts.tools);
        settings.observe_path=self.adapters.iter().any(|card|card.vpn);
        if let Some((_, sender)) = self.pool.as_ref() {
            sender.send_if_modified(|current| {
                if *current == settings { return false; }
                *current = settings;
                true
            });
        } else {
            let (sender, receiver) = watch::channel(settings);
            let task = Task(tokio::spawn(tunnel::run(self.opts.clone(), receiver,
                self.air.clone(), self.demand.clone(), self.tx.clone(), self.pool_id)));
            self.pool = Some((task, sender));
        }
    }

    fn apply_config(&mut self, config: Value) {
        if self.opts.refresh_tools() && !self.air.borrow().running && self.tunnel.failed() {
            self.reset_pool();
        }
        let attached = self.attachment.take().filter(|a| a.applies(&config, self.revision, &self.routes()));
        if *self.config == config && attached.is_none() { return; }
        let changed_card = ["routeAuto", "remoteBindName", "remoteBindAddress"].iter()
            .any(|k| self.config[*k] != config[*k]);
        let changed_target = ["activeServerId", "outputMode", "deliveryAuto"].iter()
            .any(|k| self.config[*k] != config[*k]);
        self.measurements.changed(&self.config, &config);
        let server_change = !measurements::same_servers(&self.config, &config);
        let routing_change = changed_card || changed_target || server_change || attached.is_some()
            || self.config["tunnelProvider"] != config["tunnelProvider"];
        if routing_change {
            self.cancel_test();
            self.probes = None;
            self.revision += 1;
        }
        let same_server = !changed_target && measurements::same_server(
            servers::find(&self.config, &self.active.1),servers::find(&config, &self.active.1));
        if !same_server { self.remote_change = None; }
        if changed_card {
            if self.pool.is_some() && self.tunnel.confirmed() && self.air.borrow().running {
                let new_routes = network::routes(&config, &self.adapters);
                if self.tunnel.bind != new_routes[0] { self.tunnel.route_change("checking"); }
            } else {
                self.reset_pool();
            }
            self.select_card(&config, same_server);
            self.refresh();
        } else if server_change {
            self.reach.retain(|id, _| {
                let Some(next) = servers::find(&config, id) else { return false };
                servers::find(&self.config, id).is_some_and(|prev|
                    servers::host(prev) == servers::host(next) && servers::port(prev) == servers::port(next))
            });
        }
        if !changed_card && let Some(proof) = attached {
            self.reach.insert(proof.id, proof.probe);
        }
        if changed_card || !same_server {
            self.capacity = servers::Capacity::default();
        }
        self.config = Arc::new(config);
        if routing_change { self.probe(); }
    }

    fn update(&mut self, event: Update) {
        match event {
            Update::Adapters(result) => {
                self.adapters_job = None;
                let initial = self.last_refresh.replace(Instant::now()).is_none();
                if let Ok(cards) = result {
                    let before = self.routes();
                    self.adapters = cards;
                    let routes = self.routes();
                    if before.iter().any(|a| !routes.contains(a)) || routes.iter().any(|a| !before.contains(a)) {
                        self.measurements = measurements::Measurements::default();
                        self.cancel_test();
                        self.probes = None;
                        self.revision += 1;
                        self.reach.retain(|id, old| routes.contains(&old.bound)
                            || self.remote_change.as_ref().is_some_and(|change| *id == change.id));
                        if !routes.contains(&self.tunnel.bind)
                            && !(self.tunnel.confirmed() && self.air.borrow().running) { self.reset_pool(); }
                    }
                }
                self.probe();
                if initial && (self.active.0 != Mode::Local || !servers::list(&self.config).is_empty()) {
                    self.refresh();
                }
            }
            Update::Probed(rev, mut reach) if rev == self.revision => {
                self.probes = None;
                let before = self.bind();
                if let Some(known) = self.confirmed_publisher() {
                    // This batch may have started before publication became
                    // live. Still update every spare server independently.
                    reach.insert(self.active.1.clone(), known.clone());
                }
                self.route_result(&mut reach);
                self.reach = reach;
                if before != self.bind() {
                    self.cancel_test();
                    self.capacity = servers::Capacity::default();
                }
            }
            Update::Tunnel(id, value) if id == self.pool_id => {
                if !self.air.borrow().running { self.measurements.tunnel(&self.tunnel, &value); }
                self.tunnel = *value;
            }
            Update::Test(id, test) if id == self.test_id => {
                if test["running"] != true { self.test_job = None; }
                self.measurements.report(&self.config, &test);
                self.test = test;
            }
            Update::Capacity(id, result) if id == self.test_id => {
                self.test_job = None;
                let vpn = result.as_ref().ok().and_then(|(_, path)| path.vpn(&self.adapters, self.bind()))
                    .unwrap_or_else(|| self.via_vpn());
                if let Ok((kbps,_)) = &result { self.measurements.server(&self.active.1, vpn, *kbps); }
                self.capacity.finish(result.map(|(kbps,_)| kbps), vpn);
            }
            _ => {}
        }
    }

    async fn run(mut self, mut inbox: mpsc::Receiver<Action>, output: watch::Sender<Snapshot>,
                 signal: broadcast::Sender<()>) {
        let mut poll = tokio::time::interval(Duration::from_secs(15));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut publishing = self.air.borrow().remote_live;
        self.reconcile();
        self.publish(&output, &signal);
        loop {
            let mut configured = None;
            let mut measured = None;
            let deadline = self.remote_change.as_ref().and_then(|change| match change.stage {
                RemoteStage::Publishing(at) => Some(at), RemoteStage::Failed(at) => at, _ => None,
            });
            tokio::select! {
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
                cmd = inbox.recv() => match cmd {
                    None | Some(Action::Shutdown) => break,
                    Some(Action::Configure(config, reply)) => {
                        self.apply_config(config);
                        configured = Some(reply);
                    }
                    Some(Action::Attached(proof)) => {
                        if proof.revision == self.revision { self.attachment = Some(proof); }
                    }
                    Some(Action::Measure(tunnels, reply)) => {
                        measured = Some((reply, self.measure(tunnels)));
                    }
                },
                result = self.air.changed() => {
                    if result.is_err() { break; }
                    if self.air.borrow().running && self.test_job.is_some() { self.cancel_test(); }
                    let live = self.air.borrow().remote_live;
                    if publishing && !live && self.active.0 == Mode::Remote && self.remote_change.is_none() {
                        self.probe();
                    }
                    publishing = live;
                },
                Some(update) = self.rx.recv() => self.update(update),
                _ = poll.tick(), if !self.opts.offline => {
                    if self.last_refresh.is_none_or(|at| at.elapsed() >= Duration::from_secs(55)) {
                        self.refresh();
                    } else { self.probe(); }
                }
            }
            self.reconcile();
            self.publish(&output, &signal);
            if let Some(reply) = configured { let _ = reply.send(()); }
            if let Some((reply, result)) = measured { let _ = reply.send(result); }
        }
        self.cancel_test();
        self.reset_pool();
        self.probes = None;
        self.adapters_job = None;
    }
}

/// Use the actual one-use measurement route and bandwidth decision with
/// the same paced HTTP edge that serves the synthetic HLS viewers.
#[cfg(all(test,target_os="linux"))]
pub(crate) struct TunnelProbe(Options);

#[cfg(all(test,target_os="linux"))]
impl TunnelProbe {
    pub(crate) fn new() -> Result<Self> {
        let mut options=Options::new(PathBuf::new(),PathBuf::new(),8100,true)?;
        options.client=reqwest::Client::builder().no_proxy().timeout(std::time::Duration::from_secs(8)).build()?;
        Ok(Self(options))
    }

    pub(crate) fn routes(&self) -> Router { self.0.samples.routes() }

    pub(crate) async fn measure(&self, base:&str) -> Result<(u32,u32,u32,u32,f64)> {
        ensure!(base.starts_with("http://127.0.0.1:"));
        let speed=speed::measure(&self.0,base).await?;
        let short=speed::short(&self.0,base).await?;
        let budget=media::Budget::from_speed(speed.kbps,speed.ttfb).kbps;
        Ok((speed.kbps,short.kbps,speed.ttfb,budget,media::offset(budget,speed.ttfb)))
    }
}

#[cfg(all(test,target_os="linux"))]
pub(crate) async fn check_recovered_viewer(root:&Path,port:u16,peer:u16,playback:&str)->Result<()> {
    let opts=Options::new(root.to_owned(),root.join("tools"),port,false)?;
    ensure!(playback==format!("rtspt://127.0.0.1:{peer}/live"));
    // Both cases have a valid local HLS origin and a positive status latch.
    // Only the first path has playable media at the viewer's target.
    for (url,expected) in [(playback.to_owned(),true),(format!("{playback}_missing"),false)] {
        let status=json!({"delivery":{"mode":"remote"},"network":{"bound":"127.0.0.1"},
            "rtsp":{"remote":{"url":url,"live":true}},"linkReady":true,"playbackUrl":url});
        let report=viewer::check(&opts,&status).await?;
        let checks=report["checks"].as_array().ok_or_else(||anyhow!("no check results"))?;
        let external=checks.iter().find(|c|c["id"]=="external").ok_or_else(||anyhow!("no viewer read"))?;
        println!("RTSP_VIEWER published={expected} external={} ok={}",external["ok"],report["ok"]);
        ensure!(report["ok"]==expected && external["ok"]==expected && report["url"]==url,
            "incorrect viewer check for loopback media: {checks:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn isolated() -> Options {
        Options::new(PathBuf::new(), PathBuf::new(), 8901, true).unwrap()
    }

    #[test]
    fn profile_change_keeps_delivery_available_only_on_a_serving_broadcast() {
        let mut status=json!({"running":true,"stream":{"ready":false,"serving":true,"state":"switching"}});
        assert!(Air::read(&status).ready);
        status["running"]=json!(false);
        assert!(!Air::read(&status).ready);
        status["running"]=json!(true);
        status["stream"]["serving"]=json!(false);
        assert!(!Air::read(&status).ready);
        status["stream"]=json!({"ready":true});
        assert!(Air::read(&status).ready);
    }

    fn profiles() -> Value {
        json!({
            "port": 8900, "activeServerId":"two", "deliveryAuto":true, "routeAuto":true,
            "servers":[
                {"id":"one","name":"One","host":"first.invalid","publishKey":"private-a","channel":"live"},
                {"id":"two","name":"Two","host":"second.invalid","publishKey":"private-b","hostKey":"fingerprint","channel":"live"}
            ],
        })
    }

    #[test]
    fn auto_keeps_manual_profiles_and_waits_for_server_probes() {
        assert!(automatic(&json!({})));
        assert!(!automatic(&json!({"outputMode":"remote"})));
        assert!(!automatic(&json!({"outputMode":"tunnel"})));
        assert!(!automatic(&json!({"outputMode":"local","deliveryAuto":false})));
        let config = profiles();
        let mut reach = Reach::new();
        assert_eq!(choice(&config, &reach, true), None);
        reach.insert("one".into(), network::Probe::default());
        assert_eq!(choice(&config, &reach, true), None);
        reach.insert("two".into(), network::Probe::default());
        assert_eq!(choice(&config, &reach, true), Some((Mode::Tunnel,"two".into())));
        assert_eq!(choice(&config, &reach, false), Some((Mode::Local,"two".into())));
        reach.get_mut("one").unwrap().reachable = true;
        assert_eq!(choice(&config, &reach, true), Some((Mode::Remote,"one".into())));
        reach.get_mut("two").unwrap().reachable = true;
        assert_eq!(choice(&config, &reach, true), Some((Mode::Remote,"two".into())));
    }

    #[test]
    fn pending_server_check_cannot_advertise_a_saved_mode_or_boot_a_connector() {
        // This is a synchronous state-machine test. There is no runtime,
        // runner loop, network request, child process or real tool path.
        for saved in ["local", "remote", "tunnel"] {
            let mut config = profiles();
            config["outputMode"] = saved.into();
            let mut options = isolated();
            options.offline = false;
            options.tools.cloudflared = Some(PathBuf::new());
            let (_sender, air) = watch::channel(Air {
                ready:true, local_live:true, remote_live:true, pushing:true,
                remote_url:"rtspt://second.invalid:8554/live".into(), ..Air::default()
            });
            let (_, demand) = watch::channel(Demand::default());
            let mut runner = Runner::new(options,config,air,demand);
            runner.last_refresh = Some(Instant::now());
            runner.reach.insert("one".into(), network::Probe::default());
            runner.reconcile();
            let pending = runner.snapshot();
            assert_eq!(pending.public["linkReady"],false);
            assert_eq!(pending.public["delivery"]["phase"],"preparing");
            assert_eq!(pending.engine["remotePushUrl"],"");
            assert!(runner.pool.is_none());
            // The state-machine fixture supplies the final probe itself.
            runner.opts.offline = true;
            runner.reach.insert("two".into(), network::Probe { reachable:true, ..Default::default() });
            runner.reconcile();
            let selected = runner.snapshot();
            assert_eq!(selected.engine["outputMode"],"remote");
            assert_eq!(selected.engine["activeServerId"],"two");
            assert_eq!(selected.public["linkReady"],true);
            assert!(runner.pool.is_none());
        }
    }

    #[test]
    fn measured_socket_overrides_dormant_tun_and_keeps_each_speed_in_its_profile() {
        let mut settings = profiles();
        settings["deliveryAuto"] = false.into();
        settings["outputMode"] = "remote".into();
        settings["servers"][1]["channelKbps"] = json!({"direct":6000,"vpn":2000});
        let (sender,air) = watch::channel(Air::default());
        let (_,demand) = watch::channel(Demand::default());
        let mut runner = Runner::new(isolated(),settings,air,demand);
        let lan = std::net::Ipv4Addr::new(192,168,10,20);
        let tunnel = std::net::Ipv4Addr::new(198,18,0,1);
        runner.adapters = vec![
            Adapter { name:"Ethernet".into(),address:lan,vpn:false,online:true,rtt_ms:12 },
            Adapter { name:"TUN".into(),address:tunnel,vpn:true,online:false,rtt_ms:0 },
        ];
        let direct = network::SocketPath { source:Some(lan),tun_peer:false };
        runner.reach.insert("two".into(),network::Probe {reachable:true,path:direct,..Default::default()});
        assert_eq!(runner.snapshot().public["network"]["route"],"direct");
        runner.update(Update::Capacity(0,Ok((8600,direct))));
        assert_eq!(runner.snapshot().engine["remoteCapacityKbps"],8600);
        let mut state = json!({"running":true,"rtsp":{"remote":{
            "live":true,"pushing":true,"url":"rtspt://second.invalid:8554/live",
            "sourceAddress":tunnel.to_string(),"tunPeer":true
        }}});
        sender.send_replace(Air::read(&state));
        let active = runner.snapshot();
        assert_eq!(active.public["network"]["route"],"vpn");
        assert_eq!(active.public["network"]["bound"],"");
        assert_eq!(active.engine["remoteCapacityKbps"],2000);
        assert_eq!(active.engine["remoteBudgetKbps"],1400);
        assert!(active.public["rtsp"]["remote"].get("sourceAddress").is_none());
        assert!(active.public["rtsp"]["remote"].get("tunPeer").is_none());
        state["rtsp"]["remote"]["url"] = "rtspt://first.invalid:8554/live".into();
        sender.send_replace(Air::read(&state));
        let old = runner.snapshot();
        assert_eq!(old.public["network"]["route"],"direct");
        assert_eq!(old.engine["remoteCapacityKbps"],8600);
        assert_eq!(old.public["linkReady"],false);
    }

    #[tokio::test]
    async fn stale_network_updates_and_manual_route_changes_cannot_announce_the_old_server() {
        let (air, receiver) = watch::channel(Air::default());
        let (_, demand) = watch::channel(Demand::default());
        let mut runner = Runner::new(isolated(), profiles(), receiver, demand);
        let mut reach = Reach::new();
        reach.insert("two".into(), network::Probe { reachable:true, ..network::Probe::default() });
        runner.update(Update::Probed(10, reach.clone()));
        assert!(runner.reach.is_empty());
        runner.update(Update::Probed(0, reach));
        runner.reconcile();
        air.send_replace(Air { running:true, remote_live:true, pushing:true,
            remote_url:"rtspt://second.invalid:8554/live".into(), ..Air::default() });
        assert_eq!(runner.snapshot().public["linkReady"], true);
        let mut changed = profiles();
        changed["servers"][1]["channel"] = "new-channel".into();
        runner.apply_config(changed);
        runner.reconcile();
        let view = runner.snapshot();
        assert_eq!(view.public["playbackUrl"], "rtspt://second.invalid:8554/new-channel");
        assert_eq!(view.public["linkReady"], false);
        assert_eq!(view.public["delivery"]["friendsCanSee"], false);
        assert_eq!(view.public["rtsp"]["remote"]["live"], false);
    }

    #[tokio::test]
    async fn loaded_publisher_is_not_moved_by_a_late_options_result() -> Result<()> {
        let live = Air {
            running:true, remote_live:true, pushing:true, remote_url:"rtspt://second.invalid:8554/live".into(),
            ..Air::default()
        };
        let (sender,air) = watch::channel(live.clone());
        let (_,demand) = watch::channel(Demand::default());
        let mut settings = profiles();
        settings["deliveryAuto"] = false.into();
        settings["outputMode"] = "remote".into();
        let mut runner = Runner::new(isolated(),settings,air,demand);
        runner.reach.insert("two".into(),network::Probe {reachable:true,..Default::default()});
        let ip = std::net::Ipv4Addr::LOCALHOST;
        let mut late = Reach::new();
        late.insert("one".into(),network::Probe {reachable:true,..Default::default()});
        late.insert("two".into(),network::Probe {reachable:true,bound:Some(ip),next:Some(ip),..Default::default()});
        runner.update(Update::Probed(0,late.clone()));
        assert!(runner.reach["one"].reachable);
        assert_eq!(runner.bind(),None);
        assert_eq!(runner.snapshot().public["linkReady"], true);
        sender.send_replace(Air {remote_live:false,pushing:false,..live});
        runner.update(Update::Probed(0,late));
        assert_eq!(runner.bind(),Some(ip));
        assert_eq!(runner.snapshot().public["linkReady"], false);
        Ok(())
    }

    #[tokio::test]
    async fn persisting_completed_measurements_keeps_the_live_publisher_and_private_profile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lib = crate::library::Library::open(dir.path().into(),dir.path().join("tools"))?;
        let mut settings = profiles();
        settings["deliveryAuto"] = false.into();
        settings["outputMode"] = "remote".into();
        settings["tunnelSpeeds"] = json!({"cloudflare":2000,"future":700});
        lib.configure(settings).await?;
        let (_, air) = watch::channel(Air::default());
        let (_, demand) = watch::channel(Demand::default());
        let mut runner = Runner::new(isolated(),lib.config(),air,demand);
        runner.update(Update::Capacity(0, Ok((6300,network::SocketPath::default()))));
        runner.update(Update::Test(0,json!({
            "running":false, "results":{"cloudflare":{"kbps":4000},"serveo":{"error":"not available"}}
        })));
        let before = runner.snapshot();
        let epoch = before.revision;
        assert!(lib.save_measurements(move |profile| before.measurements.patch(&before.config,profile)).await?);
        let saved = lib.config();
        assert_eq!(saved["servers"][1]["publishKey"],"private-b");
        assert_eq!(saved["servers"][1]["channelKbps"]["direct"],6300);
        assert_eq!(saved["tunnelSpeeds"],json!({"cloudflare":3000,"future":700}));
        runner.apply_config(saved.clone());
        let after = runner.snapshot();
        assert_eq!(after.revision,epoch);
        assert_eq!(after.public["remotePerformance"]["remoteSpeedTest"]["kbps"],6300);
        assert!(!lib.save_measurements(move |profile| after.measurements.patch(&after.config,profile)).await?);
        runner.update(Update::Capacity(1, Ok((9999,network::SocketPath::default()))));
        assert!(runner.measurements.patch(&runner.config,&saved).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn live_rtsp_switch_requires_the_new_publisher_and_can_return_to_the_old_route() {
        let current = Air {
            running:true, remote_live:true, pushing:true, remote_url:"rtspt://second.invalid:8554/live".into(),
            ..Air::default()
        };
        let (sender, air) = watch::channel(current.clone());
        let (_, demand) = watch::channel(Demand::default());
        let mut original = profiles();
        original["deliveryAuto"] = false.into();
        original["outputMode"] = "remote".into();
        let mut runner = Runner::new(isolated(), original.clone(), air, demand);
        let ip = std::net::Ipv4Addr::LOCALHOST;
        runner.adapters.push(Adapter{name:"guest".into(),address:ip,vpn:false,online:true,rtt_ms:3});
        runner.reach.insert("two".into(),network::Probe{reachable:true,..Default::default()});
        let mut requested = original.clone();
        requested["remoteBindName"] = "guest".into();
        requested["remoteBindAddress"] = ip.to_string().into();
        requested["routeAuto"] = false.into();
        let candidate = network::Probe {reachable:true,bound:Some(ip),next:Some(ip),..Default::default()};
        for outcome in ["unreachable","rejected","expired","accepted"] {
            runner.apply_config(requested.clone());
            runner.reconcile();
            let before = runner.snapshot();
            assert_eq!(before.public["delivery"]["routeChange"], "checking");
            assert_eq!(before.public["linkReady"], true);
            assert_eq!(before.engine["remoteBindAddress"], "");
            let mut replies = Reach::new();
            if outcome != "unreachable" { replies.insert("two".into(),candidate.clone()); }
            runner.update(Update::Probed(runner.revision,replies));
            runner.reconcile();
            if outcome != "unreachable" {
                let pending = runner.snapshot();
                assert_eq!(pending.engine["remoteBindAddress"], "127.0.0.1");
                assert_eq!(pending.public["linkReady"], false);
                assert_eq!(pending.public["delivery"]["friendsCanSee"],false);
                sender.send_replace(Air {
                    remote_bind:Some(ip), remote_live:outcome == "accepted", rejected:outcome == "rejected",
                    ..current.clone()
                });
                if outcome == "expired" {
                    runner.remote_change.as_mut().unwrap().stage = RemoteStage::Publishing(Instant::now());
                }
                runner.reconcile();
            }
            if outcome == "accepted" {
                assert_eq!(runner.snapshot().engine["remoteBindAddress"], "127.0.0.1");
                assert!(runner.remote_change.is_none());
            } else {
                assert_eq!(runner.snapshot().engine["remoteBindAddress"], "");
                assert_eq!(runner.snapshot().public["delivery"]["routeChange"], "failed");
                sender.send_replace(current.clone());
                runner.apply_config(original.clone());
                runner.reconcile();
            }
            assert_eq!(runner.snapshot().public["linkReady"], true, "{outcome}");
        }
    }

    #[tokio::test]
    async fn rollback_does_not_keep_a_disconnected_publisher_pinned_forever() {
        let current = Air {
            running:true, remote_live:true, pushing:true, remote_url:"rtspt://second.invalid:8554/live".into(),
            ..Air::default()
        };
        let (sender,air) = watch::channel(current.clone());
        let (_,demand) = watch::channel(Demand::default());
        let mut settings = profiles();
        settings["deliveryAuto"] = false.into();
        settings["outputMode"] = "remote".into();
        let mut runner = Runner::new(isolated(),settings,air,demand);
        let original = network::Probe { reachable:true, ..Default::default() };
        runner.reach.insert("two".into(),original.clone());
        runner.remote_change = Some(RemoteChange {
            id:"two".into(), previous:original,
            stage:RemoteStage::Failed(Some(Instant::now()+Duration::from_secs(12))),
        });
        runner.reconcile();
        assert!(runner.confirmed_publisher().is_some());
        assert_eq!(runner.snapshot().public["linkReady"], true);
        sender.send_replace(Air {remote_live:false,pushing:false,..current});
        runner.reconcile();
        assert!(runner.remote_change.is_none());
        let spare = Some(std::net::Ipv4Addr::LOCALHOST);
        let mut reach = Reach::new();
        reach.insert("two".into(),network::Probe {reachable:true,bound:spare,next:spare,..Default::default()});
        runner.update(Update::Probed(runner.revision,reach));
        runner.reconcile();
        assert_eq!(runner.bind(),spare);
        assert_eq!(runner.snapshot().public["linkReady"],false);
    }

    #[tokio::test]
    async fn retained_rtsp_attachment_is_scoped_to_the_verified_endpoint_and_revision() {
        let (_, air) = watch::channel(Air::default());
        let (_, demand) = watch::channel(Demand::default());
        let mut runner = Runner::new(isolated(), profiles(), air, demand);
        let address = std::net::Ipv4Addr::LOCALHOST;
        runner.adapters.push(Adapter {name:"synthetic".into(),address,vpn:false,online:true,rtt_ms:3});
        let mut next = profiles();
        next["servers"][1]["host"] = "127.0.0.1".into();
        let proof = servers::Attachment {
            id:"two".into(),host:"127.0.0.1".into(),port:8554,revision:0,checked:Instant::now(),
            probe:network::Probe {reachable:true,bound:Some(address),next:Some(address),..Default::default()},
        };
        assert!(!proof.applies(&next, 1, &runner.routes()));
        assert!(!proof.applies(&next, 0, &[None]));
        assert!(!proof.applies(&profiles(), 0, &runner.routes()));
        runner.attachment = Some(proof);
        runner.apply_config(next.clone());
        runner.reconcile();
        let selected = runner.snapshot();
        assert_eq!(selected.engine["activeServerId"], "two");
        assert_eq!(selected.engine["remoteBindAddress"], "127.0.0.1");
        assert_eq!(selected.public["linkReady"], false);
        assert!(runner.attachment.is_none());
        next["servers"][1]["rtspPort"] = 8556.into();
        runner.apply_config(next);
        assert!(!runner.reach.contains_key("two"));
    }

    #[tokio::test]
    async fn server_controls_preserve_profile_identity_when_editing_and_removing_a_spare() {
        let mut config = profiles();
        config["outputMode"] = "remote".into();
        let handle = Delivery::start(isolated(), config.clone());
        let key = handle.request("GET","/api/servers/two/key",json!({})).await.unwrap();
        assert_eq!(key["key"],"private-b");
        let repeat = handle.request("POST","/api/servers/two/activate",json!({})).await.unwrap();
        assert_eq!(repeat["configPatch"],json!({}));
        for (command, input) in [
            ("edit", json!({"name":"  Guest server ","host":"rtsp://127.0.0.1:8556/live"})),
            ("channel", json!({"channel":"x".repeat(90)})),
            ("linkmode", json!({"permanent":false,"regenerate":true})),
            ("linkmode", json!({"permanent":true})),
        ] {
            let reply = handle.request("POST",&format!("/api/servers/two/{command}"),input.clone()).await.unwrap();
            let next = &reply["configPatch"]["servers"];
            let server = &next[1];
            assert_eq!(server["id"], "two");
            assert_eq!(server["host"], "127.0.0.1");
            assert_eq!(server["name"], "Guest server");
            assert_eq!(server["rtspPort"], 8556);
            assert_eq!(server["hostKey"], "fingerprint");
            assert_eq!(server["publishKey"], "private-b");
            assert!(!reply["server"].to_string().contains("private"));
            if command == "channel" { assert_eq!(servers::channel(server).len(), 40); }
            if input["permanent"] == false { assert_eq!(servers::channel(server).len(), 11); }
            if input["permanent"] == true { assert_eq!(servers::channel(server), "live"); }
            config["servers"] = next.clone();
            handle.configure(config.clone()).await.unwrap();
        }
        let before = handle.status()["playbackUrl"].clone();
        let spare = handle.request("POST","/api/servers/one/remove",json!({})).await.unwrap();
        assert_eq!(spare["cleaned"],false);
        assert!(spare["configPatch"].get("activeServerId").is_none());
        config["servers"] = spare["configPatch"]["servers"].clone();
        handle.configure(config).await.unwrap();
        assert_eq!(handle.status()["playbackUrl"],before);
        let last = handle.request("POST","/api/servers/two/remove",json!({})).await.unwrap();
        assert_eq!(last["configPatch"]["outputMode"], "local");
        assert_eq!(last["configPatch"]["activeServerId"], "");
        assert_eq!(last["configPatch"]["servers"], json!([]));
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn public_listener_exposes_neither_control_routes_nor_unauthorized_speed_data() {
        let handle = Delivery::start(isolated(), profiles());
        let service = handle.routes();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = Task(tokio::spawn(async move { axum::serve(listener, service).await.unwrap() }));
        let client = &handle.0.options.client;
        for path in ["/api/status","/api/events","/api/pair","/api/servers/two/key",
            "/api/config","/api/servers/speedtest","/stream/speedtest.bin","/stream/speedtest.bin?bad"] {
            let response = client.get(format!("{endpoint}{path}")).send().await.unwrap();
            assert_eq!(response.status(), 404, "{path}");
        }
        assert_eq!(client.post(format!("{endpoint}/api/servers")).send().await.unwrap().status(), 404);
        let view = handle.status().to_string();
        for secret in ["private-a","private-b","publishKey","hostKey","fingerprint"] {
            assert!(!view.contains(secret));
        }
        assert!(handle.request("POST","/api/tunnels/test",json!({})).await.is_err());
        assert!(handle.request("POST","/api/servers/attach",json!({})).await.is_err());
        handle.shutdown().await;
        drop(task);
    }

    #[tokio::test]
    async fn timeline_updates_do_not_trigger_new_delivery_events() {
        let config = json!({"port":8900,"deliveryAuto":false,"outputMode":"local"});
        let delivery = Delivery::start(isolated(), config.clone());
        let mut signal = delivery.subscribe();
        let mut status = json!({"running":true,"currentId":"test","stream":{"ready":true},
            "rtsp":{"live":true,"available":true,"url":"rtsp://127.0.0.1:8901/live"}});
        delivery.on_engine_status(status.clone());
        tokio::time::timeout(Duration::from_secs(3), signal.recv()).await.unwrap().unwrap();
        assert_eq!(delivery.status()["linkReady"], true);
        for n in 0..1000 {
            status["progress"] = json!({"elapsed":n});
            status["stream"]["latest"] = format!("segment-{n}.ts").into();
            delivery.on_engine_status(status.clone());
        }
        delivery.configure(config.clone()).await.unwrap();
        assert!(matches!(signal.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
        delivery.shutdown().await;
        assert!(delivery.configure(config).await.is_err());
        delivery.shutdown().await;
    }
}
