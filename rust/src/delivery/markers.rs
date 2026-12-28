//! Optional hosted-VM connector smoke test. Never runs as a normal test.
//! Only individual short opaque markers and the standard probe are served.
//! The separate, explicitly enabled guest_video check uses a synthetic
//! encoder behind a different, bounded origin. Neither exposes controls.
#[cfg(target_os = "linux")]
#[path = "../../qa/guest_video.rs"]
mod guest_video;
use super::{Air, Event, Options, Pool, Provider, Reach, Settings, Task, ms, secs};
use crate::delivery::{PLAYER, Tools, limited_body, network, provider::transport_category, speed};
use anyhow::{Context, Result, anyhow, ensure};
use axum::{
    Router, body::Body, extract::State, http::{HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use reqwest::{Client, Url};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs, io::Read, path::PathBuf,
    sync::{Arc, atomic::{AtomicU16, AtomicUsize, Ordering}},
};
use tokio::{net::TcpListener, sync::mpsc, time::{Instant, sleep, timeout}};
use tokio_util::sync::CancellationToken;

const ROUNDS: usize = 6;
const MAX_REQUESTS: usize = 48;
const HEADER: &str = "x-vrcast-guest";

fn random() -> String { uuid::Uuid::new_v4().simple().to_string() }

struct Markers {
    key: String,
    values: [String; ROUNDS],
    seen: AtomicU16,
    requests: AtomicUsize,
    blocked: AtomicUsize,
    malformed: AtomicUsize,
    probes: AtomicUsize,
    stop: CancellationToken,
}

impl Markers {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            key: random(), values: std::array::from_fn(|_| random()),
            seen: AtomicU16::new(0), requests: AtomicUsize::new(0),
            blocked: AtomicUsize::new(0), malformed: AtomicUsize::new(0), probes: AtomicUsize::new(0),
            stop: CancellationToken::new(),
        })
    }

    fn client(&self) -> Result<Client> {
        let mut headers = HeaderMap::new();
        let mut key = HeaderValue::from_str(&self.key)?;
        key.set_sensitive(true);
        headers.insert(HEADER, key);
        Ok(Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
            .default_headers(headers).timeout(secs(5)).user_agent(PLAYER).build()?)
    }

    fn marker(&self, path: &str) -> Option<String> {
        if path == "/stream/ping" { return Some("vrcast".into()); }
        let (client, n) = path.strip_prefix("/marker/")?.split_once('/')?;
        if !matches!(client, "0" | "1") || n.len() != 1 { return None; }
        let index = n.parse::<usize>().ok()?;
        let value = self.values.get(index)?;
        let bit = 1u16 << (index * 2 + usize::from(client == "1"));
        (self.seen.fetch_or(bit, Ordering::AcqRel) & bit == 0).then(|| value.clone())
    }
}

async fn serve(State(state): State<Arc<Markers>>, request: Request<Body>) -> Response {
    if state.requests.fetch_add(1, Ordering::Relaxed) >= MAX_REQUESTS {
        state.stop.cancel();
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    if !request.headers().get(HEADER).is_some_and(|v| v.as_bytes() == state.key.as_bytes()) {
        state.blocked.fetch_add(1, Ordering::Relaxed);
        return StatusCode::NOT_FOUND.into_response();
    }
    if request.method() == Method::GET && request.uri().query().is_none()
        && let Some(message) = state.marker(request.uri().path()) {
        if request.uri().path() == "/stream/ping" { state.probes.fetch_add(1, Ordering::Relaxed); }
        return ([("cache-control", "no-store")], message).into_response();
    }
    state.malformed.fetch_add(1, Ordering::Relaxed);
    StatusCode::NOT_FOUND.into_response()
}

fn connector() -> Result<PathBuf> {
    // All opt-ins must hold before file access, socket creation or a child.
    for (name, value) in [
        ("GITHUB_ACTIONS", "true"), ("RUNNER_ENVIRONMENT", "github-hosted"),
        ("RUNNER_OS", if cfg!(windows) { "Windows" } else { "Linux" }),
        ("GITHUB_REPOSITORY", "Kevanko/VRCast-Bridge"),
        ("GITHUB_REF", "refs/heads/codex/rust-gpui"),
        ("VRCAST_QA_ALLOW_PUBLIC_MARKERS", "1"), ("VRCAST_OFFLINE", "0"),
        ("VRCAST_NO_TOOL_DOWNLOAD", "1"),
    ] {
        ensure!(env::var(name).as_deref() == Ok(value), "missing isolated marker-test permission: {name}");
    }
    ensure!(matches!(env::var("GITHUB_EVENT_NAME").as_deref(), Ok("push" | "workflow_dispatch")),
        "unsupported VM event");
    let (binary, expected) = if cfg!(windows) {
        ("plink.exe", "969f36879d5716aa1a9811f43a6a6510e8f08372dbeb9695b810b9c776f39c75".to_string())
    } else {
        ("cloudflared", env::var("VRCAST_QA_CLOUDFLARED_SHA256")?)
    };
    ensure!(expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()), "missing connector pin");
    let temp = PathBuf::from(env::var_os("RUNNER_TEMP").context("missing VM root")?).canonicalize()?;
    let path = temp.join("vrcast-marker-bin").join(binary);
    ensure!(path.canonicalize()? == path && path.symlink_metadata()?.is_file(), "ambiguous connector path");
    let mut image = fs::File::open(&path)?;
    ensure!((1..=128 << 20).contains(&image.metadata()?.len()), "invalid connector size");
    let mut digest = Sha256::new();
    let mut block = [0u8; 65536];
    loop {
        let n = image.read(&mut block)?;
        if n == 0 { break; }
        digest.update(&block[..n]);
    }
    ensure!(format!("{:x}", digest.finalize()).eq_ignore_ascii_case(&expected), "wrong connector digest");
    Ok(path)
}

fn allowed(base: &str) -> bool {
    let Ok(url) = Url::parse(base) else { return false };
    let Some(name) = url.host_str().and_then(|host| host.strip_suffix(".trycloudflare.com"))
        else { return false };
    !name.is_empty() && !name.contains('.') && base == format!("https://{name}.trycloudflare.com")
}

async fn receive(client: &Client, url: &str, viewer: usize, n: usize, expected: &[u8]) -> Result<u128> {
    let start = Instant::now();
    let response = client.get(format!("{url}/marker/{viewer}/{n}")).send().await
        .map_err(|e| anyhow!("marker transport failure={}", transport_category(&e)))?;
    ensure!(response.status() == 200, "marker HTTP {}", response.status().as_u16());
    let body = limited_body(response, 64).await.map_err(|_| anyhow!("truncated marker"))?;
    ensure!(body == expected, "marker does not match guest origin");
    Ok(start.elapsed().as_millis())
}

async fn exchange(pool: &mut Pool, rx: &mut mpsc::Receiver<Event>, state: &Markers, hold: u64) -> Result<()> {
    let started = Instant::now();
    println!("CF-START stage=launch");
    pool.boot();
    ensure!(pool.slots.len() == 1 && pool.slots.contains_key(&Provider::Cloudflare), "wrong provider");
    while pool.status.provider.is_none() {
        let event = rx.recv().await.context("connector closed")?;
        if let Event::Failed(_, _, failure) = &event {
            let stage = if failure.startup { "registration" } else { "verification" };
            println!("CF-STOP stage={stage} elapsed_ms={}", started.elapsed().as_millis());
            return Err(anyhow!("connector not ready: {}", failure.message));
        }
        pool.handle(event);
        pool.tick();
    }
    let open = started.elapsed().as_millis();
    println!("CF-START stage=verified elapsed_ms={open}");
    ensure!(pool.status.provider == Some(Provider::Cloudflare) && pool.status.bind.is_none()
        && allowed(&pool.status.base), "unexpected connector address");
    // Inspect only the running connector. Never log addresses, socket
    // numbers, network names or the ephemeral URL.
    let slot = &pool.slots[&Provider::Cloudflare];
    let pid = slot.owner.context("running connector has no PID")?;
    let source = network::tunnel_source(pid, 7844, slot.quic);
    let adapters = network::refresh_adapters(false).await?;
    let matched = adapters.iter().any(|nic| Some(nic.address) == source);
    println!("CF-PATH quic={} source_known={} matching_interface={matched}", slot.quic, source.is_some());
    ensure!(source.is_none() || matched, "reported connector source missing on host");
    paired_markers(&pool.status.base, rx, state, hold, open).await
}

async fn paired_markers(url: &str, rx: &mut mpsc::Receiver<Event>, state: &Markers,
                        hold: u64, open: u128) -> Result<()> {
    let (a, b) = (state.client()?, state.client()?);
    let mut slowest = 0;
    let mut skew = 0;
    let mut first = None;
    for (n, marker) in state.values.iter().enumerate() {
        let (left, right) = tokio::try_join!(
            receive(&a, url, 0, n, marker.as_bytes()),
            receive(&b, url, 1, n, marker.as_bytes()),
        )?;
        slowest = slowest.max(left.max(right));
        skew = skew.max(left.abs_diff(right));
        first.get_or_insert(left.max(right));
        if n == 0 && hold > 0 {
            // Hold the original connector and URL. No polling, second registration,
            // user media or extension of the one-shot request budget.
            println!("CF-IDLE begin_s={hold}");
            let idle = Instant::now();
            tokio::select! {
                _ = sleep(secs(hold)) => {},
                _ = state.stop.cancelled() => return Err(anyhow!("marker origin stopped during idle")),
                _ = rx.recv() => return Err(anyhow!("connector changed during idle")),
            }
            println!("CF-IDLE end_ms={}", idle.elapsed().as_millis());
        } else if n + 1 < ROUNDS {
            sleep(ms(350)).await;
        }
    }
    ensure!(state.seen.load(Ordering::Acquire) == (1 << (ROUNDS * 2)) - 1
        && !state.stop.is_cancelled(), "marker budget or sequence mismatch");
    println!("PUBLIC-MARKERS viewers=2 pairs={ROUNDS} ready_ms={open} first_pair_ms={} max_ms={slowest} max_pair_delta_ms={skew} total_requests={}",
        first.unwrap_or_default(), state.requests.load(Ordering::Relaxed));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires an explicitly authorized hosted VM and pinned cloudflared"]
async fn cloudflare_two_viewers() -> Result<()> {
    public_delivery(false).await
}

#[tokio::test]
#[ignore = "requires an explicitly authorized hosted VM and disposable public connectors"]
async fn auto_two_viewers() -> Result<()> {
    ensure!(env::var("VRCAST_QA_ALLOW_AUTO_MARKERS").as_deref()==Ok("1"), "automatic delivery not enabled");
    public_delivery(true).await
}

async fn auto_exchange(pool: &mut Pool, rx: &mut mpsc::Receiver<Event>, state: &Markers, hold: u64) -> Result<()> {
    let open = verified_auto(pool, rx, state).await?;
    paired_markers(&pool.status.base, rx, state, hold, open).await
}

async fn verified_auto(pool: &mut Pool, rx: &mut mpsc::Receiver<Event>, state: &Markers) -> Result<u128> {
    let started = Instant::now();
    pool.boot();
    ensure!(pool.slots.contains_key(&Provider::Cloudflare) == cfg!(target_os = "linux")
        && pool.slots.contains_key(&Provider::Pinggy)
        && !pool.slots.contains_key(&Provider::Serveo),
        "automatic selection was not exercised");
    // Let the real event loop launch backups and choose a working address.
    // The guest is allowed only one allocation per service; no retry storms.
    while pool.status.provider.is_none() {
        tokio::select! {
            event = rx.recv() => {
                let event = event.context("connector closed")?;
                let elapsed = started.elapsed().as_millis();
                match &event {
                    Event::Failed(p,_,why) => println!("AUTO-ROUTE {p:?} failed_ms={elapsed} registration={}", why.startup),
                    Event::Verifying(p,_,_) => println!("AUTO-ROUTE {p:?} registered_ms={elapsed}"),
                    Event::Ready(p,_,_,_) => println!("AUTO-ROUTE {p:?} ready_ms={elapsed}"),
                    Event::AwaitingDns(p,_,_) => println!("AUTO-ROUTE {p:?} pending_dns_ms={elapsed}"),
                    _ => {}
                }
                pool.handle(event);
                for slot in pool.slots.values_mut() { slot.retry = None; }
            }
            _ = tokio::time::sleep_until(pool.next()) => {}
        }
        pool.tick();
        ensure!(pool.slots.values().any(|s| s.stage!=super::Stage::Failed), "no public route verified");
    }
    let chosen = pool.status.provider.context("no provider")?;
    let open = started.elapsed().as_millis();
    let base = &pool.status.base;
    let parsed = Url::parse(base)?;
    let host = parsed.host_str().context("missing hostname")?;
    let valid = match chosen {
        Provider::Cloudflare => allowed(base),
        Provider::Serveo => host.ends_with(".serveousercontent.com"),
        Provider::Pinggy => host.ends_with(".free.pinggy.net"),
    };
    ensure!(valid && network::valid_host(host) && *base==format!("https://{host}")
        && pool.status.bind.is_none() && pool.slots[&chosen].base==*base,
        "unexpected public route");
    ensure!(state.probes.load(Ordering::Acquire)>0, "missing authorized origin probe");
    println!("AUTO-ROUTE chosen={chosen:?} verified_ms={open}");
    // Close unused forwards before the long idle. Never move a caller to a
    // second URL to pass the check. Commands all have kill_on_drop set.
    for (provider, slot) in &mut pool.slots {
        if *provider != chosen && let Some(mut task) = slot.process.take() {
            task.0.abort();
            let _ = (&mut task.0).await;
        }
    }
    while let Ok(event) = rx.try_recv() {
        ensure!(!matches!(event, Event::Failed(p,_,_) if p==chosen), "chosen connector stopped");
    }
    Ok(open)
}

async fn public_delivery(auto: bool) -> Result<()> {
    let binary = connector()?;
    let hold = match env::var("VRCAST_QA_MARKER_HOLD").ok().as_deref() {
        None | Some("0") => 0,
        Some("1860") => 1860,
        _ => return Err(anyhow!("unrecognized marker hold duration")),
    };
    let home = tempfile::tempdir()?;
    let state = Markers::new();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let tools = if cfg!(windows) {
        ensure!(auto && hold == 0, "Windows guest tests the bundled SSH helper on a fresh install");
        Tools { plink: Some(binary), ..Tools::default() }
    } else {
        Tools { cloudflared: Some(binary), ssh: auto.then(|| PathBuf::from("/usr/bin/ssh")), ..Tools::default() }
    };
    let opts = Options {
        data_dir: home.path().to_owned(), tools_dir: home.path().to_owned(),
        port: listener.local_addr()?.port(), offline: false,
        tools,
        client: state.client()?, samples: speed::Samples::default(), latest:tokio::sync::watch::channel((0,0)).0,
        marker_stop: Some(state.stop.clone()),
    };
    let router = Router::new().fallback(serve).with_state(state.clone());
    let _origin = Task(tokio::spawn(async move { let _ = axum::serve(listener, router).await; }));
    // Testing suppresses automatic speed samples. Never expose a playback endpoint.
    let preferred = if auto { "auto" } else { "cloudflare" };
    let settings = Settings::new(&json!({"tunnelProvider":preferred}), vec![None],
        &Reach::default(), true, &opts.tools);
    let (tx, mut rx) = mpsc::channel(8);
    let mut pool = Pool::new(opts, settings, Air::default(), tx);
    let result = timeout(secs(105 + hold), async {
        if auto { auto_exchange(&mut pool, &mut rx, &state, hold).await }
        else { exchange(&mut pool, &mut rx, &state, hold).await }
    }).await;
    state.stop.cancel();
    println!("CF-ORIGIN requests={} authorized_ping={} blocked={} malformed={} markers={} overall_timeout={}",
        state.requests.load(Ordering::Relaxed), state.probes.load(Ordering::Relaxed),
        state.blocked.load(Ordering::Relaxed), state.malformed.load(Ordering::Relaxed),
        state.seen.load(Ordering::Relaxed).count_ones(), result.is_err());
    for slot in pool.slots.values_mut() {
        if let Some(mut task) = slot.process.take() {
            timeout(secs(5), &mut task.0).await.context("connector cleanup timeout")??;
        }
    }
    result.context("marker test exceeded its deadline")?
}

// These observations never feed the resolver, the transport or the release
// gate. Test only a fresh guest-owned Quick Tunnel. Do not copy the marker
// client's secret header, a path, or a full URL into the DNS request.
#[cfg(target_os = "linux")]
async fn provider_answer(client: &Client, host: &str) -> (i64, usize, u64) {
    let reply = client.get("https://cloudflare-dns.com/dns-query")
        .query(&[("name", host), ("type", "A")])
        .header("accept", "application/dns-json").send().await;
    let Ok(reply) = reply else { return (-1, 0, 0); };
    if !reply.status().is_success() {
        return (-i64::from(reply.status().as_u16()), 0, 0);
    }
    let Ok(body) = limited_body(reply, 64 * 1024).await else { return (-2, 0, 0); };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else { return (-3, 0, 0); };
    let answers = parsed["Answer"].as_array().into_iter().flatten()
        .filter(|item| item["type"] == 1).count();
    let ttl = ["Answer", "Authority"].iter()
        .flat_map(|key| parsed[*key].as_array().into_iter().flatten())
        .filter_map(|record| record["TTL"].as_u64()).min().unwrap_or_default();
    (parsed["Status"].as_i64().unwrap_or(-4), answers, ttl)
}

#[cfg(target_os = "linux")]
async fn system_answer(host: &str) -> (usize, usize, i32) {
    match timeout(secs(3), tokio::net::lookup_host((host, 443))).await {
        Ok(Ok(addrs)) => {
            let (mut v4, mut v6) = (0, 0);
            for address in addrs {
                if address.is_ipv4() { v4 += 1; } else { v6 += 1; }
            }
            (v4, v6, 0)
        }
        Ok(Err(err)) => (0, 0, err.raw_os_error().unwrap_or(-1)),
        Err(_) => (0, 0, -2),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "diagnostic only: requires an isolated, explicitly authorized hosted VM"]
async fn fresh_name_readiness() -> Result<()> {
    let binary = connector()?;
    let delay = match env::var("VRCAST_QA_DNS_MODE").as_deref() {
        Ok("dns-immediate") => 0,
        Ok("dns-delayed") => 15,
        _ => return Err(anyhow!("unrecognized DNS timing experiment")),
    };
    let home = tempfile::tempdir()?;
    let state = Markers::new();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let opts = Options {
        data_dir: home.path().to_owned(), tools_dir: home.path().to_owned(),
        port: listener.local_addr()?.port(), offline: false,
        tools: Tools { cloudflared: Some(binary), ..Tools::default() },
        client: state.client()?, samples: speed::Samples::default(), latest:tokio::sync::watch::channel((0,0)).0,
        marker_stop: Some(state.stop.clone()),
    };
    let router = Router::new().fallback(serve).with_state(state.clone());
    let _origin = Task(tokio::spawn(async move { let _ = axum::serve(listener, router).await; }));
    let dns = Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(secs(4)).build()?;
    let mut session = crate::delivery::provider::launch(&opts, Provider::Cloudflare, None, false, false)
        .await.map_err(|e| anyhow!("registration failed: {}", e.message))?;
    let result = async {
        ensure!(allowed(&session.base), "unexpected connector address");
        let base = session.base.clone();
        let host = &base["https://".len()..];
        ensure!(network::valid_host(host), "unexpected hostname");
        let start = Instant::now();
        for t in [0, 3, 7, 15, 25, 45, 70, 95, 125, 160] {
            if t < delay { continue; }
            tokio::time::sleep_until(start + secs(t)).await;
            ensure!(!state.stop.is_cancelled() && !session.reaped(), "connector stopped");
            let (system, public) = tokio::join!(system_answer(host), provider_answer(&dns,host));
            let (v4, v6, os_error) = system;
            let (status, count, ttl) = public;
            println!("CF-DNS delay_s={delay} t_ms={} os_v4={v4} os_v6={v6} os_error={os_error} cf_status={status} cf_v4={count} ttl={ttl}", start.elapsed().as_millis());
            if v4+v6 > 0 {
                let uri = format!("{}/stream/ping",session.base);
                if let Ok(response) = opts.client.get(uri).send().await
                    && response.status() == 200
                    && limited_body(response, 64).await.is_ok_and(|bytes| bytes.as_slice() == b"vrcast")
                    && state.probes.load(Ordering::Acquire) > 0
                {
                    println!("CF-DNS verified_ms={} via=system",start.elapsed().as_millis());
                    return Ok(());
                }
            }
        }
        Err(anyhow!("disposable hostname unavailable through the system resolver"))
    }.await;
    state.stop.cancel();
    session.stop().await;
    ensure!(session.reaped(), "connector was not cleaned up");
    result
}

#[tokio::test]
async fn one_time_origin_has_no_media_controls_or_other_data() {
    let guest = Markers::new();
    for (path, method, auth, expected) in [
        ("/stream/ping", "GET", false, 404),
        ("/stream/ping", "GET", true, 200),
        ("/stream/live.m3u8", "GET", true, 404),
        ("/stream/speedtest.bin", "GET", true, 404),
        ("/api/status", "GET", true, 404),
        ("/watch", "GET", true, 404),
        ("/marker/0/0", "GET", false, 404),
        ("/marker/0/0", "POST", true, 404),
        ("/marker/0/0?query", "GET", true, 404),
        ("/marker/0/0", "GET", true, 200),
        ("/marker/0/0", "GET", true, 404),
        ("/marker/1/0", "GET", true, 200),
        ("/marker/1/6", "GET", true, 404),
    ] {
        let request = Request::builder().method(method).uri(path);
        let request = if auth { request.header(HEADER, guest.key.as_str()) } else { request };
        let response = serve(State(guest.clone()), request.body(Body::empty()).unwrap()).await;
        assert_eq!(response.status().as_u16(), expected);
    }
    guest.requests.store(MAX_REQUESTS, Ordering::Relaxed);
    let request = Request::builder().uri("/stream/ping").header(HEADER, guest.key.as_str());
    let response = serve(State(guest.clone()), request.body(Body::empty()).unwrap()).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(guest.stop.is_cancelled());
    assert!(allowed("https://test-host.trycloudflare.com"));
    assert!(!allowed("http://test-host.trycloudflare.com"));
    assert!(!allowed("https://test-host.trycloudflare.com.other"));
    assert!(!allowed("https://wrong@test-host.trycloudflare.com"));
}
