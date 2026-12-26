//! Public delivery is independent from the local encoder. Reconfiguring or
//! restarting a tunnel must never reset the local timeline.
mod media;
mod network;
mod provider;
mod servers;
mod speed;
mod ssh;
mod tunnel;
mod viewer;

use std::net::Ipv4Addr;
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

pub(crate) use network::probe_channel;
use network::{Adapter, Bridge, Reach, Route};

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
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(dir.to_path_buf())
        .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()))
        .map(|p| p.join(&exe)).find(|p| p.is_file())
}

#[derive(Clone, Default)]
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
    tools: Tools,
    // This listener is public by design. It must expose only the stream,
    // disposable speed samples and the viewer, never the control API.
    port: u16,
    client: reqwest::Client,
    samples: speed::Samples,
    offline: bool,
}

impl Options {
    fn new(data_dir: PathBuf, tools_dir: PathBuf, port: u16, offline: bool) -> Result<Self> {
        ensure!(port != 0, "Не выбран порт трансляции");
        let client = reqwest::Client::builder().no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(9))
            .pool_idle_timeout(Duration::from_secs(35))
            .user_agent(PLAYER).build()?;
        Ok(Self {
            data_dir, port, client, offline,
            tools: if offline { Tools::default() } else { Tools::detect(&tools_dir) },
            samples: speed::Samples::default(),
        })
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
    remote_live: bool,
    pushing: bool,
    rejected: bool,
    rate: u32,
    congestion: u8,
}

impl Air {
    fn read(value: &Value) -> Self {
        let rtsp = &value["rtsp"];
        let remote = &rtsp["remote"];
        let perf = &value["performance"];
        let backlog = perf["remoteBacklogSec"].as_f64().unwrap_or_default();
        let rate = number(&perf["outputProfile"]["bitrateKbps"]);
        Self {
            running: value["running"] == true || !string(&value["activeKind"]).is_empty(),
            paused: value["playback"]["paused"] == true,
            revision: value["playback"]["revision"].as_u64().unwrap_or_default(),
            source: string(&value["currentId"]).to_owned(),
            ready: value["stream"]["ready"] == true,
            local_url: string(&rtsp["url"]).to_owned(),
            local_available: rtsp["available"] == true, local_live: rtsp["live"] == true,
            remote_live: remote["live"] == true, pushing: remote["pushing"] == true,
            rejected: remote["channelRejected"] == true,
            rate: if rate != 0 { rate } else { number(&perf["targetBitrateKbps"]) },
            congestion: if backlog > 1.0 { 2 } else if backlog > 0.2 { 1 } else { 0 },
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
}

enum Action {
    Configure(Value, oneshot::Sender<()>),
    Measure(bool, oneshot::Sender<Result<()>>),
    Shutdown,
}

struct Handle {
    options: Options,
    actions: mpsc::Sender<Action>,
    air: watch::Sender<Air>,
    latest: watch::Sender<(u64, i64)>,
    demand: watch::Sender<Demand>,
    current: watch::Receiver<Snapshot>,
    changed: broadcast::Sender<()>,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct Delivery(Arc<Handle>);

impl Delivery {
    pub fn new(data_dir: PathBuf, tools_dir: PathBuf, port: u16, config: Value) -> Result<Self> {
        let offline = std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1");
        Self::start(Options::new(data_dir, tools_dir, port, offline)?, config)
    }

    fn start(options: Options, config: Value) -> Result<Self> {
        ensure!(config.is_object(), "Настройки доставки должны быть объектом");
        let (actions, inbox) = mpsc::channel(16);
        let (air, air_rx) = watch::channel(Air::default());
        let (demand, demand_rx) = watch::channel(Demand::default());
        let (latest, _) = watch::channel((0, 0));
        let (changed, _) = broadcast::channel(16);
        let runner = Runner::new(options.clone(), config, air_rx, demand_rx);
        let (output, current) = watch::channel(runner.snapshot());
        let task = tokio::spawn(runner.run(inbox, output, changed.clone()));
        Ok(Self(Arc::new(Handle {
            options, actions, air, latest, demand, current, changed, task: Mutex::new(Some(task)),
        })))
    }

    pub fn status(&self) -> Value { self.0.current.borrow().public.clone() }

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
        self.0.latest.send_replace((latest, updated));
    }

    /// Input from the public listener, excluding our own probes. No viewer IP,
    /// cookies or device identifiers are retained.
    pub fn on_segment(&self, id: u64) {
        let (latest, updated_at) = *self.0.latest.borrow();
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
        let options = &self.0.options;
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
            _ if path == "/api/servers" || path.starts_with("/api/servers/") => {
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
    Capacity(u64, Result<u32>),
}

struct Runner {
    opts: Options,
    config: Arc<Value>,
    revision: u64,
    active: (Mode, String),
    adapters: Vec<Adapter>,
    reach: Reach,
    air: watch::Receiver<Air>,
    demand: watch::Receiver<Demand>,
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    adapters_job: Option<Task>,
    probes: Option<Task>,
    bridge: Option<(String, u16, Ipv4Addr, Bridge)>,
    pool: Option<(Task, watch::Sender<tunnel::Settings>)>,
    pool_id: u64,
    tunnel: tunnel::Status,
    test: Value,
    test_id: u64,
    test_job: Option<Task>,
    capacity: servers::Capacity,
    last_refresh: Option<Instant>,
}

impl Runner {
    fn new(opts: Options, config: Value, air: watch::Receiver<Air>, demand: watch::Receiver<Demand>) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let active = choice(&config, &Reach::default(), opts.tools.has_tunnel())
            .unwrap_or_else(|| (Mode::parse(&config), string(&config["activeServerId"]).to_owned()));
        Self {
            opts, config: Arc::new(config), revision: 0, active, adapters: Vec::new(),
            reach: Reach::default(), air, demand, tx, rx,
            adapters_job: None, probes: None, bridge: None,
            pool: None, pool_id: 0, tunnel: tunnel::Status::default(),
            test: json!({"running":false, "current":"", "results":{}}), test_id: 0,
            test_job: None, capacity: servers::Capacity::default(), last_refresh: None,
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
        let target = self.target();
        let reachable = self.reach.get(id).map(|s| s.reachable);
        let remote_url = target.map(servers::play_url).unwrap_or_default();
        rtsp["remote"] = if *mode == Mode::Remote {
            json!({"configured":target.is_some(), "live":air.remote_live,
                "pushing":air.pushing, "reachable":reachable, "channelRejected":air.rejected,
                "channel":target.map(servers::channel).unwrap_or_default(), "url":remote_url})
        } else { Value::Null };
        let tun = self.tunnel.public(&self.test, &self.config);
        let hls = string(&tun["url"]);
        let ready = match mode {
            Mode::Local => air.local_live || (air.ready && !air.local_available),
            Mode::Remote => target.is_some() && reachable == Some(true) && air.remote_live && !air.rejected,
            Mode::Tunnel => tun["ready"] == true && air.ready,
        };
        let failed = match mode {
            Mode::Tunnel => self.tunnel.failed(),
            Mode::Remote => reachable == Some(false) || air.rejected || target.is_none(),
            Mode::Local => false,
        };
        let phase = if ready { "ready" } else if failed { "failed" }
            else if *mode == Mode::Tunnel && !hls.is_empty() { "verifying" } else { "preparing" };
        let error = match mode {
            Mode::Tunnel => string(&tun["error"]),
            Mode::Remote if air.rejected => "Сервер не принял канал.",
            Mode::Remote if failed => "Сервер не отвечает.",
            _ => "",
        };
        let visible = *mode != Mode::Local && ready;
        let mut delivery = json!({
            "mode":mode.name(), "phase":phase, "ready":ready, "error":error,
            "auto":automatic(&self.config), "friendsCanSee":visible,
            "friendsReason":self.reason(visible), "quest":viewer::quest(*mode, hls, ready),
        });
        if *mode == Mode::Tunnel { self.tunnel.describe(&mut delivery); }
        let playback = match mode {
            Mode::Tunnel if !hls.is_empty() => hls,
            Mode::Remote if !remote_url.is_empty() => remote_url.as_str(),
            _ => local_url.as_str(),
        };
        let bound = self.bind();
        let status = json!({
            "network":network::network_status(&self.config, &self.adapters, bound),
            "delivery":delivery, "linkReady":ready, "rtsp":rtsp, "tunnel":tun,
            "playbackUrl":playback, "localPlaybackUrl":local,
            "servers":servers::public_list(&self.config, &self.reach),
            "remotePerformance":self.capacity.public(target, self.via_vpn()),
        });
        let bridge = self.bridge.as_ref().map(|(_, _, _, b)| b.port);
        let push = if self.opts.offline || (bound.is_some() && bridge.is_none()) {
            String::new()
        } else { target.map(|s| servers::push_url(s, bridge)).unwrap_or_default() };
        let engine = json!({
            "outputMode":mode.name(), "activeServerId":id, "remotePushUrl":push,
            "remoteBindAddress":network::route_string(bound),
            "remoteBudgetKbps":self.capacity.budget(target, self.via_vpn()),
            "tunnelBudgetKbps":self.tunnel.budget, "tunnelStartOffset":self.tunnel.offset(),
        });
        Snapshot { revision: self.revision, public: status, engine, config: self.config.clone(),
            routes:self.routes(), reach:self.reach.clone() }
    }

    fn via_vpn(&self) -> bool {
        self.bind().is_none() && self.adapters.iter().any(|a| a.vpn)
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
        let check = self.active.0 != Mode::Local || !servers::list(&self.config).is_empty();
        self.adapters_job = Some(Task(tokio::spawn(async move {
            let _ = tx.send(Update::Adapters(network::refresh_adapters(check).await)).await;
        })));
        self.last_refresh = Some(Instant::now());
    }

    fn probe(&mut self) {
        if self.opts.offline || self.probes.is_some() || servers::list(&self.config).is_empty() { return; }
        let tx = self.tx.clone();
        let (config, reach, routes, rev) = (self.config.clone(), self.reach.clone(), self.routes(), self.revision);
        self.probes = Some(Task(tokio::spawn(async move {
            let result = servers::probe_all(&config, &routes, reach).await;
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

    async fn reconcile(&mut self) {
        let running = self.air.borrow().running;
        if (!running || !automatic(&self.config))
            && let Some(next) = choice(&self.config, &self.reach, self.opts.tools.has_tunnel())
            && self.active != next {
            self.active = next;
            self.cancel_test();
            self.capacity = servers::Capacity::default();
        }
        let bind = self.bind();
        let target = self.target();
        let desired = target.zip(bind).map(|(s, ip)| (servers::host(s).to_owned(), servers::port(s), ip));
        let matches = self.bridge.as_ref().map(|(h, p, a, _)| (h.clone(), *p, *a)) == desired;
        if !matches {
            self.bridge = None;
            if let Some((host, port, ip)) = desired && !self.opts.offline
                && let Ok(bridge) = Bridge::open(host.clone(), port, ip).await {
                self.bridge = Some((host, port, ip, bridge));
            }
        }
        if self.active.0 != Mode::Tunnel || self.opts.offline || !self.opts.tools.has_tunnel() {
            if self.pool.is_some() { self.reset_pool(); }
            if self.active.0 == Mode::Tunnel {
                self.tunnel = tunnel::Status::unavailable();
            } else { self.tunnel = tunnel::Status::default(); }
            return;
        }
        let settings = tunnel::Settings::new(&self.config, self.routes(), &self.reach, self.test_job.is_some());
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
        if *self.config == config { return; }
        let changed_card = ["routeAuto", "remoteBindName", "remoteBindAddress"].iter()
            .any(|k| self.config[*k] != config[*k]);
        let changed_target = ["activeServerId", "outputMode", "deliveryAuto"].iter()
            .any(|k| self.config[*k] != config[*k]);
        let server_change = self.config["servers"] != config["servers"];
        if changed_card || changed_target || server_change || self.config["tunnelProvider"] != config["tunnelProvider"] {
            self.cancel_test();
            self.probes = None;
            self.revision += 1;
        }
        if changed_card {
            self.reset_pool();
            self.reach.clear();
            self.refresh();
        } else if server_change {
            self.reach.retain(|id, _| {
                let Some(next) = servers::find(&config, id) else { return false };
                servers::find(&self.config, id).is_some_and(|prev|
                    servers::host(prev) == servers::host(next) && servers::port(prev) == servers::port(next))
            });
        }
        if changed_card || changed_target || servers::find(&self.config, &self.active.1) != servers::find(&config, &self.active.1) {
            self.capacity = servers::Capacity::default();
        }
        self.config = Arc::new(config);
        if changed_card || changed_target || server_change { self.probe(); }
    }

    fn update(&mut self, event: Update) {
        match event {
            Update::Adapters(result) => {
                self.adapters_job = None;
                if let Ok(cards) = result {
                    let before = self.routes();
                    self.adapters = cards;
                    let routes = self.routes();
                    if before.iter().any(|a| !routes.contains(a)) || routes.iter().any(|a| !before.contains(a)) {
                        self.cancel_test();
                        self.probes = None;
                        self.revision += 1;
                        self.reach.retain(|_, old| routes.contains(&old.bound));
                        if !routes.contains(&self.tunnel.bind) { self.reset_pool(); }
                    }
                }
                self.probe();
            }
            Update::Probed(rev, reach) if rev == self.revision => {
                self.probes = None;
                let before = self.bind();
                self.reach = reach;
                if before != self.bind() {
                    self.cancel_test();
                    self.capacity = servers::Capacity::default();
                }
            }
            Update::Tunnel(id, value) if id == self.pool_id => { self.tunnel = *value; }
            Update::Test(id, test) if id == self.test_id => {
                if test["running"] != true { self.test_job = None; }
                self.test = test;
            }
            Update::Capacity(id, result) if id == self.test_id => {
                self.test_job = None;
                self.capacity.finish(result);
            }
            _ => {}
        }
    }

    async fn run(mut self, mut inbox: mpsc::Receiver<Action>, output: watch::Sender<Snapshot>,
                 signal: broadcast::Sender<()>) {
        let mut poll = tokio::time::interval(Duration::from_secs(15));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        self.reconcile().await;
        self.publish(&output, &signal);
        loop {
            let mut configured = None;
            let mut measured = None;
            tokio::select! {
                cmd = inbox.recv() => match cmd {
                    None | Some(Action::Shutdown) => break,
                    Some(Action::Configure(config, reply)) => {
                        self.apply_config(config);
                        configured = Some(reply);
                    }
                    Some(Action::Measure(tunnels, reply)) => {
                        measured = Some((reply, self.measure(tunnels)));
                    }
                },
                result = self.air.changed() => {
                    if result.is_err() { break; }
                    if self.air.borrow().running && self.test_job.is_some() { self.cancel_test(); }
                },
                Some(update) = self.rx.recv() => self.update(update),
                _ = poll.tick(), if !self.opts.offline => {
                    if self.last_refresh.is_none_or(|at| at.elapsed() >= Duration::from_secs(55)) {
                        self.refresh();
                    } else { self.probe(); }
                }
            }
            if self.active.0 == Mode::Remote {
                let air = self.air.borrow().clone();
                self.capacity.observe(&air, number(&self.config["videoBitrate"]));
            }
            self.reconcile().await;
            self.publish(&output, &signal);
            if let Some(reply) = configured { let _ = reply.send(()); }
            if let Some((reply, result)) = measured { let _ = reply.send(result); }
        }
        self.cancel_test();
        self.reset_pool();
        self.probes = None;
        self.adapters_job = None;
        self.bridge = None;
    }
}
