//! GitHub Linux VM only. The encoder, public HLS listener, TCP, HTTP clients
//! and watchdog are real. Only the tunnel provider and input clip are simulated.
use super::{Air, Event, Pool, Task, media, ms, secs, tests::{pool, pull}};
use crate::service::Service;
use anyhow::{Context, Result, ensure};
use axum::{
    Router, body::Body, extract::State, http::{HeaderMap, Uri, header},
    response::Response, routing::get,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use reqwest::Client;
use serde_json::json;
use std::{
    io, path::Path,
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}},
};
use tokio::{
    net::TcpListener,
    sync::{Barrier, mpsc},
    time::{Instant, sleep, timeout},
};

struct Relay {
    origin: String,
    upstream: Client,
    interrupted: AtomicBool,
    stale: AtomicBool,
    cached: Mutex<Option<Bytes>>,
    segments: AtomicUsize,
    dropped: AtomicUsize,
    overlap: Barrier,
}

fn client(agent: &str) -> Result<Client> {
    Ok(Client::builder().no_proxy().user_agent(agent)
        .redirect(reqwest::redirect::Policy::none()).timeout(secs(5)).build()?)
}

async fn forward(State(relay): State<Arc<Relay>>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    let segment = path.ends_with(".ts");
    // Requests are issued to a fixed loopback origin. A varying delay applies
    // both to playlists and individual segments, even when pings still pass.
    let index = if segment { relay.segments.fetch_add(1, SeqCst) } else { 0 };
    if segment && index < 2 { relay.overlap.wait().await; }
    sleep(ms([35, 75, 110][index % 3])).await;
    if path == "/stream/live.m3u8" && relay.stale.load(SeqCst)
        && let Some(data) = relay.cached.lock().unwrap().clone() {
        return Response::builder().status(200).body(Body::from(data)).unwrap();
    }
    let upstream = relay.upstream.get(format!("{}{path}", relay.origin))
        .header(header::USER_AGENT, headers[header::USER_AGENT].clone())
        .send().await.unwrap();
    let status = upstream.status();
    let bytes = upstream.bytes().await.unwrap();
    if path == "/stream/live.m3u8" && status.is_success() {
        *relay.cached.lock().unwrap() = Some(bytes.clone());
    }
    let len = bytes.len();
    let body = if segment && status.is_success() && relay.interrupted.load(SeqCst) {
        relay.dropped.fetch_add(1, SeqCst);
        let half = bytes.slice(..len / 2);
        // Keep the advertised full Content-Length, then close the connection
        // inside a segment. A viewer must never cache this as a complete TS.
        Body::from_stream(stream::once(async move { Ok::<_, io::Error>(half) })
            .chain(stream::once(async {
                sleep(ms(30)).await;
                Err::<Bytes, _>(io::ErrorKind::ConnectionReset.into())
            })))
    } else { Body::from(bytes) };
    Response::builder().status(status).header(header::CONTENT_LENGTH, len).body(body).unwrap()
}

async fn latest(viewer: &Client, url: &str) -> Result<u64> {
    let text = viewer.get(format!("{url}/stream/live.m3u8"))
        .send().await?.error_for_status()?.text().await?;
    ensure!(text.starts_with("#EXTM3U") && !text.contains("DISCONTINUITY")
        && !text.contains("ENDLIST"), "invalid timeline");
    text.lines().rev().find_map(|s| s.strip_prefix("segment-")?.strip_suffix(".ts")?.parse().ok())
        .context("empty playlist")
}

async fn read(viewer: &Client, url: &str, id: u64) -> Result<Bytes> {
    let segment = viewer.get(format!("{url}/stream/segment-{id}.ts"))
        .send().await?.error_for_status()?.bytes().await?;
    ensure!(!segment.is_empty() && segment.len().is_multiple_of(188)
        && segment.chunks_exact(188).all(|p| p[0] == 0x47), "invalid segment");
    Ok(segment)
}

async fn pair(viewers: &[Client; 2], url: &str, id: u64) -> Result<usize> {
    let (a, b) = tokio::try_join!(read(&viewers[0], url, id), read(&viewers[1], url, id))?;
    ensure!(a == b, "the same segment yielded different bytes");
    Ok(a.len())
}

// Unlike the immediate diagnostic probe, exercise the actual retry clock
// and require the watchdog to schedule its own second sample.
async fn scheduled_probe(pool: &mut Pool, rx: &mut mpsc::Receiver<Event>) -> Result<()> {
    let due = pool.next();
    ensure!(due <= Instant::now()+secs(4), "watchdog did not schedule an early retry");
    tokio::time::sleep_until(due).await;
    pool.tick();
    let event = timeout(secs(4),rx.recv()).await?.context("missing watchdog event")?;
    ensure!(matches!(event, Event::Video(..)), "unexpected relay event");
    pool.handle(event);
    Ok(())
}

async fn clip(file: &Path) -> Result<()> {
    let output = timeout(secs(20), tokio::process::Command::new("ffmpeg").kill_on_drop(true)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30",
            "-f", "lavfi", "-i", "sine=frequency=427:sample_rate=48000", "-t", "24",
            "-c:v", "libx264", "-preset", "ultrafast", "-threads", "1", "-c:a", "aac", "-ac", "2"])
        .arg(file).output()).await??;
    ensure!(output.status.success(), "failed to generate synthetic clip");
    Ok(())
}

async fn exercise(service: &Service, file: &Path) -> Result<()> {
    let relay = Arc::new(Relay {
        origin: format!("http://127.0.0.1:{}", service.origin_port()),
        upstream: client("relay")?, interrupted: AtomicBool::new(false),
        stale: AtomicBool::new(false), cached: Mutex::new(None),
        segments: AtomicUsize::new(0), dropped: AtomicUsize::new(0), overlap: Barrier::new(2),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let router = Router::new().route("/stream/{*file}", get(forward)).with_state(relay.clone());
    let _server = Task(tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }));
    let viewers = [client("viewer-a")?, client("viewer-b")?];
    let engine = service.engine();
    engine.play("synthetic".into(), json!({
        "combinedUrl":file,"cached":true,"hasVideo":true,"hasAudio":true,"duration":24.0
    }), 0.0).await?;
    let state = timeout(secs(20), async {
        loop {
            let state = engine.status();
            if state["stream"]["ready"] == true && state["currentId"] == "synthetic"
                && state["progress"]["elapsed"].as_f64().unwrap_or(0.0) >= 1.5 {
                break state;
            }
            sleep(ms(100)).await;
        }
    }).await.context("waiting for synthetic playback")?;
    let mut pool = pool();
    let (tx, mut rx) = mpsc::channel(8);
    pool.tx = tx;
    pool.set_air(Air::read(&state));
    pool.status.base = url.clone();
    for slot in pool.slots.values_mut() {
        slot.base = url.clone();
        slot.ping_at = None;
    }
    let epoch = pool.active_epoch;
    let (a, b) = tokio::try_join!(latest(&viewers[0], &url), latest(&viewers[1], &url))?;
    ensure!(a.abs_diff(b) <= 1, "initial viewer positions diverged");
    let first = a.min(b);
    pool.opts.latest.send_replace((first,0));
    let started = Instant::now();
    let mut bytes = pair(&viewers, &url, first).await?;
    ensure!(started.elapsed() >= ms(70), "relay latency was skipped");
    pull(&mut pool, &mut rx).await;
    ensure!(pool.status.serves == Some(true));
    let interrupted = first + 1;
    while latest(&viewers[0], &url).await? < interrupted { sleep(ms(80)).await; }
    relay.interrupted.store(true, SeqCst);
    let (a, b, _) = tokio::join!(read(&viewers[0], &url, interrupted),
        read(&viewers[1], &url, interrupted), pull(&mut pool, &mut rx));
    ensure!(a.is_err() && b.is_err() && pool.status.serves == Some(true),
        "a partial segment was accepted or a single glitch rotated the link");
    pull(&mut pool, &mut rx).await;
    ensure!(relay.dropped.load(SeqCst) == 4 && pool.status.serves == Some(false));
    ensure!(media::ping(&pool.opts.client, &url, None).await.is_ok());
    ensure!(engine.status()["running"] == true);
    // Keep the relay broken long enough for the independent origin to advance.
    sleep(ms(1100)).await;
    relay.interrupted.store(false, SeqCst);
    let recovery = Instant::now();
    let (a, b, _) = tokio::join!(latest(&viewers[0], &url), latest(&viewers[1], &url),
        pull(&mut pool, &mut rx));
    let (a, b) = (a?, b?);
    ensure!(a.abs_diff(b) <= 1 && a.min(b) > interrupted, "timeline did not continue");
    for id in interrupted..=a.min(b) { bytes += pair(&viewers, &url, id).await?; }
    ensure!(pool.status.serves == Some(true) && pool.video_fails == 0
        && pool.active_epoch == epoch && pool.status.base == url);
    let after = engine.status();
    ensure!(after["currentId"] == "synthetic" && after["running"] == true
        && after["playback"]["revision"] == state["playback"]["revision"]);
    let recovered_ms = recovery.elapsed().as_millis();

    // A cached manifest can keep returning 200 and a valid TS even when the
    // audience is falling behind. Check the actual moving publisher position,
    // without examining any host clock or issuing an extra production fetch.
    relay.stale.store(true, SeqCst);
    let frozen = latest(&viewers[0],&url).await?;
    let origin = timeout(secs(9), async {
        loop {
            let current = latest(&viewers[0],&relay.origin).await?;
            if current.saturating_sub(frozen) >= 4 { break Ok::<_,anyhow::Error>(current); }
            sleep(ms(150)).await;
        }
    }).await.context("waiting for the live edge to overtake a cached manifest")??;
    pool.opts.latest.send_replace((origin,0));
    ensure!(pair(&viewers,&url,frozen).await? > 0);
    ensure!(media::ping(&pool.opts.client,&url,None).await.is_ok());
    let count = relay.segments.load(SeqCst);
    let noticed = Instant::now();
    pull(&mut pool,&mut rx).await;
    ensure!(pool.status.serves == Some(true));
    scheduled_probe(&mut pool,&mut rx).await?;
    let confirm_ms = noticed.elapsed().as_millis();
    ensure!(pool.status.serves == Some(false) && pool.status.error.contains("плейлист"));
    ensure!(relay.segments.load(SeqCst) == count, "wasted bandwidth fetching a known stale segment");
    relay.stale.store(false, SeqCst);
    let restored = Instant::now();
    scheduled_probe(&mut pool,&mut rx).await?;
    let retry_ms = restored.elapsed().as_millis();
    ensure!(pool.status.serves == Some(true) && pool.active_epoch == epoch && pool.status.base == url);
    let (fresh_a,fresh_b) = tokio::try_join!(latest(&viewers[0],&url), latest(&viewers[1],&url))?;
    ensure!(fresh_a.min(fresh_b) >= origin && fresh_a.abs_diff(fresh_b) <= 1);
    ensure!(pair(&viewers,&url,fresh_a.min(fresh_b)).await? > 0);
    println!("RELAY viewers=2 delay_ms=35..110 dropped=4 recovered_ms={recovered_ms} identical_segments={} bytes_per_viewer={} edge_delta_segments={} unchanged_url=true cached_lag={} stale_ts_fetches=0 stale_confirm_ms={confirm_ms} scheduled_retry_ms={retry_ms}",
        a.min(b) - first + 1, bytes, a.abs_diff(b), origin-frozen);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_relay_interruption_and_two_viewer_catchup() -> Result<()> {
    if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
        || std::env::var("VRCAST_OFFLINE").as_deref() != Ok("1") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("synthetic.mp4");
    clip(&file).await?;
    let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    std::fs::write(dir.path().join("config.json"), serde_json::to_vec(&json!({
        "port":port, "outputMode":"tunnel", "deliveryAuto":false, "lanAccess":false,
        "quality":"480p", "mediaQuality":"480p", "fps":30, "mediaFps":30,
        "videoBitrate":1500, "encoderMode":"cpu", "audioMode":"none"
    }))?)?;
    let service = Service::open(dir.path().to_owned(), dir.path().join("tools")).await?;
    let result = timeout(secs(45), exercise(&service, &file)).await;
    service.shutdown().await;
    result?
}
