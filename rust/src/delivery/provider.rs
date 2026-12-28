//! Scoped child processes for the three 0.62.x tunnel providers.
use std::net::Ipv4Addr;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpListener;
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use super::{Options, Task, Tools, media, network::{self, Bridge, Route}, process, ssh};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Provider { Cloudflare, Serveo, Pinggy }

impl Provider {
    pub const ALL: [Provider; 3] = [Self::Cloudflare, Self::Serveo, Self::Pinggy];

    pub fn key(self) -> &'static str {
        match self { Self::Cloudflare => "cloudflare", Self::Serveo => "serveo", Self::Pinggy => "pinggy" }
    }

    pub fn name(self) -> &'static str {
        match self { Self::Cloudflare => "Cloudflare", Self::Serveo => "Serveo", Self::Pinggy => "Pinggy" }
    }

    // Both SSH transports use guest sessions, never the owner's identity.
    // https://serveo.net/docs/ and https://pinggy.io/ (free plan)
    pub fn guest_minutes(self) -> Option<u64> {
        match self { Self::Cloudflare => None, Self::Serveo => Some(10), Self::Pinggy => Some(60) }
    }

    pub fn available(self, tools: &Tools) -> bool {
        match self {
            Self::Cloudflare => tools.cloudflared.is_some(),
            Self::Serveo => tools.plink.is_some() || tools.ssh.is_some(),
            Self::Pinggy => tools.plink.is_some() || (!cfg!(windows) && tools.ssh.is_some()),
        }
    }

    fn url(self, text: &str) -> Option<String> {
        static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| [
            Regex::new(r"(?i)(https://[a-z0-9-]+\.trycloudflare\.com)(?:[\s/|\x1b)]|$)").unwrap(),
            Regex::new(r"(?i)(https://[a-z0-9.-]+\.serveousercontent\.com)(?:[\s/|\x1b)]|$)").unwrap(),
            Regex::new(r"(?i)(https://[a-z0-9-]+\.free\.pinggy\.net)(?:[\s/|\x1b)]|$)").unwrap(),
        ]);
        let rule = &PATTERNS[match self { Self::Cloudflare => 0, Self::Serveo => 1, Self::Pinggy => 2 }];
        let url = rule.captures(text)?.get(1)?.as_str();
        if !network::valid_host(&url[8..]) { return None; }
        Some(url.to_ascii_lowercase())
    }
}

pub(super) struct Session {
    child: Child,
    pub base: String,
    pub metrics_port: Option<u16>,
    _streams: [Task; 2],
    _bridge: Option<Bridge>,
}

impl Session {
    pub fn owner(&self)->Option<u32> { self.child.id() }
    pub async fn wait(&mut self) { let _ = self.child.wait().await; }
    pub async fn stop(&mut self) { stop_child(&mut self.child).await; }

    #[cfg(all(test, any(windows, target_os = "linux")))]
    pub fn reaped(&mut self) -> bool { self.child.try_wait().is_ok_and(|s| s.is_some()) }
}

async fn stop_child(child: &mut Child) {
    if child.id().is_none() { return; }
    // Child::kill().await waits for process exit itself. Arm the deadline
    // before waiting, including when registration never finished.
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Error {
    pub message: &'static str,
    pub retry: bool,
    pub startup: bool,
}

impl Error {
    fn open(message: &'static str) -> Self { Self { message, retry: false, startup: true } }
    fn route(message: &'static str) -> Self { Self { message, retry: true, startup: true } }
}

fn edge_failure(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        let Some((_, detail)) = line.split_once("unable to establish connection with cloudflare edge") else {
            return false;
        };
        ["tls handshake with edge error: eof", "tls handshake with edge error: unexpected eof",
            "tls handshake timeout", "i/o timeout", "connection reset by peer", "forcibly closed by the remote host",
            "connectex: a connection attempt failed", "network is unreachable"]
            .iter().any(|needle| detail.contains(needle))
    })
}

/// Keep draining output after registration without retaining the process's
/// logs or unbounded buffers. A full stderr pipe can otherwise stall SSH.
fn drain(mut source: impl AsyncRead + Unpin + Send + 'static, tx: mpsc::Sender<Vec<u8>>) -> Task {
    Task(tokio::spawn(async move {
        let mut bytes = vec![0; 4096];
        loop {
            let Ok(size) = source.read(&mut bytes).await else { break };
            if size == 0 { break; }
            if tx.send(bytes[..size].to_vec()).await.is_err() {
                let _ = tokio::io::copy(&mut source, &mut tokio::io::sink()).await;
                break;
            }
        }
    }))
}

async fn registered(
    provider: Provider, mut rx: mpsc::Receiver<Vec<u8>>, allow_fallback: bool,
    mut observe: impl FnMut(&'static str),
) -> Result<String, Error> {
    let mut buffer = vec![];
    let mut registered = provider != Provider::Cloudflare;
    let mut requested = false;
    let mut address = None;
    while let Some(chunk) = rx.recv().await {
        buffer.extend_from_slice(&chunk);
        if buffer.len() > 16384 { buffer.drain(..buffer.len() - 16384); }
        let text = String::from_utf8_lossy(&buffer);
        if !registered {
            let state = text.to_ascii_lowercase();
            if !requested && state.contains("requesting new quick tunnel") {
                requested = true;
                observe("requested");
            }
            if state.contains("registered tunnel connection") {
                registered = true;
                observe("registered");
            }
        }
        if address.is_none() {
            address = provider.url(&text);
            if address.is_some() { observe("https"); }
            #[cfg(all(test, any(windows, target_os = "linux")))]
            if address.is_none() && provider != Provider::Cloudflare {
                for hint in ["permission denied", "connection refused", "connection timed out",
                    "host key verification failed", "forwarding failed", ".serveo.net",
                    ".serveousercontent.com", ".free.pinggy.net", ".pinggy-free.link", ".free.pinggy.link"] {
                    if text.to_ascii_lowercase().contains(hint) { observe(hint); }
                }
            }
        }
        if registered && let Some(base) = address { return Ok(base); }
        if !registered && allow_fallback && edge_failure(&text) {
            return Err(Error::route("Нет связи с узлом Cloudflare"));
        }
    }
    Err(Error::open("Процесс туннеля отключился до регистрации"))
}

pub(super) async fn launch(opts: &Options, provider: Provider, bind: Route, quic: bool, fallback: bool)
    -> Result<Session, Error> {
    if opts.offline { return Err(Error::open(super::DISABLED)); }
    let mut bridge = None;
    let mut metrics_port = None;
    let mut command = if provider == Provider::Cloudflare {
        let path = opts.tools.cloudflared.as_deref().ok_or_else(|| Error::open("Cloudflared не найден"))?;
        let mut cmd = process(path);
        #[cfg(all(test, any(windows, target_os = "linux")))]
        if opts.marker_stop.is_some() {
            // A guest connector must not inherit credentials, proxy settings,
            // config files or access to a preconfigured Cloudflare account.
            cmd.env_clear().env("HOME", &opts.data_dir).env("XDG_CONFIG_HOME", &opts.data_dir)
                .env("TMPDIR", &opts.data_dir).current_dir(&opts.data_dir);
        }
        cmd.args(["tunnel", "--no-autoupdate", "--protocol", if quic { "quic" } else { "http2" }]);
        if let Some(ip) = bind {
            cmd.args(["--edge-bind-address", &ip.to_string()]);
            for edge in network::edge_ips(ip).await { cmd.args(["--edge", &format!("{edge}:7844")]); }
        }
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await
            && let Ok(addr) = listener.local_addr() {
            metrics_port = Some(addr.port());
            cmd.args(["--metrics", &addr.to_string()]);
        }
        cmd.args(["--url", &format!("http://127.0.0.1:{}", opts.port)]);
        cmd
    } else {
        let pinggy = provider == Provider::Pinggy;
        let (host, ssh_port) = if pinggy { ("a.pinggy.io", 443) } else { ("serveo.net", 22) };
        let (peer, port) = if let Some(ip) = bind {
            let forward = Bridge::open(host.into(), ssh_port, ip).await
                .map_err(|_| Error::open("Не удалось открыть мост на выбранной карте"))?;
            let port = forward.port;
            bridge = Some(forward);
            ("127.0.0.1", port)
        } else { (host, ssh_port) };
        ssh::tunnel_command(opts, host, peer, port, pinggy).await
            .map_err(|_| Error::open("Не удалось подготовить SSH-соединение"))?
    };
    #[cfg(all(test, any(windows, target_os = "linux")))]
    if opts.marker_stop.is_some() && provider != Provider::Cloudflare {
        command.env_clear().env("HOME", &opts.data_dir)
            .env("XDG_CONFIG_HOME", &opts.data_dir).env("TMPDIR", &opts.data_dir)
            .current_dir(&opts.data_dir);
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root).env("TEMP", &opts.data_dir).env("TMP", &opts.data_dir);
        }
        #[cfg(target_os = "linux")]
        if provider == Provider::Pinggy {
            command.env("PATH", "/usr/bin:/bin").env("SSH_ASKPASS", "/bin/true").env("SSH_ASKPASS_REQUIRE", "force");
        }
    }
    let mut child = command.spawn().map_err(|_| Error::open("Не удалось запустить туннель"))?;
    let (tx, rx) = mpsc::channel(16);
    let streams = [
        drain(child.stdout.take().ok_or_else(|| Error::open("Туннель не отвечает"))?, tx.clone()),
        drain(child.stderr.take().ok_or_else(|| Error::open("Туннель не отвечает"))?, tx),
    ];
    let result = timeout(Duration::from_secs(25), registered(provider, rx, fallback, |_stage| {
        #[cfg(all(test, any(windows, target_os = "linux")))]
        if opts.marker_stop.is_some() {
            let protocol = if quic { "quic" } else { "http2" };
            if provider == Provider::Cloudflare { println!("CF-START protocol={protocol} stage={_stage}"); }
            else { println!("AUTO-ROUTE {provider:?} stage={_stage}"); }
        }
    })).await
        .unwrap_or_else(|_| Err(Error::route("Сервис не выдал адрес за 25 с")));
    let base = match result {
        Ok(url) => url,
        Err(error) => {
            stop_child(&mut child).await;
            return Err(error);
        }
    };
    Ok(Session { child, base, metrics_port, _streams: streams, _bridge: bridge })
}

pub(super) fn transport_category(error: &reqwest::Error) -> &'static str {
    // Never return the error text. Both the top-level error and its causes
    // can include the complete public URL, network addresses or headers.
    if error.is_timeout() { return if error.is_connect() { "connect_timeout" } else { "request_timeout" }; }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let detail = cause.to_string().to_ascii_lowercase();
        if ["dns error", "failed to lookup", "name or service not known", "temporary failure in name"]
            .iter().any(|needle| detail.contains(needle)) { return "dns"; }
        if ["certificate", "tls", "handshake", "invalid peer"]
            .iter().any(|needle| detail.contains(needle)) { return "tls"; }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            // Winsock resolver errors are localized, including their messages.
            #[cfg(windows)]
            if matches!(io.raw_os_error(), Some(11001..=11004)) { return "dns"; }
            use std::io::ErrorKind;
            match io.kind() {
                ErrorKind::ConnectionRefused => return "refused",
                ErrorKind::ConnectionReset => return "reset",
                ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => return "unreachable",
                ErrorKind::TimedOut => return "io_timeout",
                _ => {}
            }
        }
        source = cause.source();
    }
    if error.is_connect() { "connect" } else if error.is_body() { "body" } else { "transport" }
}

#[derive(Default)]
struct PendingName(u8);

impl PendingName {
    fn observed(&mut self, local_ready: bool, dns: bool) {
        self.0 = if local_ready && dns { self.0.saturating_add(1) } else { 0 };
    }

    fn extra(&self) -> Duration {
        if self.0 >= 2 { Duration::from_secs(50) } else { Duration::ZERO }
    }
}

#[derive(Clone, Copy)]
pub(super) enum NameWait {
    // Let Auto use an already verified alternative without stopping this connector.
    Delayed,
    // The full initial verification window has expired.
    Grace,
}

pub(super) async fn verify(opts: &Options, viewer: &reqwest::Client, session: &mut Session,
                           mut waiting: impl FnMut(NameWait)) -> Result<(), Error> {
    let standard = tokio::time::Instant::now() + Duration::from_secs(40);
    let mut name = PendingName::default();
    let mut notified = false;
    let mut delayed = false;
    #[cfg(all(test, any(windows, target_os = "linux")))]
    let mut attempt = 0u8;
    loop {
        // A newly allocated hostname may return a cached negative answer
        // for a minute. Keep this single registered process alive only if
        // the local connector is ready AND the system resolver is waiting.
        let until = standard + name.extra();
        let now = tokio::time::Instant::now();
        if now >= standard && now < until && !notified {
            notified = true;
            waiting(NameWait::Grace);
            #[cfg(all(test, any(windows, target_os = "linux")))]
            if opts.marker_stop.is_some() { println!("CF-PING dns_grace_seconds=50"); }
        }
        let message = if notified { "Публичное имя туннеля не открылось вовремя" }
            else { "Ссылка не открылась за 40 с" };
        if now >= until { return Err(Error {message, retry:true, startup:false}); }
        let (mut ready, mut dns) = (false, false);
        #[cfg(all(test, any(windows, target_os = "linux")))]
        { attempt += 1; }
        tokio::select! {
            _ = session.child.wait() => return Err(Error {
                message:"Процесс туннеля отключился во время проверки", retry:true, startup:false }),
            _ = tokio::time::sleep_until(until) => return Err(Error { message, retry:true, startup:false }),
            result = media::check_ping(&opts.client, viewer, &session.base, session.metrics_port, true, |step, result| {
                match result {
                    Ok(status) => {
                        if step == "ready" { ready = status == 200; }
                        #[cfg(all(test, any(windows, target_os = "linux")))]
                        if opts.marker_stop.is_some() { println!("CF-PING attempt={attempt} step={step} http={status}"); }
                    }
                    Err(error) => {
                        let category = transport_category(error);
                        dns = step == "public" && category == "dns";
                        #[cfg(all(test, any(windows, target_os = "linux")))]
                        if opts.marker_stop.is_some() { println!("CF-PING attempt={attempt} step={step} failure={category}"); }
                    }
                }
            }) => {
                if result.is_ok() { return Ok(()); }
                #[cfg(all(test, any(windows, target_os = "linux")))]
                if opts.marker_stop.is_some() && result.as_ref().is_err_and(|e|
                    matches!(e.message.as_str(), "неверный ответ сервиса" | "вместо потока пришла страница-заглушка")) {
                    println!("CF-PING attempt={attempt} failure=unexpected_body");
                }
            }
        }
        name.observed(ready, dns);
        if !delayed && !name.extra().is_zero() {
            delayed=true;
            waiting(NameWait::Delayed);
        }
        let now = tokio::time::Instant::now();
        let interval = if now >= standard { 4 } else { 2 };
        let wake = if notified { standard + name.extra() } else { standard };
        sleep(Duration::from_secs(interval).min(wake.saturating_duration_since(now))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    fn offline_guest() -> bool {
        use std::env;
        env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
            && env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
            && env::var("VRCAST_OFFLINE").as_deref() == Ok("1")
            && env::var("VRCAST_NO_TOOL_DOWNLOAD").as_deref() == Ok("1")
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "inert child for the offline Windows cancellation test"]
    fn guest_inert_connector() {
        if !offline_guest() || std::env::var("VRCAST_TEST_CONNECTOR").as_deref() != Ok("1") { return; }
        println!("INERT-CONNECTOR-READY");
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        std::thread::sleep(Duration::from_secs(10));
    }

    #[cfg(windows)]
    async fn windows_fixture() -> anyhow::Result<Child> {
        // Execute this one test only, never the desktop or a command shell.
        let mut child = process(&std::env::current_exe()?)
            .args(["--ignored", "--exact", "--nocapture", "delivery::provider::tests::guest_inert_connector"])
            .env("VRCAST_TEST_CONNECTOR", "1").spawn()?;
        let stdout = child.stdout.as_mut().unwrap();
        timeout(Duration::from_secs(4), async {
            let mut line = Vec::new();
            let marker = b"INERT-CONNECTOR-READY";
            while !line.windows(marker.len()).any(|part| part == marker) {
                anyhow::ensure!(stdout.read_buf(&mut line).await? > 0 && line.len() <= 4096,
                    "the inert connector did not acknowledge startup");
            }
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(child)
    }

    #[cfg(windows)]
    fn process_observer(pid: u32) -> std::io::Result<impl Fn() -> std::io::Result<bool>> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{OpenProcess, WaitForSingleObject},
        };
        // SAFETY: the PID belongs to this test's still-running child. Request
        // only SYNCHRONIZE and retain one handle across cancellation so that
        // a recycled PID cannot mask the result.
        let raw = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        if raw.is_null() { return Err(std::io::Error::last_os_error()); }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(move || {
            // SAFETY: the closure owns the process handle for this call.
            match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(std::io::Error::last_os_error()),
            }
        })
    }

    // The marker test waits for an explicit cancellation acknowledgement.
    // A real route change instead drops a Task mid-request. Exercise that
    // exact drop path against a bounded, inert child in the offline guest.
    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn cancelling_a_pending_connector_reaps_the_child_and_closes_the_socket() -> anyhow::Result<()> {
        use std::path::PathBuf;
        if !offline_guest() { return Ok(()); }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let opts = Options::new(PathBuf::new(), PathBuf::new(), addr.port(), true)?;
        #[cfg(target_os = "linux")]
        let mut child = process(std::path::Path::new("/usr/bin/sleep")).arg("10").spawn()?;
        #[cfg(windows)]
        let mut child = windows_fixture().await?;
        #[cfg(target_os = "linux")]
        let exited = {
            let proc_dir = PathBuf::from(format!("/proc/{}", child.id().unwrap()));
            move || proc_dir.try_exists().map(|alive| !alive)
        };
        #[cfg(windows)]
        let exited = process_observer(child.id().unwrap())?;
        let (tx, _rx) = mpsc::channel(2);
        let streams = [drain(child.stdout.take().unwrap(), tx.clone()), drain(child.stderr.take().unwrap(), tx)];
        let mut session = Session {
            child, base:format!("http://{addr}"), metrics_port:None, _streams:streams, _bridge:None,
        };
        let worker = Task(tokio::spawn(async move {
            let _ = verify(&opts, &opts.client, &mut session, |_| {}).await;
        }));
        let (mut socket, _) = timeout(Duration::from_secs(2),listener.accept()).await??;
        let mut request = vec![];
        timeout(Duration::from_secs(2), async {
            while !request.ends_with(b"\r\n\r\n") && request.len() <= 4096 {
                if socket.read_buf(&mut request).await? == 0 { break; }
            }
            Ok::<_, std::io::Error>(())
        }).await??;
        assert!(request.starts_with(b"GET /stream/ping "));
        assert!(!exited()?);
        let started = tokio::time::Instant::now();
        drop(worker);
        timeout(Duration::from_secs(2), async {
            assert!(matches!(socket.read_u8().await.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset));
            while !exited()? { sleep(Duration::from_millis(20)).await; }
            Ok::<_, std::io::Error>(())
        }).await??;
        println!("CONNECTOR cancellation=ok socket_closed=true process_gone=true elapsed_ms={}",
            started.elapsed().as_millis());
        Ok(())
    }

    #[test]
    fn only_a_registered_healthy_connector_waits_for_late_dns() {
        let mut name = PendingName::default();
        for _ in 0..5 { name.observed(false, true); }
        assert_eq!(name.extra(),Duration::ZERO);
        name.observed(true, true);
        assert_eq!(name.extra(),Duration::ZERO);
        name.observed(true, true);
        assert_eq!(name.extra(),Duration::from_secs(50));
        name.observed(true, false);
        assert_eq!(name.extra(),Duration::ZERO);
        for _ in 0..300 { name.observed(true, true); }
        assert_eq!(name.extra(),Duration::from_secs(50));
        name.observed(false, true);
        assert_eq!(name.extra(),Duration::ZERO);
    }

    #[tokio::test]
    async fn cloudflare_requires_service_domain_and_registration_not_just_any_url() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(b"Requesting new quick Tunnel on https://example.invalid https://bad.trycloudflare.com.other\n".to_vec()).await.unwrap();
        tx.send(b"https://correct.tryclo".to_vec()).await.unwrap();
        tx.send(b"udflare.com /\n Registered tunnel connection\n".to_vec()).await.unwrap();
        drop(tx);
        let mut events = vec![];
        assert_eq!(registered(Provider::Cloudflare, rx, true, |e| events.push(e)).await.unwrap(), "https://correct.trycloudflare.com");
        assert_eq!(events, vec!["requested", "registered", "https"]);
        let (tx, rx) = mpsc::channel(2);
        tx.send(b"https://not-yet.trycloudflare.com\n".to_vec()).await.unwrap();
        drop(tx);
        assert!(registered(Provider::Cloudflare, rx, true, |_| {}).await.is_err());
    }

    #[test]
    fn only_a_transport_error_on_the_registration_line_requests_a_new_route() {
        let prefix = "ERR Unable to establish connection with Cloudflare edge: ";
        assert!(edge_failure(&format!("{prefix}TLS handshake with edge error: EOF")));
        assert!(edge_failure(&format!("{prefix}read: connection reset by peer")));
        assert!(!edge_failure(&format!("{prefix}x509: invalid certificate")));
        assert!(!edge_failure(&format!("{prefix}denied\nERR request quick tunnel: i/o timeout")));
        assert!(Provider::Serveo.url("https://a.serveousercontent.com/").is_some());
        assert!(Provider::Pinggy.url("https://a.free.pinggy.net ").is_some());
        assert_eq!(Provider::Pinggy.url("\x1b[34mhttps://a.free.pinggy.net\x1b[0m").as_deref(),
            Some("https://a.free.pinggy.net"));
        assert_eq!(Provider::Serveo.url("public (https://a.serveousercontent.com)").as_deref(),
            Some("https://a.serveousercontent.com"));
        assert!(Provider::Serveo.url("https://a.serveousercontent.com.not-this.invalid").is_none());
    }
}
