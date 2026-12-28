//! Pool selection, generation-safe verification, failover and rate control.
//! Only worker-owned child processes are replaced during recovery.
#[cfg(all(test, any(windows, target_os = "linux")))]
#[path = "markers.rs"]
mod markers;

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

use super::{
    Air, Demand, Options, Task, Tools, Update, media::{self, Budget, Failure, Sample},
    network::{self, Reach, Route}, now_ms, number,
    provider::{self, Provider}, servers, speed::{self, Speed}, string,
};

fn secs(n: u64) -> Duration { Duration::from_secs(n) }
fn ms(n: u64) -> Duration { Duration::from_millis(n) }

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Settings {
    pub observe_path: bool,
    preferred: Option<Provider>,
    routes: Vec<Route>,
    speeds: Value,
    own_server: String,
    testing: bool,
    tools: Tools,
}

impl Settings {
    pub fn new(config: &Value, routes: Vec<Route>, reach: &Reach, testing: bool, tools: &Tools) -> Self {
        let own = servers::list(config).iter().find(|s|
            reach.get(string(&s["id"])).is_some_and(|p| p.reachable));
        Self {
            preferred: Provider::ALL.into_iter().find(|p| p.key() == string(&config["tunnelProvider"])),
            observe_path:false,
            speeds: config["tunnelSpeeds"].clone(), routes, testing, tools:tools.clone(),
            own_server: own.map(|s| string(&s["name"]).to_owned()).unwrap_or_default(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Status {
    state: &'static str,
    provider: Option<Provider>,
    base: String,
    serves: Option<bool>,
    metrics: Value,
    error: String,
    speeds: Value,
    options: Vec<Value>,
    watch: Value,
    events: VecDeque<Value>,
    pub bind: Route,
    pub path: network::SocketPath,
    pub budget: u32,
    ttfb: u32,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: "idle", provider: None, base: String::new(), serves: None,
            metrics: Value::Null, error: String::new(), options: vec![], speeds: json!({}),
            watch: json!({"state":"checking","service":"","url":"","since":0,"lastProbeAt":0,
                "lastError":"","changedAt":0,"previousUrl":"","reason":"","friendsReason":"","ownServerOffer":""}),
            events: VecDeque::new(), bind: None, path:network::SocketPath::default(), budget: 0, ttfb: 0,
        }
    }
}

impl Status {
    pub fn starting() -> Self {
        Self { state: "starting", ..Self::default() }
    }

    pub fn unavailable() -> Self {
        Self { state: "error", error: "Компоненты публичной ссылки не найдены.".into(), ..Self::default() }
    }

    pub fn failed(&self) -> bool { self.state == "error" || self.serves == Some(false) }

    pub fn confirmed(&self) -> bool {
        self.provider.is_some() && self.serves == Some(true) && !self.base.is_empty()
    }

    pub fn route_change(&mut self, stage: &str) {
        let note = match stage {
            "checking" => "Проверяю новый маршрут. Пока работает прежняя ссылка.",
            "failed" => "Новый маршрут не прошёл проверку. Сохранил прежнюю ссылку.",
            _ => "",
        };
        self.watch["routeChange"] = stage.into();
        self.watch["friendsReason"] = note.into();
    }

    pub fn offset(&self) -> f64 { media::offset(self.budget, self.ttfb) }

    pub fn measured(&self, provider: Provider) -> u32 { number(&self.speeds[provider.key()]) }

    pub fn public(&self, test: &Value, config: &Value) -> Value {
        let mut speeds = config["tunnelSpeeds"].clone();
        if !speeds.is_object() { speeds = json!({}); }
        for p in Provider::ALL {
            if let Some(value) = self.speeds.get(p.key()) { speeds[p.key()] = value.clone(); }
            let measured = number(&test["results"][p.key()]["kbps"]);
            if measured > 0 { speeds[p.key()] = measured.into(); }
        }
        let url = if self.base.is_empty() { String::new() } else { format!("{}/stream/live.m3u8", self.base) };
        json!({
            "state":self.state, "provider":self.provider.map(Provider::name).unwrap_or_default(),
            "ready":!url.is_empty() && self.serves == Some(true),
            "verifying":!url.is_empty() && self.serves.is_none(),
            "serves":self.serves,"metrics":self.metrics,"error":self.error,
            "expiresInMinutes":self.provider.and_then(Provider::guest_minutes),
            "url":url, "speeds":speeds,"test":test,"options":self.options,
        })
    }

    pub fn describe(&self, delivery: &mut Value) {
        let mut watch = self.watch.clone();
        if self.failed() && self.base.is_empty() {
            watch["state"] = "failed".into();
            watch["lastError"] = self.error.clone().into();
        }
        if (matches!(string(&watch["state"]), "recovering" | "failed")
                || !string(&watch["routeChange"]).is_empty())
            && !string(&watch["friendsReason"]).is_empty() {
            delivery["friendsReason"] = watch["friendsReason"].clone();
        }
        delivery["routeChange"] = string(&watch["routeChange"]).into();
        delivery["tunnel"] = watch;
        delivery["tunnelEvents"] = json!(self.events);
    }

    fn event(&mut self, mut value: Value) {
        if self.events.len() >= 6 { self.events.pop_front(); }
        value["at"] = now_ms().into();
        self.events.push_back(value);
    }

    fn watch_state(&mut self, state: &str) {
        if self.watch["state"] == state { return; }
        let before = self.watch["state"].clone();
        self.watch["state"] = state.into();
        self.event(json!({"type":"state","state":state,"was":before,"service":self.watch["service"]}));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage { Starting, Verifying, AwaitingDns, Ready, Failed }

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting", Self::Verifying | Self::AwaitingDns => "verifying",
            Self::Ready => "ready", Self::Failed => "failed"
        }
    }
}

struct Slot {
    owner: Option<u32>,
    slow_dns: bool,
    serial: u64,
    stage: Stage,
    bind: Route,
    viewer: Option<reqwest::Client>,
    base: String,
    started: Instant,
    metrics_port: Option<u16>,
    error: String,
    speed: Speed,
    process: Option<Task>,
    ping: Option<Task>,
    ping_at: Option<Instant>,
    ping_fails: u8,
    measurement: Option<Task>,
    measured: bool,
    retry: Option<Instant>,
    crashes: u32,
    bad_protocol: u8,
    quic: bool,
}

impl Slot {
    fn new(serial: u64, bind: Route) -> Self {
        Self {
            serial, stage: Stage::Starting, bind, owner:None, slow_dns:false, viewer:None, base:String::new(), started:Instant::now(),
            metrics_port:None, error:String::new(), speed:Speed::default(),
            process:None, ping:None, ping_at:None, ping_fails:0, measurement:None, measured:false,
            retry:None, crashes:0, bad_protocol:0, quic:false,
        }
    }
}

enum Event {
    Verifying(Provider, u64, Option<u32>),
    Source(u64, Route),
    AwaitingDns(Provider, u64, provider::NameWait),
    Ready(Provider, u64, String, Option<u16>),
    RouteReady(Provider, u64, String, Option<u16>, Air, Sample),
    Failed(Provider, u64, provider::Error),
    Speed(Provider, u64, Option<Speed>),
    Ping(Provider, u64, Result<(), Failure>),
    Video(u64, Air, Result<Sample, Failure>),
    Demand(u64, Air, Option<Speed>, bool),
}

struct Pool {
    opts: Options,
    settings: Settings,
    air: Air,
    tx: mpsc::Sender<Event>,
    slots: BTreeMap<Provider, Slot>,
    trial: Option<(Provider, Slot)>,
    status: Status,
    serial: u64,
    active_epoch: u64,
    manual_switch: bool,
    deadline: Option<Instant>,
    hold: Option<(Provider, Instant)>,
    previous: Option<(Provider, String, &'static str)>,
    recovery: VecDeque<(Provider, Instant)>,
    pause_until: Option<Instant>,
    grace: Instant,
    video_at: Option<Instant>,
    video_job: Option<Task>,
    path_job: Option<Task>,
    path_at: Instant,
    video_fails: u32,
    demand_job: Option<Task>,
    last_request: Option<Demand>,
    next_demand: Instant,
    budget: Budget,
}

impl Pool {
    fn new(opts: Options, settings: Settings, air: Air, tx: mpsc::Sender<Event>) -> Self {
        Self {
            opts, settings, air, tx, slots:BTreeMap::new(), trial:None,
            status:Status::starting(),
            serial:0, active_epoch:0, manual_switch:false, deadline:None, hold:None, previous:None,
            recovery:VecDeque::new(), pause_until:None, grace:Instant::now(), video_at:None,
            video_job:None, video_fails:0, path_job:None, path_at:Instant::now(),
            demand_job:None, last_request:None,
            next_demand:Instant::now(), budget:Budget::default(),
        }
    }

    fn start(&mut self, p: Provider, bind: Route) {
        if !p.available(&self.opts.tools) { return; }
        self.serial += 1;
        let serial = self.serial;
        let mut slot = Slot::new(serial, bind);
        if let Some(prev) = self.slots.remove(&p) {
            slot.crashes = prev.crashes;
            slot.bad_protocol = prev.bad_protocol;
            slot.quic = prev.quic;
        }
        let fallback = p == Provider::Cloudflare && bind.is_none()
            && self.settings.routes.len() > 1 && slot.crashes == 0;
        self.connect(p, &mut slot, fallback, false);
        self.slots.insert(p, slot);
    }

    fn connect(&self, p: Provider, slot: &mut Slot, fallback: bool, trial: bool) {
        let (serial, bind) = (slot.serial, slot.bind);
        let (opts, tx, quic) = (self.opts.clone(), self.tx.clone(), slot.quic);
        let sampled = self.air.clone();
        let viewer = opts.viewer(bind);
        slot.viewer = viewer.as_ref().ok().cloned();
        slot.process = Some(Task(tokio::spawn(async move {
            let open = async {
                let viewer = viewer.map_err(|_| provider::Error {
                    message:"Не удалось проверить ссылку с выбранной карты", retry:true, startup:true })?;
                let mut session = provider::launch(&opts, p, bind, quic, fallback).await?;
                let _ = tx.send(Event::Verifying(p, serial, session.owner())).await;
                let waiting = |state| { let _ = tx.try_send(Event::AwaitingDns(p, serial, state)); };
                #[cfg(all(test, any(windows, target_os = "linux")))]
                let verification = if let Some(stop) = &opts.marker_stop {
                    tokio::select! {
                        _ = stop.cancelled() => {
                            session.stop().await;
                            assert!(session.reaped());
                            return Ok(());
                        }
                        result = provider::verify(&opts, &viewer, &mut session, waiting) => result
                    }
                } else { provider::verify(&opts, &viewer, &mut session, waiting).await };
                #[cfg(not(all(test, any(windows, target_os = "linux"))))]
                let verification = provider::verify(&opts, &viewer, &mut session, waiting).await;
                if let Err(error) = verification {
                    session.stop().await;
                    return Err(error);
                }
                let ready = if trial {
                    let url = format!("{}/stream/live.m3u8", session.base);
                    let Ok(sample) = media::video(&viewer, &url, opts.latest_segment()).await else {
                        session.stop().await;
                        return Err(provider::Error {
                            message:"На новом маршруте видео не открылось", retry:false, startup:false });
                    };
                    Event::RouteReady(p, serial, session.base.clone(), session.metrics_port, sampled, sample)
                } else {
                    Event::Ready(p, serial, session.base.clone(), session.metrics_port)
                };
                let _ = tx.send(ready).await;
                #[cfg(all(test, any(windows, target_os = "linux")))]
                if let Some(stop) = &opts.marker_stop {
                    tokio::select! {
                        _ = stop.cancelled() => session.stop().await,
                        _ = session.wait() => {},
                    }
                    assert!(session.reaped());
                    println!("CF-CLEANUP child_reaped=true");
                } else { session.wait().await; }
                #[cfg(not(all(test, any(windows, target_os = "linux"))))]
                session.wait().await;
                Err::<(), _>(provider::Error { message:"Сервис оборвал соединение", retry:false, startup:false })
            }.await;
            if let Err(failure) = open { let _ = tx.send(Event::Failed(p, serial, failure)).await; }
        })));
    }

    /// Only one extra connector is needed while moving a live broadcast.
    /// The original process, URL, watchdog and budget keep serving viewers
    /// until both a public ping and a complete TS segment have succeeded.
    fn trial_route(&mut self, bind: Route) {
        self.trial = None;
        self.status.route_change("");
        if self.status.bind == bind { return; }
        let Some(p) = self.status.provider else { return };
        let Some(active) = self.slots.get(&p) else { return };
        self.serial += 1;
        let mut candidate = Slot::new(self.serial, bind);
        candidate.quic = active.quic;
        self.status.route_change("checking");
        self.connect(p, &mut candidate, false, true);
        self.trial = Some((p, candidate));
    }

    fn route_matches(&self, p: Provider, serial: u64) -> bool {
        self.trial.as_ref().is_some_and(|(provider, slot)| p == *provider && serial == slot.serial)
    }

    fn commit_route(&mut self, p: Provider, serial: u64, base: String, port: Option<u16>,
                    sampled: Air, sample: Sample) {
        if !self.route_matches(p, serial) { return; }
        let Some((_, mut next)) = self.trial.take() else { return };
        if self.status.provider != Some(p) || !self.air.ready || !self.settings.routes.contains(&next.bind) {
            self.status.route_change("failed");
            return;
        }
        next.base = base;
        next.stage = Stage::Ready;
        next.metrics_port = port;
        self.deactivate("route");
        self.slots.insert(p, next);
        self.activate(p);
        self.video(sampled, Ok(sample));
        self.status.watch["routeChange"] = "ready".into();
    }

    // Anonymous Serveo URLs only last ten minutes. Keep it as a last
    // resort when the one-hour SSH service is available. Starting both SSH
    // services unconditionally would waste a process and an allocation.
    fn reserve(&self) -> Provider {
        if self.settings.preferred != Some(Provider::Serveo) && Provider::Pinggy.available(&self.opts.tools) {
            Provider::Serveo
        } else {
            Provider::Pinggy
        }
    }

    fn boot(&mut self) {
        let bind = self.settings.routes[0];
        for p in Provider::ALL {
            if p != self.reserve() { self.start(p, bind); }
        }
        self.ensure_fallback();
    }

    fn ensure_fallback(&mut self) {
        // A registered Quick Tunnel can have no public DNS record for the
        // entire verification window. Use the same early signal as choose()
        // when there isn't even a verified backup to choose yet.
        let auto = self.settings.preferred.is_none() && self.status.provider.is_none();
        let reserve = self.reserve();
        if !self.slots.contains_key(&reserve)
            && self.slots.values().all(|slot| matches!(slot.stage, Stage::Failed | Stage::AwaitingDns)
                || (auto && slot.stage == Stage::Verifying && slot.slow_dns)) {
            self.start(reserve, self.settings.routes[0]);
        }
    }

    fn options(&mut self) {
        self.status.options = self.slots.iter().map(|(p, slot)| json!({
            "key":p.key(),"name":p.name(),"state":slot.stage.name(),"kbps":slot.speed.kbps,
            "error":slot.error,"outside":false,"active":Some(*p) == self.status.provider,
        })).collect();
        self.status.budget = self.budget.kbps;
    }

    fn configure(&mut self, next: Settings) {
        let changed_tools = self.opts.tools != next.tools;
        if changed_tools { self.opts.tools.clone_from(&next.tools); }
        let changed_routes = self.settings.routes != next.routes;
        if changed_routes && self.status.provider.is_some()
            && (self.settings.routes.first() != next.routes.first() || !next.routes.contains(&self.status.bind)) {
            self.trial_route(next.routes[0]);
        }
        let changed_preference = self.settings.preferred != next.preferred;
        if changed_preference {
            self.hold = None;
            self.deadline = None;
            self.manual_switch = next.preferred.is_some();
        }
        self.settings = next;
        if changed_routes {
            // Only the link already in use may keep the former adapter until
            // a replacement is proven. A slow DNS reply from an old standby
            // must never select the wrong interface after a failed handoff.
            let stale: Vec<_> = self.slots.iter().filter_map(|(&p,slot)|
                (Some(p) != self.status.provider && !self.settings.routes.contains(&slot.bind)).then_some(p))
                .collect();
            for p in stale {
                self.slots.remove(&p);
                self.start(p, self.settings.routes[0]);
            }
        }
        if changed_tools || changed_preference {
            // A preference change must not tear down the current URL while
            // its replacement is still starting or waiting for DNS.
            let reserve = self.reserve();
            if self.status.provider != Some(reserve) && self.slots.iter().any(|(p, slot)|
                *p != reserve && slot.stage == Stage::Ready) {
                self.slots.remove(&reserve);
            }
            // The Windows package can boot from bundled Plink while
            // cloudflared is still being prepared. Add a newly available
            // connector in place, keeping the URL already sent to viewers.
            for p in Provider::ALL {
                if !self.slots.contains_key(&p) && p.available(&self.opts.tools) && p != reserve {
                    if self.settings.preferred == Some(p) && !self.air.running { self.manual_switch = true; }
                    self.start(p,self.settings.routes[0]);
                }
            }
        }
    }

    fn choose(&mut self) {
        let now = Instant::now();
        if let Some((held, until)) = self.hold {
            if now < until && self.slots.get(&held).is_none_or(|s|
                !matches!(s.stage, Stage::Ready | Stage::AwaitingDns)) { return; }
            self.hold = None;
        }
        // A standby process that recovers in the background must not change
        // the URL that viewers are already using. Only a new user choice or
        // an actual outage may replace the active provider.
        if self.status.provider.is_some() && !self.manual_switch { return; }
        if let Some(selected) = self.settings.preferred
            && let Some(slot) = self.slots.get(&selected) {
            if slot.stage == Stage::Ready {
                if self.status.provider != Some(selected) {
                    if self.status.provider.is_some() { self.deactivate("selected"); }
                    self.activate(selected);
                }
                self.manual_switch = false;
                return;
            }
            // While another link is serving, do not forget a user's explicit
            // switch just because the chosen connector is waiting for DNS.
            // At initial boot or after an outage, a ready backup can win now.
            if !matches!(slot.stage, Stage::Failed | Stage::AwaitingDns)
                || (slot.stage == Stage::AwaitingDns && self.manual_switch && self.status.provider.is_some()) {
                self.deadline = None;
                return;
            }
        }
        self.manual_switch = false;
        if self.status.provider.is_some() { return; }
        let best = self.slots.iter().filter(|(_, s)| s.stage == Stage::Ready)
            .max_by_key(|(p, s)| {
                let kbps = if s.speed.kbps > 0 { s.speed.kbps } else { number(&self.settings.speeds[p.key()]) };
                (kbps, std::cmp::Reverse(**p))
            }).map(|(p, _)| *p);
        let Some(p) = best else {
            self.deadline = None;
            if self.slots.values().all(|s| s.stage == Stage::Failed) {
                self.status.state = "error";
                self.status.error = if let Some(p) = self.settings.preferred {
                    format!("«{}» не отвечает. Выберите «Авто» или другой туннель.", p.name())
                } else { "Не удалось подключить ни один публичный канал. Проверьте интернет или выберите другую сетевую карту.".into() };
                self.status.watch_state("failed");
            } else {
                self.status.state = "starting";
                self.status.error.clear();
            }
            return;
        };
        // The resolver can cache a fresh tunnel's negative reply for tens
        // of seconds. Auto needn't hold a verified link for the remaining
        // election window. Keep verifying the slow name in the background,
        // honour manual choices and never switch a published URL on success.
        let pending = self.slots.values().any(|s| s.stage == Stage::Starting ||
            (s.stage == Stage::Verifying && (!s.slow_dns || self.settings.preferred.is_some())));
        if pending && self.previous.is_none() && now < *self.deadline.get_or_insert(now + secs(10)) { return; }
        self.activate(p);
    }

    fn reset_probes(&mut self) {
        self.active_epoch += 1;
        self.path_job=None;
        self.path_at=Instant::now();
        self.status.path=network::SocketPath::default();
        self.video_job = None;
        self.demand_job = None;
        self.video_at = None;
        self.last_request = None;
        self.next_demand = Instant::now();
        self.video_fails = 0;
        self.status.metrics = Value::Null;
        self.status.serves = None;
        self.status.ttfb = 0;
        self.budget = Budget::default();
    }

    fn deactivate(&mut self, reason: &'static str) {
        self.trial = None;
        self.status.route_change("");
        if let Some(p) = self.status.provider.take() {
            self.previous = Some((p, std::mem::take(&mut self.status.base), reason));
        }
        self.reset_probes();
        self.status.state = "starting";
        self.status.bind = None;
        self.status.error.clear();
        self.status.watch["service"] = "".into();
        self.status.watch["url"] = "".into();
        self.status.watch_state("recovering");
    }

    fn activate(&mut self, p: Provider) {
        if self.status.provider.is_some() { self.deactivate("switched"); }
        self.reset_probes();
        let slot = self.slots.get_mut(&p).expect("selected existing slot");
        let (name, base, speed) = (p.name(), slot.base.clone(), slot.speed);
        self.status.provider = Some(p);
        self.status.bind = slot.bind;
        self.status.base = base.clone();
        self.status.state = "verifying";
        self.status.error.clear();
        self.status.ttfb = speed.ttfb;
        self.budget = Budget::from_speed(speed.kbps, speed.ttfb);
        self.status.watch["service"] = name.into();
        self.status.watch["url"] = base.clone().into();
        self.status.watch["since"] = now_ms().into();
        self.status.watch["lastError"] = "".into();
        self.status.watch["ownServerOffer"] = "".into();
        self.status.watch_state("recovering");
        self.grace = Instant::now() + secs(15);
        self.pause_until = None;
        self.deadline = None;
        self.hold = None;
        self.video_at = self.air.ready.then(|| Instant::now() + ms(800));
        if slot.ping.is_none() { slot.ping_at = Some(Instant::now() + ms(1500)); }
        slot.ping_fails = 0;
        if let Some((from, old, reason)) = self.previous.take() && old != base {
            let reason = match reason {
                "restarted" if from != p => "switched",
                "switched" if from == p => "restarted",
                other => other,
            };
            let old_name = from.name();
            let text = match reason {
                "selected" => format!("Выбран другой сервис «{name}» — отправьте друзьям новый адрес."),
                "route" => "Проверил видео на новом маршруте. Отправьте друзьям новый адрес.".into(),
                "switched" => format!("Сервис «{old_name}» перестал пропускать трафик, ссылка переключена на «{name}» — адрес другой."),
                "restarted" => format!("Ссылка «{name}» перестала открываться у друзей, я подключил её заново — адрес другой."),
                "expired" => format!("Время ссылки «{old_name}» вышло, она обновилась — адрес другой."),
                _ => format!("Сервис «{old_name}» оборвал соединение, ссылка получила новый адрес."),
            };
            self.status.watch["reason"] = reason.into();
            self.status.watch["friendsReason"] = text.into();
            self.status.watch["previousUrl"] = old.clone().into();
            self.status.watch["changedAt"] = now_ms().into();
            self.status.event(json!({"type":"url-changed","service":name,"url":base,
                "previousUrl":old,"reason":reason,"changedAt":now_ms()}));
        }
    }

    fn failed(&mut self, p: Provider, error: provider::Error, recovery: Option<&'static str>) {
        let Some(slot) = self.slots.get_mut(&p) else { return };
        if slot.stage == Stage::Failed { return; }
        let was_ready = slot.stage == Stage::Ready;
        slot.stage = Stage::Failed;
        slot.error = error.message.into();
        slot.process = None;
        slot.viewer = None;
        slot.measurement = None;
        slot.ping = None;
        slot.ping_at = None;
        let immediate = p == Provider::Cloudflare && error.retry && slot.bind.is_none()
            && self.settings.routes.len() > 1 && slot.crashes == 0;
        slot.crashes = slot.crashes.saturating_add(1);
        if p == Provider::Cloudflare && error.startup {
            slot.bad_protocol += 1;
            if slot.bad_protocol >= 2 { slot.quic = !slot.quic; slot.bad_protocol = 0; }
        }
        if !was_ready || error.retry {
            slot.bind = network::next(&self.settings.routes, slot.bind);
        }
        let delay = if immediate { ms(0) }
            else if recovery == Some("restarted") { ms(500) }
            else if slot.crashes > 2 { secs(60) }
            else if p == Provider::Pinggy { secs(3) } else { secs(10) };
        slot.retry = Some(Instant::now() + delay);
        if self.status.provider == Some(p) {
            let expiry = p.guest_minutes().is_some_and(|minutes|
                slot.started.elapsed() >= secs(minutes * 55));
            self.deactivate(recovery.unwrap_or(if expiry { "expired" } else { "dropped" }));
        }
    }

    fn recover(&mut self) {
        let Some(p) = self.status.provider else { return };
        let now = Instant::now();
        if self.pause_until.is_some_and(|until| now < until) { return; }
        self.recovery.retain(|(_, at)| at.elapsed() < secs(600));
        let local = self.recovery.iter().filter(|(provider, _)| *provider == p).count();
        let can_switch = self.slots.iter().any(|(other, slot)| *other != p && slot.stage == Stage::Ready);
        let reserve = self.reserve();
        let extra = !self.slots.contains_key(&reserve) && reserve.available(&self.opts.tools);
        if self.recovery.len() >= 6 || (local >= 2 && !can_switch && !extra) {
            self.pause_until = Some(now + secs(120));
            self.status.watch_state("failed");
            self.status.state = "error";
            self.status.serves = Some(false);
            self.status.error = "Ссылка пока не открывается у друзей. Восстанавливаю автоматически.".into();
            self.status.watch["friendsReason"] = self.status.error.clone().into();
            self.status.watch["ownServerOffer"] = self.settings.own_server.clone().into();
            self.status.event(json!({"type":"failed","service":p.name(),"reason":"исчерпаны попытки восстановления, пауза"}));
            return;
        }
        self.recovery.push_back((p, now));
        let restart = local < 2;
        if restart { self.hold = Some((p, now + secs(45))); }
        else if !can_switch && extra { self.start(reserve, self.settings.routes[0]); }
        self.status.event(json!({"type":"action","kind":if restart { "restart" } else { "switch" },"service":p.name()}));
        self.failed(p, provider::Error { message:"Ссылка перестала отдавать поток", retry:true, startup:false },
            Some(if restart { "restarted" } else { "switched" }));
    }

    fn ping(&mut self, p: Provider, result: Result<(), Failure>) {
        let active = self.status.provider == Some(p);
        let now = Instant::now();
        let Some(slot) = self.slots.get_mut(&p) else { return };
        if slot.stage != Stage::Ready { return; }
        slot.ping = None;
        slot.ping_at = Some(now + if active && self.pause_until.is_none() { secs(15) } else { secs(45) });
        if active { self.status.watch["lastProbeAt"] = now_ms().into(); }
        match result {
            Ok(()) => {
                slot.ping_fails = 0;
                if active && self.status.serves == Some(true) && self.video_fails == 0 {
                    self.status.watch["lastError"] = "".into();
                    self.status.watch_state("ok");
                }
            }
            Err(error) => {
                if active {
                    self.status.watch["lastError"] = error.message.into();
                    if now < self.grace || self.pause_until.is_some_and(|until| now < until) { return; }
                }
                slot.ping_fails = slot.ping_fails.saturating_add(1);
                if !active {
                    if slot.ping_fails >= 2 {
                        self.failed(p, provider::Error { message:"Запасная ссылка не отвечает", retry:false, startup:false }, None);
                    }
                    return;
                }
                let threshold = if error.definitive { 2 } else { 3 };
                // A healthy public playlist + TS outrank an unavailable
                // keepalive endpoint. When media is present, let its bounded
                // retries decide, even if the last ping races the TS body.
                if slot.ping_fails > threshold && !self.air.ready { self.recover(); }
                else {
                    if slot.ping_fails == threshold { slot.ping_at = Some(now + secs(2)); }
                    self.status.watch_state("checking");
                    // Verify media promptly on the first sign of an outage.
                    // A ping alone cannot prove video loss, and healthy links
                    // should not pay the bandwidth cost of extra TS requests.
                    if self.air.ready && self.video_job.is_none() && self.video_fails == 0 {
                        self.earlier(ms(350));
                    }
                }
            }
        }
    }

    fn video(&mut self, sampled: Air, result: Result<Sample, Failure>) {
        self.video_job = None;
        let now = Instant::now();
        let stable = self.air.running && !self.air.paused && self.air == sampled;
        match result {
            Ok(mut sample) => {
                if stable { self.budget.observe(sampled.rate, sample.elapsed_ms, sample.duration, sample.bytes, false); }
                let Some(p) = self.status.provider else { return };
                let Some(slot) = self.slots.get_mut(&p) else { return };
                slot.ping_fails = 0;
                let speed = slot.speed;
                if speed.kbps > 0 { sample.metrics["throughputMbps"] = speed.mbps().into(); }
                self.status.metrics = sample.metrics;
                self.status.serves = Some(true);
                self.status.error.clear();
                self.status.state = "ready";
                self.status.watch["lastError"] = "".into();
                self.status.watch["ownServerOffer"] = "".into();
                self.status.watch_state("ok");
                self.pause_until = None;
                self.video_fails = 0;
                self.next_demand = self.next_demand.max(now + ms(2500));
                self.video_at = Some(now + if self.budget.streak > 0 { secs(4) } else if self.air.running { secs(30) } else { secs(120) });
            }
            Err(error) => {
                if stable && error.timeout_duration.is_some() {
                    self.budget.observe(sampled.rate, 9000, error.timeout_duration, 0, true);
                }
                self.video_fails = self.video_fails.saturating_add(1);
                let delay = ms(1500 * (1 << (self.video_fails - 1).min(5))).min(secs(30));
                self.video_at = Some(now + delay);
                if self.video_fails == 1 && self.status.serves == Some(true) { return; }
                self.status.serves = Some(false);
                self.status.metrics = Value::Null;
                self.status.state = "error";
                self.status.error = format!("{}: {}", self.status.provider.map(Provider::name).unwrap_or_default(), error.message);
                self.status.watch["lastError"] = error.message.into();
                self.status.watch_state("checking");
                if self.video_fails >= 3 && self.air.ready { self.recover(); }
            }
        }
    }

    fn handle(&mut self, event: Event) {
        match &event {
            Event::Failed(p, serial, _) if self.route_matches(*p,*serial) => {
                self.trial = None;
                self.status.route_change("failed");
                return;
            }
            Event::RouteReady(..) => {}
            Event::Verifying(p, serial, pid) if self.route_matches(*p,*serial) => {
                if let Some((_,slot))=&mut self.trial {slot.owner=*pid;}
                return;
            }
            Event::Verifying(p, serial, _) | Event::AwaitingDns(p, serial, _)
            | Event::Ready(p, serial, ..) | Event::Failed(p, serial, _)
            | Event::Speed(p, serial, _) | Event::Ping(p, serial, _) => {
                if self.slots.get(p).is_none_or(|s| s.serial != *serial || s.stage == Stage::Failed) { return; }
            }
            Event::Video(epoch, ..) | Event::Demand(epoch, ..) | Event::Source(epoch, _) => {
                if *epoch != self.active_epoch || self.status.provider.is_none() { return; }
            }
        }
        match event {
            Event::RouteReady(p, serial, base, port, sampled, sample) =>
                self.commit_route(p, serial, base, port, sampled, sample),
            Event::Verifying(p, _, owner) => {
                if let Some(slot) = self.slots.get_mut(&p) {
                    slot.stage = Stage::Verifying;
                    slot.owner = owner;
                }
            }
            Event::Source(_,source)=>{
                self.path_job=None;
                self.status.path.source=source;
            }
            Event::AwaitingDns(p, _, state) => {
                if let Some(slot) = self.slots.get_mut(&p) && slot.stage == Stage::Verifying {
                    match state {
                        provider::NameWait::Delayed => slot.slow_dns=true,
                        provider::NameWait::Grace => slot.stage=Stage::AwaitingDns,
                    }
                }
            }
            Event::Ready(p, _, base, port) => {
                if let Some(slot) = self.slots.get_mut(&p) {
                    slot.stage = Stage::Ready;
                    slot.base = base;
                    slot.metrics_port = port;
                    slot.bad_protocol = 0;
                    slot.crashes = 0;
                    slot.ping_at = Some(Instant::now() + secs(45));
                }
            }
            Event::Failed(p, _, failure) => self.failed(p, failure, None),
            Event::Ping(p, _, response) => self.ping(p, response),
            Event::Speed(p, _, speed) => {
                let Some(slot) = self.slots.get_mut(&p) else { return };
                slot.measurement = None;
                if self.air.running || self.settings.testing { return; }
                let Some(speed) = speed.filter(|s| s.kbps > 50) else { return };
                slot.speed = speed;
                let old = number(&self.settings.speeds[p.key()]);
                self.status.speeds[p.key()] = if old != 0 { old.midpoint(speed.kbps).into() } else { speed.kbps.into() };
                if self.status.provider == Some(p) {
                    self.budget = Budget::from_speed(speed.kbps, speed.ttfb);
                    self.status.ttfb = speed.ttfb;
                    if self.status.metrics.is_object() { self.status.metrics["throughputMbps"] = speed.mbps().into(); }
                }
            }
            Event::Video(_, sampled, result) => self.video(sampled, result),
            Event::Demand(_, sampled, speed, expiring) => {
                self.demand_job = None;
                if sampled != self.air { return; }
                if let Some(speed) = speed.filter(|s| !s.buffered && s.kbps > 0
                    && (s.kbps as f64) < (sampled.rate as f64 + 128.0) * 1.1) {
                    self.budget.kbps = (speed.kbps as f64 * 0.75 - 128.0).round().max(600.0) as u32;
                    self.budget.streak = 0;
                } else if expiring { self.earlier(ms(1500)); }
            }
        }
    }

    fn earlier(&mut self, delay: Duration) {
        let at = Instant::now() + delay;
        self.video_at = Some(self.video_at.map_or(at, |old| old.min(at)));
    }

    fn active_viewer(&self) -> reqwest::Client {
        self.status.provider.and_then(|p| self.slots.get(&p))
            .and_then(|s| s.viewer.clone()).unwrap_or_else(|| self.opts.client.clone())
    }

    fn demand(&mut self, sample: Demand) {
        if self.status.serves != Some(true) || !self.air.running || self.air.paused || !self.air.ready
            || self.air.rate <= 600 || self.video_job.is_some() || self.demand_job.is_some() || self.video_fails != 0 {
            return;
        }
        let previous = self.last_request.replace(sample);
        if self.air.rate >= 4500 && previous.is_none_or(|s| sample.observed_at.saturating_sub(s.observed_at) > 30_000) {
            self.earlier(secs(6));
        }
        if Instant::now() < self.next_demand || !media::behind(previous, sample) { return; }
        self.next_demand = Instant::now() + secs(10);
        let expiring = sample.latest.saturating_sub(sample.id) >= 6;
        let (tx, mut opts, air, epoch) = (self.tx.clone(), self.opts.clone(), self.air.clone(), self.active_epoch);
        opts.client = self.active_viewer();
        let base = self.status.base.clone();
        self.demand_job = Some(Task(tokio::spawn(async move {
            let sample = speed::short(&opts, &base).await.ok();
            let _ = tx.send(Event::Demand(epoch, air, sample, expiring)).await;
        })));
    }

    fn set_air(&mut self, air: Air) {
        let previous = std::mem::replace(&mut self.air, air);
        if self.air.running != previous.running || self.air.revision != previous.revision
            || self.air.paused != previous.paused || self.air.source != previous.source {
            self.next_demand = Instant::now();
            self.last_request = None;
            self.budget.streak = 0;
            self.demand_job = None;
            if self.air.running && self.air.ready { self.earlier(secs(6)); }
        }
        if self.air.ready != previous.ready {
            self.active_epoch += 1;
            self.video_job = None;
            self.demand_job = None;
            self.video_fails = 0;
            self.video_at = None;
            if self.status.provider.is_some() {
                self.status.state = "verifying";
                self.status.serves = None;
                self.status.metrics = Value::Null;
                self.status.error.clear();
                if self.air.ready { self.earlier(ms(100)); }
            }
        }
    }

    // Sample only the active connector, never the public viewer probe. A
    // present TUN is not evidence that the sender actually used it. No
    // additional timer, subprocess or changes to the OS routing table.
    fn observe_path(&mut self, now:Instant) {
        if !self.settings.observe_path || self.status.bind.is_some()
            || !self.air.running || !self.status.confirmed() {
            self.status.path=network::SocketPath::default();
            self.path_at=now;
            return;
        }
        if self.path_job.is_some() || now<self.path_at {return;}
        let Some(p)=self.status.provider else{return;};
        let Some(slot)=self.slots.get(&p) else{return;};
        let Some(pid)=slot.owner else{return;};
        let port=match p {Provider::Cloudflare=>7844, Provider::Serveo=>22, Provider::Pinggy=>443};
        let udp=p==Provider::Cloudflare && slot.quic;
        let (tx,epoch)=(self.tx.clone(),self.active_epoch);
        self.path_at=now+secs(30);
        self.path_job=Some(Task(tokio::spawn(async move {
            let source=tokio::task::spawn_blocking(move||network::tunnel_source(pid,port,udp))
                .await.ok().flatten();
            let _=tx.send(Event::Source(epoch,source)).await;
        })));
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let due: Vec<_> = self.slots.iter().filter(|(_, s)| s.retry.is_some_and(|at| at <= now))
            .map(|(p,s)| (*p, s.bind)).collect();
        for (p, bind) in due {
            self.start(p, if self.settings.routes.contains(&bind) { bind } else { self.settings.routes[0] });
        }
        self.ensure_fallback();
        self.choose();
        self.observe_path(now);
        for (&p, slot) in &mut self.slots {
            if slot.stage != Stage::Ready { continue; }
            let serial = slot.serial;
            if slot.ping_at.is_some_and(|at| at <= now) && slot.ping.is_none() {
                let (local, tx, base, port) = (self.opts.client.clone(), self.tx.clone(), slot.base.clone(), slot.metrics_port);
                let viewer = slot.viewer.clone().unwrap_or_else(|| local.clone());
                slot.ping_at = None;
                slot.ping = Some(Task(tokio::spawn(async move {
                    let result = media::check_ping(&local, &viewer, &base, port, false, |_,_| {}).await;
                    let _ = tx.send(Event::Ping(p, serial, result)).await;
                })));
            }
            if self.air.running || self.settings.testing {
                if slot.measurement.take().is_some() { slot.measured = false; }
            } else if !slot.measured {
                let (mut opts, tx, base) = (self.opts.clone(), self.tx.clone(), slot.base.clone());
                if let Some(viewer) = &slot.viewer { opts.client = viewer.clone(); }
                slot.measured = true;
                slot.measurement = Some(Task(tokio::spawn(async move {
                    let speed = speed::measure(&opts, &base).await.ok();
                    let _ = tx.send(Event::Speed(p, serial, speed)).await;
                })));
            }
        }
        if self.air.ready && self.status.provider.is_some() && self.video_at.is_some_and(|at| at <= now) {
            self.video_at = None;
            if self.video_job.is_none() {
                let (client, tx, air, epoch) = (self.active_viewer(), self.tx.clone(), self.air.clone(), self.active_epoch);
                let hls = format!("{}/stream/live.m3u8", self.status.base);
                let origin = self.opts.latest_segment();
                self.video_job = Some(Task(tokio::spawn(async move {
                    let result = media::video(&client, &hls, origin).await;
                    let _ = tx.send(Event::Video(epoch, air, result)).await;
                })));
            }
        }
        self.options();
    }

    fn next(&self) -> Instant {
        let video = if self.air.ready && self.status.provider.is_some() { self.video_at } else { None };
        self.slots.values().flat_map(|slot| [slot.ping_at, slot.retry])
            .chain([video, self.deadline, self.hold.map(|h| h.1)])
            .flatten().min().unwrap_or_else(|| Instant::now() + secs(3600))
    }
}

pub(super) async fn run(opts: Options, mut settings: watch::Receiver<Settings>, mut air: watch::Receiver<Air>,
    mut demand: watch::Receiver<Demand>, output: mpsc::Sender<Update>, id: u64) {
    let (tx, mut rx) = mpsc::channel(24);
    let mut pool = Pool::new(opts, settings.borrow_and_update().clone(), air.borrow_and_update().clone(), tx);
    let mut last = None;
    pool.boot();
    loop {
        pool.tick();
        if last.as_ref() != Some(&pool.status) {
            last = Some(pool.status.clone());
            if output.send(Update::Tunnel(id, Box::new(pool.status.clone()))).await.is_err() { break; }
        }
        let deadline = pool.next();
        tokio::select! {
            _ = sleep_until(deadline) => {}
            Some(event) = rx.recv() => pool.handle(event),
            changed = settings.changed() => {
                if changed.is_err() { break; }
                let next = settings.borrow_and_update().clone();
                pool.configure(next);
            }
            changed = air.changed() => {
                if changed.is_err() { break; }
                pool.set_air(air.borrow_and_update().clone());
            }
            changed = demand.changed() => {
                if changed.is_err() { break; }
                pool.demand(*demand.borrow_and_update());
            }
        }
    }
}

async fn test_one(opts: Options, p: Provider, routes: Vec<Route>) -> (Provider, Option<Speed>) {
    let limit = if p == Provider::Cloudflare { 2 } else { 1 };
    for bind in routes.into_iter().take(limit) {
        let Ok(viewer) = opts.viewer(bind) else { continue };
        let Ok(mut session) = provider::launch(&opts, p, bind, false, limit == 2).await else { continue };
        if provider::verify(&opts, &viewer, &mut session, |_| {}).await.is_err() { continue; }
        let mut measured = opts.clone();
        measured.client = viewer;
        if let Ok(speed) = speed::measure(&measured, &session.base).await && speed.kbps > 50 {
            return (p, Some(speed));
        }
    }
    (p, None)
}

pub(super) async fn test_all(opts: Options, routes: Vec<Route>, tx: mpsc::Sender<Update>, id: u64) {
    let mut tasks = JoinSet::new();
    let mut report = json!({"running":true,"current":"all","results":{}});
    for p in Provider::ALL.into_iter().filter(|p| p.available(&opts.tools)) {
        tasks.spawn(test_one(opts.clone(), p, routes.clone()));
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok((p, speed)) = joined {
            report["current"] = p.key().into();
            report["results"][p.key()] = match speed {
                Some(speed) => json!({"kbps":speed.kbps, "ttfbMs":speed.ttfb}),
                None => json!({"error":"Ссылка не отдаёт данные"}),
            };
            if tx.send(Update::Test(id, report.clone())).await.is_err() { return; }
        }
    }
    report["running"] = false.into();
    report["current"] = "".into();
    let _ = tx.send(Update::Test(id, report)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get, http::StatusCode};
    use std::sync::{Arc, atomic::{AtomicU8, Ordering}};
    use tokio::net::TcpListener;
    use std::path::PathBuf;

    pub(super) fn pool() -> Pool {
        let opts = Options::new(PathBuf::new(), PathBuf::new(), 8100, true).unwrap();
        let settings = Settings::new(&json!({}), vec![None], &Reach::default(), false, &opts.tools);
        let (tx, _) = mpsc::channel(8);
        let mut pool = Pool::new(opts, settings, Air { ready:true, ..Air::default() }, tx);
        for (id, p) in [Provider::Cloudflare, Provider::Serveo].into_iter().enumerate() {
            let mut slot = Slot::new(id as u64 + 1, None);
            slot.stage = Stage::Ready;
            slot.base = format!("https://{}.invalid", p.key());
            slot.speed = Speed { kbps: if id == 0 { 3500 } else { 4500 }, ttfb:150, buffered:false };
            pool.slots.insert(p, slot);
        }
        pool.choose();
        pool
    }

    fn failure() -> Failure {
        Failure { message:"Нет видеосегмента".into(), definitive:true, timeout_duration:None }
    }

    #[tokio::test]
    async fn newly_installed_connector_joins_the_pool_without_replacing_a_working_link() {
        let mut pool = pool();
        assert!(pool.opts.offline);
        pool.air.running = true;
        pool.serial = 2;
        pool.slots.remove(&Provider::Cloudflare);
        let base = pool.status.base.clone();
        let epoch = pool.active_epoch;
        let mut installed = pool.settings.clone();
        installed.tools.cloudflared = Some(PathBuf::from("guest-stub-never-executed"));
        pool.configure(installed.clone());
        let serial = pool.slots[&Provider::Cloudflare].serial;
        pool.handle(Event::Ready(Provider::Cloudflare,serial,"https://new.invalid".into(),None));
        pool.configure(installed);
        pool.choose();
        assert_eq!(pool.slots[&Provider::Cloudflare].serial,serial);
        assert_eq!(pool.status.provider,Some(Provider::Serveo));
        assert_eq!(pool.status.base,base);
        assert_eq!(pool.active_epoch,epoch);
    }

    #[tokio::test]
    async fn guest_lifetime_and_a_manual_service_change_keep_the_existing_url_until_ready() {
        let mut candidates = pool();
        candidates.deactivate("selected");
        candidates.previous = None;
        candidates.slots.clear();
        let (primary, long, short) = (Provider::Cloudflare, Provider::Pinggy, Provider::Serveo);
        assert!(candidates.opts.offline);
        candidates.opts.tools.plink = Some(PathBuf::from("offline-test-only"));
        candidates.opts.tools.cloudflared = Some(PathBuf::from("offline-test-only"));
        candidates.settings.tools = candidates.opts.tools.clone();
        candidates.boot();
        assert!(candidates.slots.contains_key(&primary));
        assert!(candidates.slots.contains_key(&long));
        assert!(!candidates.slots.contains_key(&short));
        let serial = candidates.slots[&long].serial;
        candidates.handle(Event::Ready(long, serial, "https://long.invalid".into(), None));
        candidates.choose();
        assert_eq!(candidates.status.provider, None);
        let cf = candidates.slots[&primary].serial;
        candidates.handle(Event::Verifying(primary, cf, None));
        candidates.handle(Event::AwaitingDns(primary, cf, provider::NameWait::Delayed));
        candidates.choose();
        assert_eq!(candidates.status.provider, Some(long));
        assert_eq!(candidates.status.public(&Value::Null, &Value::Null)["expiresInMinutes"], 60);
        candidates.handle(Event::Ready(primary, cf, "https://recovered.invalid".into(), None));
        let mut settings = candidates.settings.clone();
        settings.preferred = Some(short);
        candidates.configure(settings);
        candidates.choose();
        assert_eq!(candidates.slots[&long].serial, serial);
        assert_eq!(candidates.status.base, "https://long.invalid");
        let requested = candidates.slots[&short].serial;
        candidates.handle(Event::Ready(short, requested, "https://selected.invalid".into(), None));
        candidates.choose();
        assert_eq!(candidates.status.base, "https://selected.invalid");
        assert_eq!(candidates.status.public(&Value::Null, &Value::Null)["expiresInMinutes"], 10);
        assert!(primary.guest_minutes().is_none());
    }

    #[tokio::test]
    async fn auto_starts_one_last_resort_on_slow_dns_only_when_other_links_failed() {
        let (primary, second, last) = (Provider::Cloudflare, Provider::Pinggy, Provider::Serveo);
        for preference in [None, Some(primary)] {
            for other in [Stage::Failed, Stage::Starting, Stage::Verifying, Stage::Ready] {
                let mut candidates = pool();
                candidates.deactivate("selected");
                candidates.previous = None;
                candidates.settings.preferred = preference;
                assert!(candidates.opts.offline);
                candidates.opts.tools.plink = Some(PathBuf::from("offline-test-only"));
                candidates.slots.remove(&last);
                let mut alternate = Slot::new(2, None);
                alternate.stage = other;
                candidates.slots.insert(second, alternate);
                let slot = candidates.slots.get_mut(&primary).unwrap();
                slot.stage = Stage::Verifying;
                let serial = slot.serial;
                candidates.handle(Event::AwaitingDns(primary, serial + 1, provider::NameWait::Delayed));
                candidates.ensure_fallback();
                assert!(!candidates.slots.contains_key(&last));
                candidates.handle(Event::AwaitingDns(primary, serial, provider::NameWait::Delayed));
                candidates.ensure_fallback();
                let needed = preference.is_none() && other == Stage::Failed;
                assert_eq!(candidates.slots.contains_key(&last), needed);
                if needed {
                    let generation = candidates.slots[&last].serial;
                    candidates.ensure_fallback();
                    assert_eq!(candidates.slots[&last].serial, generation);
                    candidates.choose();
                    assert_eq!(candidates.status.provider, None);
                    candidates.handle(Event::Ready(last, generation, "https://last.invalid".into(), None));
                    candidates.choose();
                    assert_eq!(candidates.status.provider, Some(last));
                    candidates.handle(Event::Ready(primary, serial, "https://late.invalid".into(), None));
                    candidates.choose();
                    assert_eq!(candidates.status.base, "https://last.invalid");
                }
            }
        }
    }

    #[tokio::test]
    async fn two_dns_misses_only_release_a_verified_auto_backup() {
        let primary=Provider::Cloudflare;
        let alternate=Provider::Serveo;
        for preference in [None, Some(primary)] {
            let mut candidates=pool();
            candidates.deactivate("selected");
            candidates.previous=None;
            candidates.settings.preferred=preference;
            let slot=candidates.slots.get_mut(&primary).unwrap();
            slot.stage=Stage::Verifying;
            let serial=slot.serial;
            candidates.handle(Event::AwaitingDns(primary,serial+1,provider::NameWait::Delayed));
            candidates.choose();
            assert_eq!(candidates.status.provider,None);
            candidates.handle(Event::AwaitingDns(primary,serial,provider::NameWait::Delayed));
            candidates.choose();
            if preference.is_none() {
                assert_eq!(candidates.status.provider,Some(alternate));
                assert!(candidates.deadline.is_none());
            } else {
                assert_eq!(candidates.status.provider,None);
            }
            candidates.handle(Event::Ready(primary,serial,"https://ready.invalid".into(),None));
            candidates.choose();
            assert_eq!(candidates.status.provider,preference.or(Some(alternate)));
        }
    }

    #[tokio::test]
    async fn pending_dns_cannot_defer_a_ready_backup_or_outlive_the_pool() {
        let mut pool = pool();
        pool.deactivate("selected");
        pool.previous = None;
        let primary = Provider::Cloudflare;
        let slot = pool.slots.get_mut(&primary).unwrap();
        let serial = slot.serial;
        let (worker, dropped) = tokio::sync::oneshot::channel::<()>();
        slot.process = Some(Task(tokio::spawn(async move {
            let _guard = worker;
            std::future::pending::<()>().await;
        })));
        slot.stage = Stage::Verifying;
        pool.choose();
        assert!(pool.status.provider.is_none());
        assert!(pool.deadline.unwrap() <= Instant::now()+secs(10));
        pool.hold = Some((primary, Instant::now()+secs(45)));
        pool.choose();
        assert!(pool.status.provider.is_none());
        pool.handle(Event::AwaitingDns(primary, serial, provider::NameWait::Grace));
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        assert!(pool.hold.is_none());
        assert!(pool.slots[&primary].process.is_some());
        pool.handle(Event::Ready(primary,serial,"https://guest.invalid".into(),None));
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        assert_eq!(pool.slots[&primary].serial,serial);
        drop(pool);
        assert!(tokio::time::timeout(secs(2),dropped).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn moving_a_live_route_keeps_the_old_channel_until_loopback_video_passes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/stream/ping", get(|| async { "vrcast" }))
            .route("/stream/live.m3u8", get(|| async { "#EXTM3U\n#EXTINF:1,\nsegment-9.ts\n" }))
            .route("/stream/segment-9.ts", get(|| async {
                let mut bytes = vec![0u8;188*3];
                for b in bytes.iter_mut().step_by(188) { *b = 0x47; }
                bytes
            }));
        let server = Task(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
        let mut pool = pool();
        pool.serial = 2;
        pool.status.serves = Some(true);
        pool.status.state = "ready";
        pool.air.running = true;
        let serving = pool.status.provider.unwrap();
        let original = pool.status.base.clone();
        let old_serial = pool.slots[&serving].serial;
        let spare = Provider::Cloudflare;
        let old_spare = pool.slots[&spare].serial;
        assert_ne!(serving, spare);
        let old_epoch = pool.active_epoch;
        let old_budget = pool.budget.kbps;
        let original_settings = pool.settings.clone();
        let mut via_card = original_settings.clone();
        via_card.routes = vec![Some(std::net::Ipv4Addr::LOCALHOST)];
        // The guest is offline. Inject the connector outcomes explicitly.
        // Only the loopback ping and TS validation use real HTTP.
        pool.configure(via_card.clone());
        let rejected = pool.trial.as_ref().unwrap().1.serial;
        assert_eq!(pool.status.watch["routeChange"], "checking");
        assert!(pool.status.confirmed());
        assert_eq!(pool.status.base, original);
        assert_eq!(pool.status.bind, None);
        pool.handle(Event::Failed(serving, rejected, provider::Error {
            message:"synthetic denial", retry:false, startup:true,
        }));
        assert_eq!(pool.status.watch["routeChange"], "failed");
        assert!(pool.status.confirmed());
        assert_eq!(pool.active_epoch, old_epoch);
        assert_eq!(pool.budget.kbps, old_budget);
        assert_eq!(pool.slots[&serving].serial, old_serial);
        pool.handle(Event::Ready(spare, old_spare, "https://retired.invalid".into(), None));
        assert!(!pool.slots.contains_key(&spare));
        assert_eq!(pool.status.base, original);
        pool.configure(original_settings);
        pool.configure(via_card);
        let accepted = pool.trial.as_ref().unwrap().1.serial;
        assert!(media::ping(&pool.opts.client, &base, None).await.is_ok());
        pool.handle(Event::Ready(serving, accepted, base.clone(), None));
        pool.handle(Event::Failed(serving, rejected, provider::Error {
            message:"outdated failure", retry:false, startup:false,
        }));
        assert_eq!(pool.status.base, original);
        assert_eq!(pool.status.watch["routeChange"], "checking");
        let sample = media::video(&pool.opts.client, &format!("{base}/stream/live.m3u8"), 9).await.unwrap();
        pool.handle(Event::RouteReady(serving, accepted, base.clone(), None, pool.air.clone(), sample));
        assert_eq!(pool.status.base, base);
        assert_eq!(pool.status.bind, Some(std::net::Ipv4Addr::LOCALHOST));
        assert_eq!(pool.status.watch["previousUrl"], original);
        assert_eq!(pool.status.watch["routeChange"], "ready");
        assert!(pool.status.confirmed());
        pool.handle(Event::Failed(serving, old_serial, provider::Error {
            message:"previous process closed", retry:false, startup:false,
        }));
        assert_eq!(pool.status.base, base);
        assert_eq!(pool.slots[&serving].serial, accepted);
        drop(server);
    }

    #[tokio::test]
    async fn stale_probe_cannot_activate_a_different_link_even_after_same_url_reconnect() {
        let mut pool = pool();
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        let before = pool.active_epoch;
        pool.handle(Event::Source(before,Some(std::net::Ipv4Addr::new(198,18,0,9))));
        assert!(pool.status.path.source.is_some());
        pool.activate(Provider::Cloudflare);
        pool.activate(Provider::Serveo);
        pool.handle(Event::Source(before,Some(std::net::Ipv4Addr::new(198,18,0,9))));
        assert!(pool.status.path.source.is_none());
        pool.handle(Event::Video(before, pool.air.clone(), Err(failure())));
        assert_eq!(pool.video_fails, 0);
        assert!(pool.status.serves.is_none());
        assert_eq!(pool.status.watch["reason"], "switched");
    }

    #[tokio::test]
    async fn own_connector_is_observed_only_for_a_confirmed_unbound_live_link(){
        let mut pool=pool();
        let slot=pool.slots.get_mut(&Provider::Serveo).unwrap();
        slot.owner=Some(std::process::id());
        pool.status.serves=Some(true);
        pool.air.running=true;
        pool.observe_path(Instant::now());
        assert!(pool.path_job.is_none());
        pool.settings.observe_path=true;
        pool.status.bind=Some(std::net::Ipv4Addr::LOCALHOST);
        pool.observe_path(Instant::now());
        assert!(pool.path_job.is_none());
        pool.status.bind=None;
        pool.air.running=false;
        pool.observe_path(Instant::now());
        assert!(pool.path_job.is_none());
        pool.air.running=true;
        pool.observe_path(Instant::now());
        assert!(pool.path_job.is_some());
        let source=std::net::Ipv4Addr::new(198,18,0,2);
        pool.handle(Event::Source(pool.active_epoch,Some(source)));
        assert!(pool.path_job.is_none());
        pool.observe_path(Instant::now()+secs(10));
        assert_eq!(pool.status.path.source,Some(source));
        assert!(pool.path_job.is_none());
        pool.air.running=false;
        pool.observe_path(Instant::now());
        assert!(pool.status.path.source.is_none());
    }

    #[tokio::test]
    async fn recovered_standby_does_not_replace_a_healthy_link_without_user_input() {
        let mut pool = pool();
        let mut settings = pool.settings.clone();
        settings.preferred = Some(Provider::Cloudflare);
        pool.configure(settings);
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Cloudflare));
        assert_eq!(pool.status.watch["reason"], "selected");
        pool.failed(Provider::Cloudflare,
            provider::Error { message:"Disconnected", retry:false, startup:false }, None);
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        let epoch = pool.active_epoch;
        pool.slots.get_mut(&Provider::Cloudflare).unwrap().stage = Stage::Ready;
        pool.choose();
        assert_eq!(pool.active_epoch, epoch);
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        let mut settings = pool.settings.clone();
        settings.preferred = None;
        pool.configure(settings.clone());
        pool.slots.get_mut(&Provider::Cloudflare).unwrap().stage = Stage::AwaitingDns;
        settings.preferred = Some(Provider::Cloudflare);
        pool.configure(settings);
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        assert_eq!(pool.active_epoch, epoch);
        assert!(pool.manual_switch);
        pool.slots.get_mut(&Provider::Cloudflare).unwrap().stage = Stage::Ready;
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Cloudflare));
        assert!(!pool.manual_switch);
    }

    #[tokio::test]
    async fn successful_ping_alone_cannot_restore_an_invalid_video() {
        let mut pool = pool();
        pool.status.serves = Some(true);
        pool.video(pool.air.clone(), Err(failure()));
        assert_eq!(pool.status.serves, Some(true));
        pool.video(pool.air.clone(), Err(failure()));
        assert_eq!(pool.status.serves, Some(false));
        pool.ping(Provider::Serveo, Ok(()));
        assert_eq!(pool.status.serves, Some(false));
        pool.video(pool.air.clone(), Err(failure()));
        assert!(pool.status.provider.is_none());
        assert!(pool.hold.is_some());
        assert!(pool.air.ready);
    }

    #[tokio::test]
    async fn a_failed_keepalive_expedites_video_once_without_cancelling_backoff() {
        let mut pool = pool();
        let provider = pool.status.provider.unwrap();
        pool.grace = Instant::now();
        pool.status.serves = Some(true);
        pool.video_at = Some(Instant::now() + secs(30));
        pool.ping(provider, Ok(()));
        assert!(pool.video_at.unwrap() > Instant::now() + secs(25));
        pool.ping(provider, Err(failure()));
        assert!(pool.video_at.unwrap() <= Instant::now() + ms(350));
        assert_eq!(pool.status.serves, Some(true));
        pool.video(pool.air.clone(), Err(failure()));
        let retry = pool.video_at;
        pool.ping(provider, Ok(()));
        pool.ping(provider, Err(failure()));
        assert_eq!(pool.video_at, retry);
        assert_eq!(pool.status.watch["state"], "checking");
        assert_eq!(pool.status.provider, Some(provider));
    }

    #[tokio::test]
    async fn repeated_keepalive_failures_cannot_rotate_a_link_serving_public_video() {
        let mut pool = pool();
        let provider = pool.status.provider.unwrap();
        let base = pool.status.base.clone();
        let epoch = pool.active_epoch;
        pool.grace = Instant::now();
        pool.air.running = true;
        pool.status.serves = Some(true);
        for _ in 0..4 {
            pool.ping(provider, Err(failure()));
            assert_eq!(pool.status.provider, Some(provider));
        }
        pool.video(pool.air.clone(), Ok(Sample {
            bytes: 188 * 128, duration: Some(1.0), elapsed_ms: 85, metrics: json!({}),
        }));
        assert_eq!(pool.status.watch["state"], "ok");
        assert_eq!(pool.slots[&provider].ping_fails, 0);
        assert!(pool.recovery.is_empty());
        assert_eq!(pool.active_epoch, epoch);
        assert_eq!(pool.status.base, base);
        pool.air.ready = false;
        for _ in 0..3 { pool.ping(provider, Err(failure())); }
        assert!(pool.status.provider.is_none());
    }

    #[tokio::test]
    async fn repeated_failures_switch_to_standby_and_quota_bounds_restarts() {
        let mut pool = pool();
        for _ in 0..2 { pool.recovery.push_back((Provider::Serveo, Instant::now())); }
        pool.recover();
        pool.choose();
        assert_eq!(pool.status.provider, Some(Provider::Cloudflare));
        for _ in 0..4 { pool.recovery.push_back((Provider::Serveo, Instant::now())); }
        pool.recover();
        assert_eq!(pool.status.watch["state"], "failed");
        assert!(pool.pause_until.is_some());
        assert_eq!(pool.status.provider, Some(Provider::Cloudflare));
    }

    pub(super) async fn pull(pool: &mut Pool, rx: &mut mpsc::Receiver<Event>) {
        pool.video_at = Some(Instant::now());
        pool.tick();
        let event = tokio::time::timeout(secs(4), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(event, Event::Video(..)));
        pool.handle(event);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn selected_adapter_carries_public_video_and_speed_but_not_local_readiness() -> anyhow::Result<()> {
        use axum::{extract::{ConnectInfo, Request}, middleware::{self, Next}, response::IntoResponse};
        use std::net::{Ipv4Addr, SocketAddr};
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
            || std::env::var("VRCAST_OFFLINE").as_deref() != Ok("1") { return Ok(()); }
        let mut pool = pool();
        let (tx, mut rx) = mpsc::channel(8);
        pool.tx = tx;
        pool.air.running = true;
        // Both addresses belong to the guest's loopback /8. No TUN, OS
        // route changes or real remote service are required.
        let direct = Ipv4Addr::new(127,0,0,2);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST,0)).await?;
        let address = listener.local_addr()?;
        let base = format!("http://{address}");
        let app = Router::new()
            .merge(pool.opts.samples.routes())
            .route("/ready", get(|| async { "ok" }))
            .route("/stream/ping", get(|| async { "vrcast" }))
            .route("/stream/live.m3u8", get(|| async { "#EXTM3U\n#EXTINF:1,\nsegment-9.ts\n" }))
            .route("/stream/segment-9.ts", get(|| async {
                let mut bytes = vec![0u8;188*3];
                for b in bytes.iter_mut().step_by(188) { *b = 0x47; }
                bytes
            }))
            .layer(middleware::from_fn(move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                request: Request, next: Next| async move {
                let permitted = if request.uri().path() == "/ready" { Ipv4Addr::LOCALHOST } else { direct };
                if peer.ip() != permitted { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
                next.run(request).await
            }));
        let _server = Task(tokio::spawn(async move {
            axum::serve(listener,app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
        }));
        let viewer = pool.opts.viewer(Some(direct))?;
        let local = &pool.opts.client;
        let port = Some(address.port());
        assert!(media::ping(local, &base, port).await.is_err());
        assert!(media::check_ping(&viewer,&viewer,&base,port,false,|_,_|{}).await.is_err());
        assert!(media::check_ping(local,&viewer,&base,port,false,|_,_|{}).await.is_ok());
        pool.status.base = base.clone();
        for slot in pool.slots.values_mut() { slot.ping_at = None; }
        let active = pool.slots.get_mut(&pool.status.provider.unwrap()).unwrap();
        active.viewer = Some(viewer);
        active.bind = Some(direct);
        pull(&mut pool,&mut rx).await;
        assert_eq!(pool.status.serves, Some(true));
        let mut measured = pool.opts.clone();
        measured.client = pool.active_viewer();
        assert!(speed::short(&measured,&base).await?.kbps > 0);
        println!("ROUTE loopback_only=true system_blocked=true local_ready=true adapter_ping=true adapter_hls=true adapter_speed=true");
        Ok(())
    }

    #[tokio::test]
    async fn synthetic_public_origin_rejects_bad_ts_and_recovers_without_restarting() {
        let fault = Arc::new(AtomicU8::new(0));
        let mode = fault.clone();
        let router = Router::new()
            .route("/stream/ping", get(|| async { "vrcast" }))
            .route("/stream/live.m3u8", get(|| async {
                "#EXTM3U\n#EXT-X-START:TIME-OFFSET=-2.5\n#EXTINF:1,\nsegment-88.ts\n"
            }))
            .route("/stream/segment-88.ts", get(move || {
                let mode = mode.clone();
                async move {
                    let mut data = vec![0u8; 188 * 121];
                    for byte in data.iter_mut().step_by(188) { *byte = 0x47; }
                    match mode.load(Ordering::Acquire) {
                        1 => (StatusCode::OK, b"<html>not a transport stream</html>".to_vec()),
                        2 => { data.pop(); (StatusCode::OK, data) }
                        3 => (StatusCode::BAD_GATEWAY, vec![]),
                        _ => (StatusCode::OK, data),
                    }
                }
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = Task(tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }));
        let mut pool = pool();
        let (tx, mut rx) = mpsc::channel(8);
        pool.tx = tx;
        pool.air.running = true;
        pool.air.rate = 2200;
        pool.status.base = origin.clone();
        for slot in pool.slots.values_mut() {
            slot.base = origin.clone();
            slot.ping_at = None;
        }
        let epoch = pool.active_epoch;
        pull(&mut pool, &mut rx).await;
        assert_eq!(pool.status.serves, Some(true));
        assert_eq!(pool.status.metrics["durationSec"], 1.0);
        let initially = pool.status.public(&json!({}), &json!({}));
        assert_eq!(initially["ready"], true);
        assert_eq!(initially["url"], format!("{origin}/stream/live.m3u8"));

        fault.store(1, Ordering::Release);
        pull(&mut pool, &mut rx).await;
        assert_eq!(pool.status.serves, Some(true), "one failure is not an outage");
        fault.store(2, Ordering::Release);
        pull(&mut pool, &mut rx).await;
        assert_eq!(pool.status.serves, Some(false));
        assert!(pool.status.error.contains("неполный сегмент"));
        let ping = media::ping(&pool.opts.client, &origin, None).await;
        assert!(ping.is_ok());
        pool.ping(Provider::Serveo, ping);
        assert_eq!(pool.status.public(&json!({}), &json!({}))["ready"], false);
        fault.store(0, Ordering::Release);
        pull(&mut pool, &mut rx).await;
        assert_eq!(pool.status.serves, Some(true));
        assert_eq!(pool.video_fails, 0);
        assert_eq!(pool.active_epoch, epoch);
        assert_eq!(pool.status.watch["state"], "ok");
        assert_eq!(pool.status.provider, Some(Provider::Serveo));
        assert!(pool.air.running);
        drop(server);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "relay.rs"]
mod relay;
