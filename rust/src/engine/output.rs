//! Independent outputs. Slow RTSP TCP readers can lag or reconnect, but never
//! hold the encoder, HLS or another viewer hostage.

use std::{
    io::Write,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    sync::{broadcast, watch}, task::JoinHandle, time::sleep,
};

use super::{ffmpeg::{Tools, command}, profile::number, rtsp};

#[derive(Default, Clone, Copy)]
struct ServerStatus {
    running: bool,
    error: &'static str,
}

struct Publisher {
    task: JoinHandle<()>,
    state: rtsp::State,
    raw: String,
    bind: Option<Ipv4Addr>,
}

impl Publisher {
    fn new(raw: String, bind: Option<Ipv4Addr>, tx: &broadcast::Sender<Bytes>, gate: Option<watch::Receiver<bool>>) -> Self {
        let state = rtsp::State::default();
        let target = raw.clone();
        let status = state.clone();
        let data = tx.clone();
        let mut initial = gate.as_ref().is_none_or(|ready| *ready.borrow()).then(|| tx.subscribe());
        let task = tokio::spawn(async move {
            let Some(mut ready) = gate else {
                let source = initial.take().unwrap_or_else(|| data.subscribe());
                return rtsp::run(target, bind, source, status).await;
            };
            loop {
                // A port already owned by another program is not a valid
                // local publisher endpoint. Wait for our own MediaMTX child
                // to report a successful bind before sending even the SDP.
                if ready.wait_for(|opened| *opened).await.is_err() { break; }
                let source = initial.take().unwrap_or_else(|| data.subscribe());
                tokio::select! {
                    _ = rtsp::run(target.clone(), bind, source, status.clone()) => break,
                    _ = ready.changed() => {
                        *status.lock().unwrap_or_else(|e| e.into_inner()) = rtsp::Stats::default();
                    }
                }
            }
        });
        Self { state, task, raw, bind }
    }

    fn stats(&self) -> rtsp::Stats {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ServerConfig {
    program: PathBuf,
    directory: PathBuf,
    port: u16,
    direct: bool,
}

async fn listener_status(
    pipe: impl AsyncRead + Unpin,
    status: Arc<Mutex<ServerStatus>>,
    ready: watch::Sender<bool>,
) {
    let mut pipe = BufReader::new(pipe);
    let mut line = Vec::with_capacity(4096);
    loop {
        line.clear();
        if !matches!((&mut pipe).take(4096).read_until(b'\n', &mut line).await, Ok(n) if n > 0) { break; }
        let text = String::from_utf8_lossy(&line);
        // The bundled 1.20.1 uses "started with listeners on". Keep the
        // older wording for users retaining a compatible local installation.
        if text.contains("[RTSP] started with listeners on ")
            || text.contains("[RTSP] listener opened on ")
        {
            *status.lock().unwrap_or_else(|e| e.into_inner()) = ServerStatus { running: true, error: "" };
            ready.send_replace(true);
        } else if text.contains("bind:") {
            status.lock().unwrap_or_else(|e| e.into_inner()).error = "Порт RTSP занят. Измените порт приложения.";
        } else if text.contains("inotify") {
            status.lock().unwrap_or_else(|e| e.into_inner()).error = "В системе исчерпан лимит наблюдений inotify.";
        }
    }
}

impl ServerConfig {
    fn new(tools: &Tools, settings: &Value) -> Result<Self> {
        let port = local_port(settings);
        ensure!((1..=65529).contains(&port), "Недопустимый порт RTSP.");
        Ok(Self {
            program: tools.path("mediamtx"),
            directory: tools.data.join("run"),
            port,
            direct: settings["directAccess"] == true || settings["whiteIp"].as_str().is_some_and(|s| !s.trim().is_empty()),
        })
    }

    fn contents(&self, password: &str) -> String {
        let address = if self.direct { "" } else { "127.0.0.1" };
        let rtsp = self.port;
        let rtp = (rtsp + 2) & !1;
        format!(
            "logLevel: info\nrtspAddress: {address}:{rtsp}\nrtpAddress: {address}:{rtp}\n\
             rtcpAddress: {address}:{}\nmulticastRTPPort: {}\nmulticastRTCPPort: {}\n\
             rtspTransports: [tcp, udp]\nrtspAuthMethods: [digest]\n\
             rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\nmetrics: no\npprof: no\nplayback: no\n\
             authInternalUsers:\n- user: any\n  permissions:\n  - action: read\n\
             - user: vrcast\n  pass: '{password}'\n  ips: ['127.0.0.1']\n  permissions:\n  - action: publish\n\
             pathDefaults:\n  useAbsoluteTimestamp: true\npaths:\n  live: {{}}\n",
            rtp + 1, rtp + 2, rtp + 3
        )
    }

    async fn run(self, password: String, status: Arc<Mutex<ServerStatus>>, gate: watch::Sender<bool>) -> Result<()> {
        tokio::fs::create_dir_all(&self.directory).await?;
        // Never put credentials on argv. A private, uniquely named config
        // belongs only to this child and is unlinked when the task ends.
        let mut file = tempfile::Builder::new().prefix("media-").suffix(".yml").tempfile_in(&self.directory)?;
        file.write_all(self.contents(&password).as_bytes())?;
        file.flush()?;
        let path = file.into_temp_path();
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let mut child = command(&self.program).arg(&path).spawn()?;
            let info = child.stdout.take().context("MediaMTX stdout")?;
            let errors = child.stderr.take().context("MediaMTX stderr")?;
            // MediaMTX reports bind conflicts to stdout. Drain both streams
            // without keeping per-viewer diagnostics for the entire session.
            tokio::join!(
                listener_status(info, status.clone(), gate.clone()),
                listener_status(errors, status.clone(), gate.clone()),
            );
            gate.send_replace(false);
            let _ = child.wait().await;
            {
                let mut status = status.lock().unwrap_or_else(|e| e.into_inner());
                status.running = false;
                if status.error.is_empty() { status.error = "Компонент RTSP остановился."; }
            }
            failures = if start.elapsed() >= Duration::from_secs(20) { 1 } else { failures + 1 };
            if failures > 5 { return Ok(()); }
            sleep(Duration::from_millis(failures * 1500)).await;
        }
    }
}

struct Server {
    config: ServerConfig,
    task: JoinHandle<()>,
    state: Arc<Mutex<ServerStatus>>,
    publisher: Publisher,
    gate: watch::Receiver<bool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    fn launch(config: ServerConfig, tx: &broadcast::Sender<Bytes>) -> Self {
        let password = uuid::Uuid::new_v4().simple().to_string();
        let raw = format!("rtsp://vrcast:{password}@127.0.0.1:{}/live", config.port);
        let state = Arc::<Mutex<ServerStatus>>::default();
        let status = state.clone();
        let instance = config.clone();
        let (ready, gate) = watch::channel(false);
        let task = tokio::spawn(async move {
            if instance.run(password, status.clone(), ready).await.is_err() {
                *status.lock().unwrap_or_else(|e| e.into_inner()) = ServerStatus {
                    running: false,
                    error: "Не удалось запустить компонент RTSP.",
                };
            }
        });
        Self { config, task, state, publisher: Publisher::new(raw, None, tx, Some(gate.clone())), gate }
    }
}

pub(super) fn http_port(settings: &Value) -> u16 {
    std::env::var("VRCAST_PORT").ok().and_then(|v| v.parse().ok())
        .unwrap_or_else(|| number(&settings["port"], 4717.0) as u16)
}

#[cfg(all(test, target_os = "linux"))]
pub(super) async fn isolated_server(tools: &Tools) -> Result<(u16, String, tokio_util::task::AbortOnDropHandle<Result<()>>)> {
    let port = tokio::net::TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let credentials = uuid::Uuid::new_v4().simple().to_string();
    let password = credentials.clone();
    let server = ServerConfig {
        program: tools.path("mediamtx"),
        directory: tools.data.join("isolated"),
        port,
        direct: false,
    };
    let (ready, mut gate) = watch::channel(false);
    let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        server.run(password, Arc::default(), ready).await
    }));
    tokio::time::timeout(Duration::from_secs(8), gate.wait_for(|b| *b)).await??;
    Ok((port, credentials, task))
}

fn local_port(settings: &Value) -> u16 {
    std::env::var("VRCAST_RTSP_PORT").ok().and_then(|v| v.parse().ok())
        .unwrap_or_else(|| http_port(settings).saturating_add(1))
}

pub(super) struct Outputs {
    local: Option<Server>,
    remote: Option<Publisher>,
    tx: broadcast::Sender<Bytes>,
    height: u32,
}

impl Outputs {
    pub fn new(tx: broadcast::Sender<Bytes>) -> Self {
        Self { tx, local: None, remote: None, height: 0 }
    }

    pub fn configure(&mut self, tools: &Tools, settings: &Value) {
        let desired = ServerConfig::new(tools, settings).ok().filter(|s| s.program.is_file());
        // A failed executable can be replaced at exactly the same path by
        // the component installer. Re-arm a terminated listener on refresh.
        if self.local.as_ref().map(|s| &s.config) != desired.as_ref()
            || self.local.as_ref().is_some_and(|s|s.task.is_finished())
        {
            self.local = None;
            self.local = desired.map(|config| Server::launch(config, &self.tx));
        }
        let target = settings["remotePushUrl"].as_str().filter(|s| !s.is_empty() && settings["outputMode"] == "remote");
        let bind = settings["remoteBindAddress"].as_str().and_then(|s| s.parse::<Ipv4Addr>().ok());
        if self.remote.as_ref().map(|p| (p.raw.as_str(), p.bind)) != target.map(|s| (s, bind)) {
            self.remote = target.map(|url| Publisher::new(url.to_owned(), bind, &self.tx, None));
        }
    }

    pub fn key_frame(&mut self, height: u32) {
        // A setting can change while the old encoder is still on air. Reopen
        // RTSP only on the first IDR carrying the new sequence headers.
        let previous = std::mem::replace(&mut self.height, height);
        if previous == 0 || previous == height { return; }
        if let Some(server) = self.local.as_mut() {
            server.publisher = Publisher::new(server.publisher.raw.clone(), None, &self.tx, Some(server.gate.clone()));
        }
        if let Some(remote) = self.remote.take() {
            self.remote = Some(Publisher::new(remote.raw.clone(), remote.bind, &self.tx, None));
        }
    }

    pub fn remote_stats(&self) -> rtsp::Stats {
        self.remote.as_ref().map_or_else(rtsp::Stats::default, Publisher::stats)
    }

    pub fn status(&self, settings: &Value) -> Value {
        let server = self.local.as_ref().map(|s| *s.state.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_default();
        let local = self.local.as_ref().map(|s| s.publisher.stats()).unwrap_or_default();
        let port = local_port(settings);
        let address = if server.running { format!("rtsp://127.0.0.1:{port}/live") } else { String::new() };
        let remote = if settings["outputMode"] == "remote" {
            let stats = self.remote_stats();
            let (channel, play_url) = remote_play_url(settings).unwrap_or_default();
            let bind=self.remote.as_ref().and_then(|p|p.bind).map(|ip|ip.to_string()).unwrap_or_default();
            json!({
                "live":stats.live, "pushing":stats.pushing, "channelRejected":stats.rejected,
                "configured":self.remote.is_some(), "channel":channel, "url":play_url, "error":stats.error, "bindAddress":bind,
                "sourceAddress":stats.source_address.map(|ip|ip.to_string()).unwrap_or_default(),
                "tunPeer":stats.tun_peer,
                "reconnects":stats.reconnects,
            })
        } else { Value::Null };
        let direct = self.local.as_ref().is_some_and(|s| s.config.direct);
        let mut ips = settings["network"]["adapters"].as_array().into_iter().flatten()
            .filter_map(|a| a["address"].as_str()?.parse::<std::net::Ipv4Addr>().ok())
            .filter(|ip| direct && ip.is_private())
            .collect::<Vec<_>>();
        ips.sort_by_key(|ip| if ip.is_link_local() { 1 } else { 0 });
        ips.dedup();
        let lan_urls = ips.iter().map(|ip| format!("rtspt://{ip}:{port}/live")).collect::<Vec<_>>();
        let white = settings["whiteIp"].as_str().unwrap_or_default();
        let public = white.parse::<std::net::Ipv4Addr>().ok()
            .filter(|_| direct).map(|ip| format!("rtspt://{ip}:{port}/live")).unwrap_or_default();
        json!({
            "available": server.running && local.pushing, "live":server.running && local.live,
            "url":address, "remote":remote, "reconnects":local.reconnects,
            "error":if server.running { local.error } else { server.error },
            "lanUrls":lan_urls, "whiteIp":white,
            "direct":{"local":lan_urls.first().cloned().unwrap_or_default(), "white":public}
        })
    }
}

fn remote_play_url(settings: &Value) -> Result<(String, String)> {
    if let Some(raw) = settings["remotePlaybackUrl"].as_str().filter(|s| !s.is_empty()) {
        let link = url::Url::parse(raw)?;
        ensure!(link.scheme() == "rtspt" && link.has_host() && link.username().is_empty()
            && link.password().is_none() && link.query().is_none() && link.fragment().is_none(),
            "Некорректная публичная ссылка.");
        let channel = link.path().strip_prefix('/').unwrap_or_default();
        ensure!(!channel.is_empty() && channel.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "Некорректное имя канала.");
        return Ok((channel.to_owned(),raw.to_owned()));
    }
    let server = settings["servers"].as_array().into_iter().flatten()
        .find(|s| s["id"] == settings["activeServerId"]).context("Нет сервера.")?;
    let host = server["host"].as_str().context("Нет адреса.")?;
    ensure!(!host.is_empty() && host.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b':' | b'[' | b']')), "Некорректный адрес.");
    let port = number(&server["rtspPort"], 8554.0) as u16;
    let channel = server["channel"].as_str().filter(|s| !s.is_empty()).unwrap_or("live");
    ensure!(channel.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')), "Некорректный канал.");
    Ok((channel.to_owned(), format!("rtspt://{host}:{port}/{channel}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publisher_waits_for_its_own_listener_and_reports_bind_errors() {
        let (ready, gate) = watch::channel(false);
        let status = Arc::<Mutex<ServerStatus>>::default();
        listener_status(&b"ERR listen tcp 127.0.0.1:8554: bind: occupied\n"[..],status.clone(),ready.clone()).await;
        assert!(!*gate.borrow());
        assert!(status.lock().unwrap().error.contains("Порт"));
        listener_status(&b"INF [RTSP] started with listeners on 127.0.0.1:8554 (TCP)\n"[..],status.clone(),ready.clone()).await;
        assert!(*gate.borrow());
        ready.send_replace(false);
        listener_status(&b"INF [RTSP] listener opened on 127.0.0.1:8554 (TCP)\n"[..],status.clone(),ready).await;
        assert!(*gate.borrow());
        assert!(status.lock().unwrap().running);
    }

    #[test]
    fn lan_control_does_not_expose_video_and_rtp_is_always_even() {
        let tools = Tools { data: "data".into(), directory: "tools".into() };
        let mut c = ServerConfig::new(&tools, &json!({"lanAccess":true})).unwrap();
        assert!(!c.direct);
        for port in [4700, 4701] {
            c.port = port;
            let file = c.contents("test-only");
            assert!(file.contains("rtpAddress: 127.0.0.1:4702"));
            assert!(file.contains("rtcpAddress: 127.0.0.1:4703"));
            assert!(file.contains("ips: ['127.0.0.1']"));
            assert!(file.contains("pathDefaults:\n  useAbsoluteTimestamp: true"));
            assert!(file.contains("paths:\n  live: {}"));
        }
    }

    #[test]
    fn bridge_credentials_never_leak_into_the_viewer_link() {
        let config = json!({"activeServerId":"a","servers":[{"id":"a","host":"server.example","rtspPort":9000,"channel":"room"}],
            "remotePushUrl":"rtsp://private:key@127.0.0.1:8123/room"});
        assert_eq!(remote_play_url(&config).unwrap().1, "rtspt://server.example:9000/room");
        let public = json!({"remotePlaybackUrl":"rtspt://server.example:9000/room"});
        assert_eq!(remote_play_url(&public).unwrap().0,"room");
        let private = json!({"remotePlaybackUrl":"rtspt://private:key@server.example:9000/room"});
        assert!(remote_play_url(&private).is_err());
    }
}
