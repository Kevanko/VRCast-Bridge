//! Optional LAN remote. This listener has only phone privileges on all
//! interfaces, including loopback. The desktop controller calls Rust directly.
mod media;
mod pairing;
mod policy;
mod view;

#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux"))]
mod pipeline;

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Weak, Mutex as StdMutex, atomic::{AtomicU16, AtomicU64, Ordering}};
use std::time::Duration;

use anyhow::Result;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use futures_util::stream;
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast, watch},
    time::{Instant, sleep, sleep_until, timeout},
};
use uuid::Uuid;

use crate::library::Library;
use pairing::{Device, Pairing};

fn string(v: &Value) -> &str { v.as_str().unwrap_or_default() }

#[derive(Clone)]
pub struct Phone(Arc<Inner>);

struct Inner {
    library: Library,
    port: AtomicU16,
    host_name: String,
    device_id: String,
    pairing: Mutex<Pairing>,
    changed: broadcast::Sender<()>,
    generation: AtomicU64,
    feed: StdMutex<Weak<watch::Sender<Bytes>>>,
    streams: Arc<Semaphore>,
    preview: Semaphore,
    offline: bool,
}

trait Control: Clone + Send + Sync + 'static {
    fn status(&self) -> Value;
    fn snapshot(&self) -> Value { view::status(&self.status()) }
    fn subscribe(&self) -> broadcast::Receiver<()>;
    fn execute(&self, method: &str, path: &str, body: Value) -> impl Future<Output = Result<Value>> + Send;
    fn capture(&self) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

impl Control for crate::service::Service {
    // LAN discovery needs playback addresses only, never the media library.
    fn status(&self) -> Value { self.summary() }
    fn snapshot(&self) -> Value {
        let mut compact = view::status(&self.summary());
        compact["queue"] = view::queue(&self.library().queue());
        compact
    }
    fn subscribe(&self) -> broadcast::Receiver<()> { self.subscribe() }
    async fn execute(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        self.request(method, path, body).await
    }
    async fn capture(&self) -> Result<Vec<u8>> { self.capture_preview().await }
}

#[derive(Clone, Copy)]
struct Peer(IpAddr);

impl Phone {
    pub fn new(library: Library, port: u16) -> Self {
        let (changed, _) = broadcast::channel(16);
        let host_name = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME"))
            .ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "VRCast Bridge".to_string());
        Self(Arc::new(Inner {
            library, port: AtomicU16::new(port), host_name,
            device_id: Uuid::new_v4().to_string(), pairing: Mutex::new(Pairing::default()),
            generation: AtomicU64::new(0), feed: StdMutex::new(Weak::new()),
            changed, streams: Arc::new(Semaphore::new(32)), preview: Semaphore::new(1),
            offline: std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1"),
        }))
    }

    pub fn set_port(&self, port: u16) {
        if self.0.port.swap(port, Ordering::AcqRel) != port { self.disconnect(); }
    }

    /// End existing subscriptions before a listener is replaced. Previously
    /// paired browsers can reconnect without entering a new PIN.
    pub fn disconnect(&self) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        let _ = self.0.changed.send(());
    }

    fn port(&self) -> u16 { self.0.port.load(Ordering::Acquire) }

    pub fn routes(&self, service: crate::service::Service) -> Router { self.with_control(service) }

    fn with_control<S: Control>(&self, service: S) -> Router {
        let routes = Router::new()
            .route("/api/{*path}", any(remote::<S>))
            .route("/thumbs/{file}", get(remote::<S>))
            .with_state((self.clone(), service))
            .route("/m", get(mobile))
            .route("/m/", get(mobile))
            .route("/m/{*path}", get(mobile))
            .merge(viewer_routes());
        self.protect(routes)
    }

    /// Apply to the merged LAN router including /stream. The separate public
    /// listener may use viewer_routes(), but must never merge this router.
    pub fn protect(&self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(self.clone(), guard))
    }

    fn unauthenticated(&self) -> Response {
        let pin = self.0.library.with_config(|cfg| pairing::fixed_pin(cfg).is_some());
        let reply = if pin { json!({"code":"pin", "error":"Нужен PIN этого ПК."}) }
            else { json!({"code":"pairing", "error":"Нужна привязка к ПК. Введите код из настроек программы."}) };
        (StatusCode::UNAUTHORIZED, Json(reply)).into_response()
    }
}

fn error(code: StatusCode, text: &str) -> Response {
    (code, Json(json!({"error":text}))).into_response()
}

fn forbidden() -> Response {
    error(StatusCode::FORBIDDEN, "Это действие доступно только на самом компьютере.")
}

fn not_found() -> Response { error(StatusCode::NOT_FOUND, "Не найдено.") }

async fn guard(State(phone): State<Phone>, mut req: Request, next: Next) -> Response {
    if req.extensions().get::<Peer>().is_some() { return next.run(req).await; }
    let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() else {
        return forbidden();
    };
    let ip = addr.ip().to_canonical();
    let enabled = phone.0.library.with_config(|cfg| cfg["lanAccess"] == true);
    let path = req.uri().path();
    // Disabling the optional LAN remote cannot disable the local HLS player.
    // This exception is read-only and never grants administrative access.
    let local_player = ip.is_loopback() && matches!(req.method().as_str(), "GET" | "HEAD")
        && (path.starts_with("/stream/") || matches!(path, "/watch" | "/vendor/hls.min.js"));
    if (!enabled && !local_player) || !policy::local_origin(req.headers(), req.uri(), ip, phone.port()) {
        return error(StatusCode::FORBIDDEN, "Доступ с других устройств выключен.");
    }
    req.extensions_mut().insert(Peer(ip));
    let api = req.uri().path().starts_with("/api/");
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'; base-uri 'none'"));
    if api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    }
    response
}

fn asset(mime: &'static str, body: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "application/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

pub fn viewer_routes() -> Router {
    Router::new()
        .route("/watch", get(|| async {
            #[cfg(all(test,target_os="linux"))]
            if std::env::var("VRCAST_WATCH_CHUNKS").as_deref()==Ok("1") {
                let page=include_str!(concat!(env!("OUT_DIR"),"/watch.html"));
                assert_eq!(page.matches("lowLatencyMode: false").count(),1);
                return ([(header::CONTENT_TYPE,HTML),(header::CACHE_CONTROL,"no-cache")],
                    page.replace("lowLatencyMode: false","lowLatencyMode: false, progressive: true")).into_response();
            }
            asset(HTML, include_bytes!(concat!(env!("OUT_DIR"),"/watch.html")))
        }))
        .route("/vendor/hls.min.js", get(|| async { asset(JS, include_bytes!("../../public/vendor/hls.min.js")) }))
}

async fn mobile(uri: axum::http::Uri) -> Response {
    static PAGE: LazyLock<String> = LazyLock::new(|| {
        include_str!("../../public/m/index.html").replace("__V__", env!("CARGO_PKG_VERSION"))
    });
    match uri.path() {
        "/m" | "/m/" | "/m/index.html" => asset(HTML, PAGE.as_bytes()),
        "/m/logo.svg" => asset("image/svg+xml", include_bytes!("../../public/m/logo.svg")),
        "/m/m.css" => asset(CSS, include_bytes!("../../public/m/m.css")),
        "/m/themes.css" => asset(CSS, include_bytes!("../../public/m/themes.css")),
        "/m/m.js" => asset(JS, include_bytes!("../../public/m/m.js")),
        "/m/en.js" => asset(JS, include_bytes!("../../public/m/en.js")),
        "/m/i18n.js" => asset(JS, include_bytes!("../../public/m/i18n.js")),
        "/m/quality.js" => asset(JS, include_bytes!("../../public/m/quality.js")),
        _ => not_found(),
    }
}

const BODY_LIMIT: usize = 64 * 1024;

async fn read_body(body: Body) -> Option<Value> {
    let bytes = timeout(Duration::from_secs(15), to_bytes(body, BODY_LIMIT)).await.ok()?.ok()?;
    if bytes.is_empty() { return Some(json!({})); }
    serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object)
}

fn invalid_body() -> Response {
    error(StatusCode::BAD_REQUEST, "Некорректные данные команды.")
}

fn operation_failed(path: &str) -> Response {
    let message = match path {
        "/api/start/queue" | "/api/start/screen" => "Не удалось запустить показ. Проверьте готовность ссылки и источника на ПК.",
        "/api/queue" | "/api/queue/inspect" => "Не удалось открыть ссылку. Проверьте источник видео.",
        "/api/config" => "Не удалось применить настройки эфира.",
        "/api/tunnels/test" | "/api/servers/speedtest" => "Остановите эфир перед проверкой скорости.",
        _ => "Не удалось выполнить команду. Проверьте состояние программы на ПК.",
    };
    error(StatusCode::BAD_REQUEST, message)
}

async fn remote<S: Control>(State((phone, service)): State<(Phone, S)>, req: Request) -> Response {
    let Some(Peer(ip)) = req.extensions().get::<Peer>().copied() else { return forbidden() };
    let method = match req.method().as_str() { "HEAD" => "GET", verb => verb }.to_owned();
    let path = req.uri().path().to_owned();
    if req.headers().get_all("x-vrcast-token").iter().count() > 1 { return forbidden(); }
    let device = req.headers().get("x-vrcast-token").and_then(|v| v.to_str().ok()).and_then(|s| phone.authenticate(s));
    if method == "GET" && path == "/api/lan-info" {
        return Json(phone.lan_info(device.is_some(), device.as_ref().map(|_| service.status())).await).into_response();
    }
    if method == "POST" && path == "/api/pair" {
        let Some(body) = read_body(req.into_body()).await else { return invalid_body() };
        return match phone.pair(ip, &body).await {
            Ok(reply) => Json(reply).into_response(),
            Err((code, message)) => error(code, message),
        };
    }
    let Some(device) = device else { return phone.unauthenticated() };
    if req.method() == "HEAD" && matches!(path.as_str(), "/api/events" | "/api/capture-preview") {
        // A metadata-only request must not activate a screen capture or
        // create a long-running event feed.
        return StatusCode::NO_CONTENT.into_response();
    }
    if method == "GET" && path.starts_with("/thumbs/") {
        return media::thumbnail(&phone, &device, &path).await;
    }
    if !policy::allowed(&method, &path) { return forbidden(); }
    match (method.as_str(), path.as_str()) {
        ("GET", "/api/pair/check") => return Json(json!({"paired":true,"id":device.id})).into_response(),
        ("POST", "/api/pair/forget") => return match phone.forget(&device).await {
            Ok(()) => Json(json!({"ok":true})).into_response(),
            Err(_) => phone.unauthenticated(),
        },
        ("GET", "/api/status") => return Json(service.snapshot()).into_response(),
        ("GET", "/api/events") => return events(phone, device, service),
        ("GET", "/api/capture-preview") => {
            let Ok(_slot) = phone.0.preview.try_acquire() else {
                return error(StatusCode::TOO_MANY_REQUESTS, "Предпросмотр уже создаётся.");
            };
            let Ok(bytes) = service.capture().await else { return not_found() };
            if !phone.valid(&device) { return phone.unauthenticated(); }
            let mime = if bytes.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" };
            return ([(header::CONTENT_TYPE, mime)], bytes).into_response();
        }
        ("GET", suffix) if suffix.starts_with("/api/local-media/") => {
            return media::local(&phone, &device, &suffix["/api/local-media/".len()..], req.headers()).await;
        }
        ("POST", "/api/queue/upload") => return media::upload(&phone, device, req, &service).await,
        ("GET", "/api/collections/folder") => return Json(json!({"ok":true})).into_response(),
        ("GET", "/api/collections") => {
            // The compact status omits duration and artwork. Ask the same
            // read-only library view as the desktop collection chooser.
            let Ok(lists) = phone.0.library.request("GET", &path, json!({})).await
                else { return operation_failed(&path) };
            if !phone.valid(&device) { return phone.unauthenticated(); }
            return Json(view::response(&path, &lists, || service.snapshot())).into_response();
        }
        _ => {}
    }
    let Some(body) = read_body(req.into_body()).await else { return invalid_body() };
    let Some(body) = policy::body(&path, &body) else { return invalid_body() };
    if method == "POST" && matches!(path.as_str(), "/api/queue" | "/api/queue/inspect")
        && (phone.0.offline || !policy::public_media(string(&body["url"]).trim(), false).await) {
        return error(StatusCode::FORBIDDEN, "С телефона доступна только внешняя ссылка на видео.");
    }
    if !phone.valid(&device) { return phone.unauthenticated(); }
    let Ok(result) = service.execute(&method, &path, body).await else { return operation_failed(&path) };
    if !phone.valid(&device) { return phone.unauthenticated(); }
    let data = view::response(&path, &result, || service.snapshot());
    let code = if method == "POST" && (path == "/api/collections"
        || path == "/api/queue" && result.get("added").is_some()) {
        StatusCode::CREATED
    } else { StatusCode::OK };
    (code, Json(data)).into_response()
}

struct Subscription {
    phone: Phone,
    device: Device,
    updates: watch::Receiver<Bytes>,
    pairing: broadcast::Receiver<()>,
    _permit: OwnedSemaphorePermit,
    first: bool,
    heartbeat: Instant,
}

const EVENT_LIMIT: usize = 1024 * 1024;

struct Frame(Vec<u8>);

impl std::io::Write for Frame {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(data.len()) > EVENT_LIMIT - 2 {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn frame(mut value: Value) -> Option<Bytes> {
    let mut buffer = Frame(Vec::with_capacity(4096));
    buffer.0.extend_from_slice(b"data: ");
    if serde_json::to_writer(&mut buffer, &value).is_err() {
        // With thousands of tracks, prefer preserving every ID over repeating
        // thousands of large cover URLs in every playback notification.
        buffer.0.truncate(6);
        let playing = value["currentId"].clone();
        for row in value["queue"].as_array_mut()? {
            let title: String = string(&row["title"]).chars().take(64).collect();
            let mut brief = policy::fields(row, &["id","duration","unavailable"]);
            if row["id"] == playing { brief["thumbnail"] = row["thumbnail"].clone(); }
            brief["title"] = title.into();
            *row = brief;
        }
        serde_json::to_writer(&mut buffer, &value).ok()?;
    }
    buffer.0.extend_from_slice(b"\n\n");
    Some(buffer.0.into())
}

impl Phone {
    /// One serialization per update for every device. The last slow reader
    /// keeps only the latest frame. With no readers the worker exits.
    fn feed<S: Control>(&self, service: S) -> watch::Receiver<Bytes> {
        let mut current = self.0.feed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = current.upgrade() && active.receiver_count() > 0 {
            return active.subscribe();
        }
        let (sender, receiver) = watch::channel(Bytes::new());
        let sender = Arc::new(sender);
        *current = Arc::downgrade(&sender);
        tokio::spawn(async move {
            let mut updates = service.subscribe();
            loop {
                if sender.receiver_count() == 0 { break; }
                let Some(data) = frame(service.snapshot()) else { break };
                sender.send_if_modified(|previous| {
                    if data == *previous { return false; }
                    *previous = data;
                    true
                });
                tokio::select! {
                    _ = sender.closed() => break,
                    result = updates.recv() => {
                        if matches!(result, Err(broadcast::error::RecvError::Closed)) { break; }
                    }
                }
                tokio::select! {
                    _ = sender.closed() => break,
                    _ = sleep(Duration::from_millis(400)) => {}
                }
                updates = updates.resubscribe();
            }
        });
        receiver
    }
}

fn events<S: Control>(phone: Phone, device: Device, service: S) -> Response {
    let Ok(permit) = phone.0.streams.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Слишком много подключённых пультов.");
    };
    let subscription = Subscription {
        updates: phone.feed(service), pairing: phone.0.changed.subscribe(),
        _permit: permit, phone, device, first: true,
        heartbeat: Instant::now() + Duration::from_secs(15),
    };
    let stream = stream::unfold(subscription, |mut s| async move {
        loop {
            if !s.phone.valid(&s.device) { return None; }
            if !s.first {
                tokio::select! {
                    biased;
                    changed = s.pairing.recv() => {
                        if matches!(changed, Err(broadcast::error::RecvError::Closed)) { return None; }
                        continue;
                    }
                    _ = sleep_until(s.heartbeat) => {
                        if !s.phone.valid(&s.device) { return None; }
                        s.heartbeat = Instant::now() + Duration::from_secs(15);
                        return Some((Ok::<_, Infallible>(Bytes::from_static(b": ping\n\n")), s));
                    }
                    changed = s.updates.changed() => { changed.ok()?; }
                }
            }
            s.first = false;
            if !s.phone.valid(&s.device) { return None; }
            let data = s.updates.borrow_and_update().clone();
            if data.is_empty() { continue; }
            s.heartbeat = Instant::now() + Duration::from_secs(15);
            return Some((Ok::<_, Infallible>(data), s));
        }
    });
    ([(header::CONTENT_TYPE, "text/event-stream; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
        Body::from_stream(stream)).into_response()
}
