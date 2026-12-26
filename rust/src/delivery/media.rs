//! Validate the same manifest and last TS segment a player receives. The
//! segment is inspected incrementally, not retained in the delivery process.
use super::{Demand, limited_body, now_ms};
use chrono::DateTime;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

const MAX_SEGMENT: usize = 16 * 1024 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Failure {
    pub message: String,
    pub definitive: bool,
    pub timeout_duration: Option<f64>,
}

impl Failure {
    fn new(message: &str, definitive: bool) -> Self {
        Self { message: message.into(), definitive, timeout_duration: None }
    }

    fn network(err: reqwest::Error) -> Self {
        Self::new(if err.is_timeout() { "сервис не ответил вовремя" } else { "нет ответа по сети" }, false)
    }

    fn status(status: u16) -> Self {
        if matches!(status, 404 | 421 | 502..=504 | 520..=530) {
            Self::new("сервис сообщил, что туннеля нет", true)
        } else {
            Self::new(&format!("ответ сервиса {status}"), false)
        }
    }

    fn segment(err: reqwest::Error, duration: Option<f64>) -> Self {
        if err.is_timeout() {
            Self { timeout_duration: duration, ..Self::new("сегмент не загрузился вовремя", true) }
        } else { Self::new("загрузка сегмента прервалась", true) }
    }
}

#[cfg(test)]
pub(super) async fn ping(client: &Client, base: &str, metrics_port: Option<u16>) -> Result<(), Failure> {
    check_ping(client, client, base, metrics_port, false, |_, _| {}).await
}

/// A quick tunnel can accept a real player while its local readiness
/// endpoint is still catching up. Keep the 0.62.x fast 503 signal for a
/// running watchdog, but always require the actual public response at boot.
pub(super) async fn check_ping(
    local: &Client, viewer: &Client, base: &str, metrics_port: Option<u16>, starting: bool,
    mut observe: impl FnMut(&'static str, Result<u16, &reqwest::Error>),
) -> Result<(), Failure> {
    if let Some(port) = metrics_port {
        let metrics = local.get(format!("http://127.0.0.1:{port}/ready"))
            .timeout(Duration::from_secs(2)).send().await;
        observe("ready", metrics.as_ref().map(|r| r.status().as_u16()));
        if !starting && metrics.is_ok_and(|response| response.status() == 503) {
            return Err(Failure::status(503));
        }
    }
    let response = viewer.get(format!("{base}/stream/ping"))
        .header("cache-control", "no-cache")
        .timeout(Duration::from_secs(6)).send().await;
    observe("public", response.as_ref().map(|r| r.status().as_u16()));
    let response = response.map_err(Failure::network)?;
    if response.status() != 200 { return Err(Failure::status(response.status().as_u16())); }
    let body = limited_body(response, 1024).await.map_err(|_| Failure::new("неверный ответ сервиса", true))?;
    if std::str::from_utf8(&body).is_ok_and(|s| s.trim() == "vrcast") { Ok(()) }
    else { Err(Failure::new("вместо потока пришла страница-заглушка", true)) }
}

#[derive(Debug)]
struct Playlist {
    segment: Url,
    duration: Option<f64>,
    start: Option<f64>,
    end: Option<f64>,
    offset: f64,
}

impl Playlist {
    fn parse(url: &str, body: &[u8]) -> Result<Self, Failure> {
        let invalid = || Failure::new("вместо плейлиста пришла страница или заглушка", true);
        let text = std::str::from_utf8(body).map_err(|_| invalid())?;
        let mut lines = text.trim_start().lines().map(str::trim);
        if lines.next() != Some("#EXTM3U") { return Err(invalid()); }
        let base = Url::parse(url).map_err(|_| invalid())?;
        let mut offset = -3.0;
        let mut start = None;
        let mut end = None;
        let mut date = None;
        let mut total = 0.0;
        let mut duration = None;
        let mut latest = None;
        let mut segment = None;
        for line in lines {
            if let Some(attrs) = line.strip_prefix("#EXT-X-START:") {
                if let Some(value) = attrs.split(',').find_map(|s| s.trim().strip_prefix("TIME-OFFSET="))
                    .and_then(|s| s.parse::<f64>().ok()).filter(|f| f.is_finite()) { offset = value; }
            } else if let Some(ts) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
                date = DateTime::parse_from_rfc3339(ts)
                    .or_else(|_| DateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S%.f%z"))
                    .ok().map(|d| d.timestamp_millis() as f64);
            } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value.split(',').next().and_then(|s| s.parse::<f64>().ok())
                    .filter(|f| f.is_finite() && *f > 0.0 && *f < 86_400.0);
            } else if !line.is_empty() && !line.starts_with('#') {
                let item = base.join(line).map_err(|_| invalid())?;
                // This application serves same-origin MPEG-TS only. A third
                // party response must not make us open a different service.
                if item.origin() != base.origin() || item.username() != "" || item.password().is_some()
                    || !item.path().starts_with("/stream/") || !item.path().ends_with(".ts") {
                    return Err(Failure::new("в плейлисте неверный адрес сегмента", true));
                }
                segment = Some(item);
                latest = duration.take();
                if let Some(at) = date.take() {
                    start.get_or_insert(at - total);
                    end = Some(at);
                }
                if let Some(seconds) = latest {
                    total += seconds * 1000.0;
                    if let Some(v) = &mut end { *v += seconds * 1000.0; }
                }
            }
        }
        let segment = segment.ok_or_else(|| Failure::new("в плейлисте пока нет сегмента", true))?;
        Ok(Self { segment, duration: latest, start, end, offset })
    }

    fn latency(&self, now: i64) -> (Option<f64>, Option<f64>) {
        let (Some(start), Some(end), Some(_)) = (self.start, self.end, self.duration)
            else { return (None, None) };
        if end < start { return (None, None); }
        let at = if self.offset < 0.0 { end } else { start };
        let playing = (at + self.offset * 1000.0).clamp(start, end);
        let age = |pos: f64| Some((((now as f64).max(end) - pos) / 100.0_f64).round() / 10.0);
        (age(playing), age(start))
    }

    fn edge(&self, origin: u64) -> Result<(), Failure> {
        if origin == 0 { return Ok(()); }
        let id = self.segment.path().rsplit('/').next()
            .and_then(|name| name.strip_prefix("segment-"))
            .and_then(|name| name.strip_suffix(".ts"))
            .and_then(|digits| digits.parse::<u64>().ok());
        // Compare with the segment already published BEFORE the request.
        // A slow transfer must not count as a stale cached playlist. The
        // player's intentional start offset does not affect the last entry.
        if id.is_none_or(|id| origin.saturating_sub(id) > 3) {
            return Err(Failure::new("публичный плейлист отстал от эфира", true));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Transport(usize);

impl Transport {
    fn accept(&mut self, data: &[u8]) -> Result<(), Failure> {
        if self.0.saturating_add(data.len()) > MAX_SEGMENT {
            return Err(Failure::new("слишком большой сегмент", true));
        }
        let offset = (188 - self.0 % 188) % 188;
        if data.iter().skip(offset).step_by(188).any(|byte| *byte != 0x47) {
            return Err(Failure::new("вместо видео пришёл ответ другого формата", true));
        }
        self.0 += data.len();
        Ok(())
    }

    fn finish(self) -> Result<usize, Failure> {
        if self.0 > 0 && self.0.is_multiple_of(188) { Ok(self.0) }
        else { Err(Failure::new("неполный сегмент MPEG-TS", true)) }
    }
}

#[derive(Debug)]
pub(super) struct Sample {
    pub elapsed_ms: u32,
    pub bytes: usize,
    pub duration: Option<f64>,
    pub metrics: Value,
}

pub(super) async fn video(client: &Client, hls: &str, origin: u64) -> Result<Sample, Failure> {
    let resp = client.get(hls).header("cache-control", "no-cache").send().await.map_err(Failure::network)?;
    if resp.status() != 200 { return Err(Failure::status(resp.status().as_u16())); }
    let body = limited_body(resp, MAX_MANIFEST).await.map_err(|_| Failure::new("плейлист не прочитан", true))?;
    let playlist = Playlist::parse(hls, &body)?;
    playlist.edge(origin)?;
    let start = Instant::now();
    let mut resp = client.get(playlist.segment.clone()).send().await
        .map_err(|err| Failure::segment(err, playlist.duration))?;
    if resp.status() != 200 || resp.content_length().is_some_and(|n| n > MAX_SEGMENT as u64) {
        return Err(Failure::new(&format!("сегмент не отдался ({})", resp.status().as_u16()), true));
    }
    let mut transport = Transport::default();
    while let Some(chunk) = resp.chunk().await.map_err(|e| Failure::segment(e, playlist.duration))? {
        transport.accept(&chunk)?;
    }
    let bytes = transport.finish()?;
    let elapsed_ms = start.elapsed().as_millis().max(1) as u32;
    let now = now_ms();
    let (latency, maximum) = playlist.latency(now);
    let metrics = json!({
        "checkedAt":now, "segmentMs":elapsed_ms, "throughputMbps":null,
        "durationSec":playlist.duration, "audienceLatencySec":latency, "audienceLatencyMaxSec":maximum,
    });
    Ok(Sample { elapsed_ms, bytes, duration: playlist.duration, metrics })
}

/// Reserve 128 kbit/s of audio, HLS framing overhead and room for two
/// simultaneous requests. Each segment incurs its own time-to-first-byte.
pub(super) fn ceiling(kbps: u32, ttfb_ms: u32) -> u32 {
    if kbps == 0 { return 0; }
    let transfer = ((900.0 - ttfb_ms as f64) / 2.0).clamp(0.0, 400.0);
    (kbps as f64 * transfer / 1000.0 - 128.0).round().clamp(600.0, 8000.0) as u32
}

pub(super) fn initial_budget(kbps: u32, ttfb_ms: u32) -> u32 {
    let cap = ceiling(kbps, ttfb_ms);
    if cap <= 4500 || ttfb_ms <= 250 { return cap; }
    let share = (kbps as f64 * (900.0 - ttfb_ms as f64) / 3000.0 - 128.0).round();
    cap.min(share.max(4500.0) as u32)
}

pub(super) fn offset(kbps: u32, ttfb_ms: u32) -> f64 {
    match (kbps, ttfb_ms) {
        (4500.., 1..=250) => 2.0,
        (1800.., 1..=450) => 2.5,
        _ => 3.0,
    }
}

#[derive(Default)]
pub(super) struct Budget {
    pub kbps: u32,
    pub streak: i8,
    pub limit: u32,
}

impl Budget {
    pub fn from_speed(kbps: u32, ttfb: u32) -> Self {
        Self { kbps: initial_budget(kbps, ttfb), streak: 0, limit: ceiling(kbps, ttfb) }
    }

    pub fn observe(&mut self, rate: u32, elapsed_ms: u32, duration: Option<f64>, bytes: usize, timed_out: bool) {
        let prev = std::mem::take(&mut self.streak);
        let Some(secs) = duration.filter(|v| v.is_finite() && *v > 0.0) else { return };
        if elapsed_ms == 0 || rate == 0 { return; }
        let fraction = elapsed_ms as f64 / (secs * 1000.0);
        let throughput = bytes as f64 * 8.0 / elapsed_ms as f64;
        if (timed_out || fraction >= 0.9) && rate > 600 {
            if !timed_out && fraction < 1.5 && prev <= 0 {
                self.streak = 1;
                return;
            }
            let capacity = if bytes > 0 { throughput } else { (rate as f64 + 128.0) / fraction.max(1.0) };
            self.kbps = (rate as f64 * 0.7).min(capacity * 0.75 - 128.0).round().max(600.0) as u32;
            return;
        }
        let current = if self.kbps > 0 { self.kbps } else { rate };
        let limit = if self.limit > 0 { self.limit } else { ceiling(throughput.round() as u32, 0) };
        // A static title card is not evidence that the route recovered.
        if fraction <= 0.55 && current < limit && bytes as f64 * 8.0 >= rate as f64 * secs * 500.0 {
            self.streak = prev.min(0) - 1;
            if self.streak <= -3 {
                self.kbps = limit.min((current as f64 * 1.2).round() as u32);
                self.streak = 0;
            }
        }
    }
}

pub(super) fn behind(previous: Option<Demand>, sample: Demand) -> bool {
    if sample.latest < sample.id || sample.latest - sample.id >= 12 { return false; }
    if sample.latest - sample.id >= 6 { return true; }
    let Some(last) = previous else { return false };
    let gap = sample.observed_at.saturating_sub(last.observed_at);
    last.id.checked_add(1) == Some(sample.id) && (1250..=6000).contains(&gap)
        && sample.updated_at > 0 && (sample.latest > sample.id || sample.observed_at.saturating_sub(sample.updated_at) >= 500)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use tokio::net::TcpListener;

    const HLS: &str = "https://example.invalid/stream/live.m3u8";

    #[test]
    fn manifest_timeline_handles_ffmpeg_timestamps_and_negative_offset() {
        let text = b"#EXTM3U\r\n#EXT-X-START:TIME-OFFSET=-1.5,PRECISE=YES\r\n\
            #EXTINF:1,\r\nsegment-1.ts\r\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:02.500+0000\r\n\
            #EXTINF:1.0,\r\nsegment-2.ts\r\n#EXTINF:1,\r\nsegment-3.ts?q=1\r\n";
        let p = Playlist::parse(HLS, text).unwrap();
        assert_eq!(p.latency(4800), (Some(1.8), Some(3.3)));
        assert_eq!(p.latency(4000), (Some(1.5), Some(3.0)));
        assert_eq!(p.duration, Some(1.0));
        assert_eq!(p.segment.path(), "/stream/segment-3.ts");
        assert!(Playlist::parse(HLS, b"#EXTM3U\nhttps://other.invalid/stream/segment-3.ts").is_err());
        assert!(Playlist::parse(HLS, b"#EXTM3U\n../api/key.ts").is_err());
        assert!(Playlist::parse(HLS, b"<!doctype html>").is_err());
    }

    fn segment() -> Vec<u8> {
        let mut data = vec![0; 188 * 7];
        for byte in data.iter_mut().step_by(188) { *byte = 0x47; }
        data
    }

    #[test]
    fn arbitrary_transport_chunk_boundaries_and_partial_segments() {
        let data = segment();
        for n in [1, 7, 187, 188, 189, 1024, 4096] {
            let mut reader = Transport::default();
            for chunk in data.chunks(n) { reader.accept(chunk).unwrap(); }
            assert_eq!(reader.finish().unwrap(), data.len());
        }
        assert!(Transport::default().accept(b"<html>").is_err());
        let mut reader = Transport::default();
        reader.accept(&data[..data.len() - 1]).unwrap();
        assert!(reader.finish().is_err());
        assert!(Transport(MAX_SEGMENT).accept(b"X").is_err());
    }

    #[test]
    fn conservative_startup_drop_and_recovery() {
        assert_eq!(ceiling(10000, 200), 3372);
        assert_eq!(ceiling(10000, 500), 1872);
        assert_eq!(ceiling(26886, 392), 6701);
        assert_eq!(initial_budget(26886, 392), 4500);
        assert_eq!(initial_budget(9447, 327), 2579);
        assert_eq!(initial_budget(50000, 50), 8000);
        assert_eq!(initial_budget(50000, 1200), 600);
        assert_eq!(offset(4500, 250), 2.0);
        assert_eq!(offset(4470, 250), 2.5);
        let mut b = Budget::from_speed(50000, 50);
        b.observe(8000, 2000, Some(1.0), 500000, false);
        assert_eq!(b.kbps, 1372);
        b.observe(1372, 9000, Some(1.0), 0, true);
        assert_eq!(b.kbps, 600);
        for _ in 0..5 { b.observe(600, 100, Some(1.0), 1800, false); }
        assert_eq!(b.kbps, 600);
        for _ in 0..3 { b.observe(600, 100, Some(1.0), 75200, false); }
        assert_eq!(b.kbps, 720);
        b.observe(720, 930, Some(1.0), 75200, false);
        assert_eq!(b.kbps, 720);
        b.observe(720, 940, Some(1.0), 75200, false);
        assert_eq!(b.kbps, 600);
    }

    #[tokio::test]
    async fn stale_readiness_cannot_hide_a_real_public_response_or_accept_a_placeholder() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/ready", get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }))
            .route("/stream/ping", get(|| async { "vrcast" }))
            .route("/bad/stream/ping", get(|| async { "<html>" }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");
        let mut steps = Vec::new();
        let port = Some(addr.port());
        let reply = check_ping(&client, &client, &base, port, true, |step, code| {
            steps.push((step, code.unwrap()));
        }).await;
        assert!(reply.is_ok());
        assert_eq!(steps, [("ready", 503), ("public", 200)]);
        assert!(check_ping(&client, &client, &format!("{base}/bad"), port, true, |_, _| {}).await.is_err());
        assert!(ping(&client, &base, port).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn a_successful_playlist_is_insufficient_without_real_video() {
        for good in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new()
                .route("/stream/ping", get(|| async { "vrcast" }))
                .route("/stream/live.m3u8", get(|| async { "#EXTM3U\n#EXTINF:1,\nsegment-4.ts\n" }))
                .route("/stream/segment-4.ts", get(move || async move {
                    if good { segment() } else { b"<!doctype html>".to_vec() }
                }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = Client::builder().no_proxy().build().unwrap();
            assert!(ping(&client, &base, None).await.is_ok());
            let sample = video(&client, &format!("{base}/stream/live.m3u8"), 4).await;
            assert_eq!(sample.is_ok(), good);
            server.abort();
        }
    }
}
