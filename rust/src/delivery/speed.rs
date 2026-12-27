//! Bound and authenticate every speed response. A partial reply, stale URL,
//! HTML page or FFmpeg's local socket buffer is not a throughput measurement.
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use axum::{Router, extract::{RawQuery, State}, http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response}, routing::get};
use bytes::Bytes;
use rand::RngCore;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::{Options, network::{self, Route}, process, servers};

const BLOCK: usize = 384 * 1024;
const SMALL: usize = 64 * 1024;

#[derive(Clone)]
pub(super) struct Samples {
    pending: Arc<Mutex<HashMap<String, Bytes>>>,
    pub lock: Arc<Semaphore>,
}

impl Default for Samples {
    fn default() -> Self {
        Self { pending: Arc::new(Mutex::new(HashMap::new())), lock: Arc::new(Semaphore::new(1)) }
    }
}

struct Ticket {
    id: String,
    data: Bytes,
    pool: Samples,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pool.pending.lock() { pending.remove(&self.id); }
    }
}

impl Samples {
    pub fn routes(&self) -> Router {
        Router::new().route("/stream/speedtest.bin", get(sample)).with_state(self.clone())
    }

    fn issue(&self, small: bool) -> Result<Ticket> {
        let id = Uuid::new_v4().simple().to_string();
        let mut bytes = vec![0u8; if small { SMALL } else { BLOCK }];
        rand::rng().fill_bytes(&mut bytes);
        let data = Bytes::from(bytes);
        let mut pending = self.pending.lock().map_err(|_| anyhow!("Проверка уже завершена"))?;
        ensure!(pending.is_empty(), "Проверка уже запущена");
        pending.insert(id.clone(), data.clone());
        Ok(Ticket { id, data, pool: self.clone() })
    }
}

async fn sample(State(pool): State<Samples>, RawQuery(query): RawQuery) -> Response {
    let Some(key) = query.filter(|q| q.len() == 32) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = pool.pending.lock().ok().and_then(|mut pending| pending.remove(&key));
    if let Some(data) = bytes {
        ([(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream")),
          (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"))], data).into_response()
    } else { StatusCode::NOT_FOUND.into_response() }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct Speed {
    pub kbps: u32,
    pub ttfb: u32,
    pub buffered: bool,
}

impl Speed {
    pub fn mbps(self) -> f64 { (self.kbps as f64 / 10.0).round() / 100.0 }

    fn sample(bytes:usize, initial:usize, ttfb:Duration, tail:Duration) -> Self {
        // The transfer clock starts when the first body bytes are already
        // here. Counting that burst a second time can double a 64 KiB probe.
        // An entirely buffered answer has no measurable streaming interval.
        let buffered=initial>=bytes || tail<Duration::from_millis(20);
        let (count,elapsed)=if buffered{(bytes,ttfb+tail)}else{(bytes-initial,tail)};
        Self {
            kbps:(count as f64 * 8. / elapsed.as_secs_f64().max(0.001) / 1000.).round() as u32,
            ttfb:ttfb.as_millis().max(1) as u32, buffered,
        }
    }
}

async fn block(options: &Options, base: &str, small: bool) -> Result<Speed> {
    let ticket = options.samples.issue(small)?;
    let start = Instant::now();
    let mut response = options.client.get(format!("{base}/stream/speedtest.bin?{}", ticket.id))
        .timeout(Duration::from_secs(if small { 2 } else { 6 })).send().await?;
    ensure!(response.status() == 200
        && response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("application/octet-stream")), "Сервис не отдал тестовый блок");
    let mut first = None;
    let mut initial = 0;
    let mut bytes = 0usize;
    while let Some(chunk) = response.chunk().await? {
        if chunk.is_empty() { continue; }
        let now=Instant::now();
        let arrived=*first.get_or_insert(now);
        // HTTP may split one socket read into multiple ready chunks.
        if now.duration_since(arrived)<Duration::from_millis(1){initial+=chunk.len();}
        let end = bytes.saturating_add(chunk.len());
        ensure!(ticket.data.get(bytes..end) == Some(chunk.as_ref()), "Повреждён тестовый блок");
        bytes = end;
    }
    ensure!(bytes == ticket.data.len(), "Неполный тестовый блок");
    let first = first.ok_or_else(|| anyhow!("Пустой тестовый блок"))?;
    Ok(Speed::sample(bytes,initial,first.duration_since(start),first.elapsed()))
}

pub(super) async fn measure(options: &Options, base: &str) -> Result<Speed> {
    let _guard = options.samples.lock.acquire().await?;
    let mut sample = block(options, base, false).await?;
    if sample.ttfb > 450
        && let Ok(warm) = block(options, base, true).await {
        sample.ttfb = sample.ttfb.min(warm.ttfb);
    }
    Ok(sample)
}

pub(super) async fn short(options: &Options, base: &str) -> Result<Speed> {
    let _guard = options.samples.lock.try_acquire()?;
    block(options, base, true).await
}

const CAP: usize = 40 * 1024 * 1024;

/// Time up to the peer's close after the last byte, including the time spent
/// in VPN and TCP buffers. A local write completion is not an acknowledgement.
async fn upload(mut source: TcpStream, mut peer: TcpStream) -> Result<u32> {
    let (mut client_read, mut client_write) = source.split();
    let (mut server_read, mut server_write) = peer.split();
    let started = Instant::now();
    let mut sent = 0;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut response = [0; 8192];
    let mut accepted = false;
    let mut prefix = Vec::new();
    let deadline = started + Duration::from_secs(5);
    while sent < CAP {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            n = client_read.read(&mut buffer) => {
                let read = n?;
                if read == 0 { break; }
                let size = read.min(CAP - sent);
                timeout_at(deadline + Duration::from_secs(3), server_write.write_all(&buffer[..size])).await??;
                sent += size;
            }
            n = server_read.read(&mut response) => {
                let read = n?;
                ensure!(read > 0, "Сервер прервал передачу до окончания замера");
                if !accepted {
                    prefix.extend_from_slice(&response[..read]);
                    accepted = prefix.windows(12).any(|p| p == b"RTSP/1.0 200");
                    ensure!(prefix.len() <= 65536, "Некорректный ответ RTSP");
                }
                client_write.write_all(&response[..read]).await?;
            }
        }
    }
    ensure!(accepted && sent >= 256 * 1024, "Сервер не принял проверочный канал. Проверьте ключ публикации.");
    server_write.shutdown().await?;
    let _ = client_write.shutdown().await;
    timeout(Duration::from_secs(45), async {
        while server_read.read(&mut response).await? > 0 {}
        Ok::<(), std::io::Error>(())
    }).await.map_err(|_| anyhow!("Сервер не подтвердил приём за 45 с"))??;
    Ok((sent as f64 * 8.0 / started.elapsed().as_secs_f64().max(0.5) / 1000.0).round() as u32)
}

pub(super) async fn measure_server(opts: &Options, target: &Value, bind: Route) -> Result<(u32, network::SocketPath)> {
    ensure!(!opts.offline, super::DISABLED);
    let exe = opts.tools.ffmpeg.as_deref().ok_or_else(|| anyhow!("FFmpeg не найден"))?;
    let _guard = opts.samples.lock.acquire().await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut temporary = target.clone();
    temporary["channel"] = format!("vrcast-speedtest-{}", Uuid::new_v4().simple()).into();
    let url = servers::push_url(&temporary, Some(listener.local_addr()?.port()));
    ensure!(!url.is_empty(), "Укажите ключ публикации");
    let mut child = process(exe)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
            "testsrc2=s=1280x720:r=30,noise=alls=100:allf=t", "-c:v", "libx264",
            "-preset", "ultrafast", "-qp", "0", "-an", "-f", "rtsp", "-rtsp_transport", "tcp"])
        .arg(&url).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let transmission = async {
        let (source, addr) = listener.accept().await?;
        ensure!(addr.ip().is_loopback(), "Неожиданный отправитель");
        let peer = network::connect_peer(servers::host(target), servers::port(target), bind).await?;
        Ok::<_, anyhow::Error>((source, peer))
    };
    let streams = tokio::select! {
        pair = timeout(Duration::from_secs(8), transmission) => pair??,
        _ = child.wait() => bail!("Не удалось запустить пробный поток FFmpeg")
    };
    let path = network::SocketPath::from_stream(&streams.1);
    let result = timeout(Duration::from_secs(54), upload(streams.0, streams.1)).await;
    let _ = timeout(Duration::from_secs(2), child.kill()).await;
    let kbps = result.map_err(|_| anyhow!("Сервер не подтвердил завершение замера"))??;
    Ok((kbps,path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn both_sample_sizes_exclude_bytes_already_received_at_first_payload() {
        for bytes in [SMALL,BLOCK] {
            let first=32*1024;
            let speed=Speed::sample(bytes,first,Duration::from_millis(248),
                Duration::from_secs_f64((bytes-first) as f64*8./2_048_000.));
            assert_eq!(speed,Speed{kbps:2048,ttfb:248,buffered:false});
        }
        let cached=Speed::sample(SMALL,SMALL,Duration::from_millis(256),Duration::ZERO);
        assert_eq!(cached,Speed{kbps:2048,ttfb:256,buffered:true});
        assert!(Speed::sample(SMALL,32*1024,Duration::from_millis(128),Duration::from_millis(4)).buffered);
    }

    #[tokio::test]
    async fn one_use_blocks_expire_on_cancellation_and_are_verifiable() {
        let opts = Options::new(PathBuf::new(), PathBuf::new(), 8100, true).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = opts.samples.routes();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let ticket = opts.samples.issue(true).unwrap();
        let url = format!("{base}/stream/speedtest.bin?{}", ticket.id);
        let response = opts.client.get(&url).send().await.unwrap();
        assert_eq!(response.bytes().await.unwrap(), ticket.data);
        assert_eq!(opts.client.get(&url).send().await.unwrap().status(), 404);
        drop(ticket);
        let canceled = opts.samples.issue(true).unwrap();
        let url = format!("{base}/stream/speedtest.bin?{}", canceled.id);
        drop(canceled);
        assert_eq!(opts.client.get(&url).send().await.unwrap().status(), 404);
        assert!(measure(&opts, &base).await.unwrap().kbps > 0);
        assert!(opts.samples.pending.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn upload_counts_only_data_drained_by_the_rtsp_peer() {
        let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut sender = TcpStream::connect(source.local_addr().unwrap()).await.unwrap();
        let mut receiver = TcpStream::connect(origin.local_addr().unwrap()).await.unwrap();
        let (client, _) = source.accept().await.unwrap();
        let (peer, _) = origin.accept().await.unwrap();
        let bridge = tokio::spawn(upload(client, peer));
        sender.write_all(b"OPTIONS / RTSP/1.0\r\n\r\n").await.unwrap();
        let mut request = [0; 64];
        assert!(receiver.read(&mut request).await.unwrap() > 0);
        receiver.write_all(b"RTSP/1.0 200 OK\r\n\r\n").await.unwrap();
        let mut reply = [0; 64];
        assert!(sender.read(&mut reply).await.unwrap() > 0);
        let writer = tokio::spawn(async move {
            sender.write_all(&vec![1; 300_000]).await.unwrap();
            sender.shutdown().await.unwrap();
        });
        let mut payload = Vec::new();
        receiver.read_to_end(&mut payload).await.unwrap();
        writer.await.unwrap();
        assert!(payload.len() >= 300_000);
        assert!(!bridge.is_finished(), "wait for the remote close");
        receiver.shutdown().await.unwrap();
        assert!(bridge.await.unwrap().unwrap() > 0);
    }
}
