//! Sliding in-memory HLS. Only IDR boundaries become segments. Completed
//! segments are immutable so readers cannot observe partial files or interleave
//! with a seek. Keep three extra segments for clients that just read the old list.

use std::{
    collections::VecDeque,
    fmt::Write,
    sync::{Arc, RwLock, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::{Bytes, BytesMut};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{profile::number, transport::TICKS};

const KEEP: usize = 12;
const HISTORY: usize = KEEP + 3;
const MAX_SEGMENT: usize = 8 * 1024 * 1024;
const MAX_HISTORY: usize = 40 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) struct Hls(Arc<RwLock<Ring>>);

struct Segment {
    index: u64,
    epoch: u64,
    shape: (u32,u32),
    seconds: f64,
    date: String,
    updated: Instant,
    updated_ms: u64,
    data: Bytes,
}

struct Ring {
    entries: VecDeque<Segment>,
    total: usize,
    next: u64,
    epoch: u64,
    served: AtomicBool,
    tunnel_offset: Option<f64>,
    #[cfg(all(test,target_os="linux"))]
    single_gop: bool,
    #[cfg(all(test,target_os="linux"))]
    wait_trial: Option<tokio::sync::watch::Sender<()>>,
}

fn epoch() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(HISTORY + 1),
            total: 0,
            next: epoch().as_micros() as u64,
            epoch: 0,
            served: AtomicBool::new(false),
            tunnel_offset: None,
            #[cfg(all(test,target_os="linux"))]
            single_gop: false,
            #[cfg(all(test,target_os="linux"))]
            wait_trial:None,
        }
    }
}

impl Ring {
    fn add(&mut self, data: Bytes, seconds: f64, start_ms: i128, shape:(u32,u32), changed:bool) {
        if changed {
            if self.served.load(Ordering::Relaxed) {
                // Keep all outstanding URLs valid. Existing readers need an
                // explicit decoder boundary in the same live playlist.
                self.epoch+=1;
            }else{
                // Calibration may have changed the profile before anyone
                // requested a manifest. Never start a new viewer on that
                // provisional cadence, even with an older live_start_index.
                self.entries.clear();
                self.total=0;
            }
        }
        let date = OffsetDateTime::from_unix_timestamp_nanos(start_ms * 1_000_000)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
            .format(&Rfc3339).unwrap_or_default();
        self.total += data.len();
        self.entries.push_back(Segment {
            index: self.next,
            epoch:self.epoch, shape,
            seconds,
            date,
            updated: Instant::now(),
            updated_ms: epoch().as_millis() as u64,
            data,
        });
        self.next += 1;
        while self.entries.len() > HISTORY || self.total > MAX_HISTORY {
            if let Some(old) = self.entries.pop_front() {
                self.total = self.total.saturating_sub(old.data.len());
            } else {
                break;
            }
        }
        #[cfg(all(test,target_os="linux"))]
        if let Some(tx)=&self.wait_trial {let _=tx.send(());}
    }

    fn playlist(&self, preview: bool) -> Option<String> {
        let (limit, offset) = if preview {
            (KEEP, 2.0)
        } else if let Some(offset) = self.tunnel_offset {
            (KEEP, offset)
        } else {
            (4, 1.5)
        };
        let start = self.entries.len().saturating_sub(limit);
        let seq = self.entries.get(start)?.index;
        self.served.store(true,Ordering::Relaxed);
        let mut epoch=self.entries[start].epoch;
        let segments = self.entries.iter().skip(start);
        let target = segments.clone().map(|s| s.seconds.round() as u64).max()?.max(1);
        let mut body = format!(
            "#EXTM3U\n#EXT-X-START:TIME-OFFSET=-{offset},PRECISE=YES\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:{seq}\n#EXT-X-INDEPENDENT-SEGMENTS\n"
        );
        if self.epoch!=0 {
            let _=writeln!(body,"#EXT-X-DISCONTINUITY-SEQUENCE:{epoch}");
        }
        for segment in segments {
            if segment.epoch!=epoch {
                body.push_str("#EXT-X-DISCONTINUITY\n");
                epoch=segment.epoch;
            }
            let _ = writeln!(body,
                "#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:{:.6},\nsegment-{}.ts",
                segment.date, segment.seconds, segment.index
            );
        }
        Some(body)
    }

    fn segment(&self, name: &str) -> Option<Bytes> {
        let number = name.strip_prefix("segment-")?.strip_suffix(".ts")?;
        if number.is_empty() || number.len() > 20 || !number.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let index = number.parse::<u64>().ok()?;
        self.entries.iter().find(|s| s.index == index).map(|s| s.data.clone())
    }
}

pub(super) struct Segmenter {
    hls: Hls,
    buffer: BytesMut,
    first: Option<i64>,
    last_key: usize,
    origin_ms: Option<i128>,
    format: Option<((u32,u32),Bytes)>,
    boundary: bool,
}

impl Segmenter {
    pub fn new(hls: Hls) -> Self {
        Self { hls, buffer: BytesMut::new(), first: None, last_key: 0, origin_ms: None,
            format:None,boundary:false }
    }

    pub fn last_gop(&self) -> Option<Bytes> {
        self.first.map(|_| Bytes::copy_from_slice(&self.buffer[self.last_key..]))
    }

    #[cfg(test)]
    fn feed(&mut self, pts:i64, key:bool, bytes:&[u8])->bool {
        self.push(pts,key.then_some(((0,0),Bytes::new())),bytes)
    }

    pub fn push(&mut self, pts:i64, idr:Option<((u32,u32),Bytes)>, bytes:&[u8]) -> bool {
        let mut published = false;
        if let Some(format)=idr {
            let changed=self.format.as_ref().is_some_and(|last|*last!=format);
            let origin = *self.origin_ms.get_or_insert_with(|| epoch().as_millis() as i128 - i128::from(pts / 90));
            // A regular pair of 500 ms GOPs still gives a 1 s segment.
            // At a seek or a queue cut the previous GOP can be shorter.
            // Waiting for 750 ms there would join e.g. 700 + 500 ms and
            // consume an extra 200 ms of a tunnel viewer's playout budget.
            let threshold=TICKS/2;
            #[cfg(all(test,target_os="linux"))]
            let threshold=if self.hls.0.read().unwrap().single_gop {TICKS/4}else{threshold};
            if let Some(start) = self.first
                && (pts - start > threshold || changed && pts>start)
            {
                let data = self.buffer.split().freeze();
                let seconds = (pts - start) as f64 / TICKS as f64;
                let date = origin + i128::from(start / 90);
                let shape=self.format.as_ref().expect("segment started at an IDR").0;
                self.hls.0.write().unwrap_or_else(|e| e.into_inner()).add(data, seconds, date,shape,self.boundary);
                self.boundary=false;
                self.first = None;
                published = true;
            }
            self.format=Some(format);
            self.boundary|=changed;
            self.first.get_or_insert(pts);
            self.last_key = self.buffer.len();
        }
        if self.first.is_some() {
            if self.buffer.len() + bytes.len() <= MAX_SEGMENT {
                self.buffer.extend_from_slice(bytes);
            } else {
                // Refuse to retain an unbounded GOP from an unhealthy encoder.
                // Resume only from the next independent random access point.
                self.buffer = BytesMut::new();
                self.first = None;
            }
        }
        published
    }
}

#[derive(Default)]
pub(super) struct Health {
    pub shape:(u32,u32),
    pub count: usize,
    pub latest: String,
    pub updated: u64,
    pub age: Option<f64>,
    pub ratio: f64,
}

impl Health {
    pub fn ready(&self) -> bool {
        self.count > 0 && self.age.is_some_and(|age| age < 4.0)
    }
}

impl Hls {
    #[cfg(all(test,target_os="linux"))]
    pub(super) fn trial_align(&self) {
        self.0.write().unwrap().wait_trial=Some(tokio::sync::watch::channel(()).0);
    }

    #[cfg(all(test,target_os="linux"))]
    fn near_boundary(&self)->Option<(Duration,tokio::sync::watch::Receiver<()>)> {
        let ring=self.0.read().ok()?;
        let tx=ring.wait_trial.as_ref()?;
        ring.tunnel_offset?;
        let last=ring.entries.back()?;
        let remaining=last.seconds-last.updated.elapsed().as_secs_f64();
        if last.seconds<0.7 || !(-0.02..=0.2).contains(&remaining){return None;}
        Some((Duration::from_secs_f64(remaining+0.04),tx.subscribe()))
    }
    // Benchmark an alternate segment boundary in isolated test builds
    // before changing latency or request rates for real tunnel viewers.
    #[cfg(all(test,target_os="linux"))]
    pub(super) fn trial_single_gop(&self) {
        self.0.write().unwrap().single_gop=true;
    }

    pub fn configure(&self, config: &Value) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).tunnel_offset =
            (config["outputMode"] == "tunnel")
                .then(|| number(&config["tunnelStartOffset"], 2.0).clamp(0.5, 6.0));
    }

    pub fn health(&self) -> Health {
        let ring = self.0.read().unwrap_or_else(|e| e.into_inner());
        let Some(last) = ring.entries.back() else { return Health::default(); };
        let mut recent = ring.entries.iter().rev().take(6);
        let first = recent.next_back().unwrap_or(last);
        let real = last.updated.duration_since(first.updated).as_secs_f64();
        let ratio = if real > 0.1 { recent.map(|s| s.seconds).sum::<f64>() / real } else { 1.0 };
        Health {
            shape:last.shape,
            count: ring.entries.len().min(KEEP),
            latest: format!("segment-{}.ts", last.index),
            updated: last.updated_ms,
            age: Some(last.updated.elapsed().as_secs_f64()),
            ratio,
        }
    }

    pub fn routes(&self) -> Router {
        Router::new()
            .route("/stream/ping", get(|| async { ([("cache-control", "no-store")], "vrcast") }))
            .route("/stream/{name}", get(serve))
            .with_state(self.clone())
    }
}

async fn serve(State(hls): State<Hls>, Path(name): Path<String>) -> Response {
    // Controlled experiment: the client can otherwise miss the next
    // segment by a few ms and defer its next reload by an entire segment.
    #[cfg(all(test,target_os="linux"))]
    if name=="live.m3u8" && let Some((limit,mut next))=hls.near_boundary() {
        let _=tokio::time::timeout(limit,next.changed()).await;
    }
    let ring = hls.0.read().unwrap_or_else(|e| e.into_inner());
    let result = match name.as_str() {
        "live.m3u8" | "preview.m3u8" => ring.playlist(name.starts_with("preview"))
            .map(|body| ("application/vnd.apple.mpegurl", Body::from(body))),
        _ => ring.segment(&name).map(|data| ("video/mp2t", Body::from(data))),
    };
    let Some((content_type, body)) = result else {
        return (StatusCode::NOT_FOUND, [("cache-control", "no-store")], "Поток ещё запускается.").into_response();
    };
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate".parse().unwrap());
    for name in ["cdn-cache-control", "cloudflare-cdn-cache-control", "surrogate-control"] {
        headers.insert(name, "no-store".parse().unwrap());
    }
    headers.insert(header::PRAGMA, "no-cache".parse().unwrap());
    headers.insert(header::EXPIRES, "0".parse().unwrap());
    if ring.tunnel_offset.is_some() {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unadvertised_calibration_frames_never_enter_a_new_viewers_playlist() {
        let hls=Hls::default();
        let mut mux=Segmenter::new(hls.clone());
        let old=Some(((1080,60),Bytes::from_static(b"high")));
        let actual=Some(((720,30),Bytes::from_static(b"small")));
        mux.push(0,old.clone(),&[1]);
        mux.push(TICKS,old,&[2]);
        let cut=TICKS+TICKS/4;
        // Even a truncated GOP must end the previous decoder configuration.
        assert!(mux.push(cut,actual.clone(),&[3]));
        assert_eq!(hls.health().shape,(1080,60));
        mux.push(cut+TICKS,actual,&[4]);
        assert_eq!(hls.health().shape,(720,30));
        let ring=hls.0.read().unwrap();
        assert_eq!(ring.entries.len(),1);
        assert_eq!(ring.entries[0].data.as_ref(),&[3]);
        assert!(!ring.playlist(false).unwrap().contains("DISCONTINUITY"));
    }

    #[test]
    fn announced_decoder_change_is_signalled_once_and_inflight_segments_still_work() {
        let hls=Hls::default();
        let mut mux=Segmenter::new(hls.clone());
        // An encoder may change parameter sets without changing dimensions.
        let first=Some(((720,60),Bytes::from_static(b"first")));
        let second=Some(((720,60),Bytes::from_static(b"other")));
        mux.push(0,first.clone(),&[1]);
        mux.push(TICKS,first,&[2]);
        let initial=hls.0.read().unwrap().playlist(false).unwrap();
        let old=initial.lines().last().unwrap();
        let cut=TICKS+TICKS/3;
        mux.push(cut,second.clone(),&[3]);
        mux.push(cut+TICKS,second.clone(),&[4]);
        {
            let ring=hls.0.read().unwrap();
            let playlist=ring.playlist(false).unwrap();
            assert!(playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n"));
            assert_eq!(playlist.matches("#EXT-X-DISCONTINUITY\n").count(),1);
            assert_eq!(ring.entries[1].data.as_ref(),&[2]);
            assert_eq!(ring.entries[2].data.as_ref(),&[3]);
        }
        for i in 2..8 {mux.push(cut+i*TICKS,second.clone(),&[5]);}
        let ring=hls.0.read().unwrap();
        let live=ring.playlist(false).unwrap();
        assert!(live.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"));
        assert!(!live.contains("#EXT-X-DISCONTINUITY\n"));
        assert_eq!(ring.segment(old).unwrap().as_ref(),&[1]);
    }

    #[test]
    fn a_cut_between_gop_boundaries_cannot_extend_the_next_segment() {
        for fps in [30,60] {
            let step=TICKS/fps;
            for cut in 1..fps {
                let hls=Hls::default();
                let mut mux=Segmenter::new(hls.clone());
                mux.feed(0,true,&[0]);
                mux.feed(TICKS/2,true,&[1]);
                let split=TICKS/2+cut*step;
                if cut>fps/2 { mux.feed(TICKS,true,&[2]); }
                for i in 0..5 { mux.feed(split+i*TICKS/2,true,&[3+i as u8]); }
                let ring=hls.0.read().unwrap();
                assert!(ring.entries.iter().all(|s|s.seconds>0.5 && s.seconds<=1.));
                assert!(ring.playlist(false).unwrap().contains("#EXT-X-TARGETDURATION:1"));
            }
        }
    }

    #[test]
    fn playlists_roll_without_losing_inflight_requests() {
        let hls = Hls::default();
        let mut mux = Segmenter::new(hls.clone());
        assert!(!mux.feed(0, false, &[0x11]));
        assert!(mux.last_gop().is_none());
        for i in 0..=32 {
            mux.feed(i * TICKS / 2, true, &[i as u8]);
        }
        let h = hls.health();
        assert!(h.ready());
        assert_eq!(h.count, KEEP);
        let first = hls.0.read().unwrap().next - 16;
        {
            let ring = hls.0.read().unwrap();
            assert!(ring.segment(&format!("segment-{first}.ts")).is_none());
            assert_eq!(ring.segment(&format!("segment-{}.ts", first + 1)).unwrap().as_ref(), &[2, 3]);
            let p = ring.playlist(false).unwrap();
            assert_eq!(p.matches("#EXTINF").count(), 4);
            assert!(p.contains(&format!("MEDIA-SEQUENCE:{}", first + 12)));
            assert!(!p.contains("ENDLIST"));
            assert!(p.contains("TIME-OFFSET=-1.5"));
            assert!(ring.segment("../private").is_none());
            assert!(ring.segment("segment-+9.ts").is_none());
            assert!(ring.segment("segment-1.ts.tmp").is_none());
            assert_eq!(ring.playlist(true).unwrap().matches("#EXTINF").count(), KEEP);
        }
        hls.configure(&json!({"outputMode":"tunnel","tunnelStartOffset":2.75}));
        let playlist = hls.0.read().unwrap().playlist(false).unwrap();
        assert!(playlist.contains("TIME-OFFSET=-2.75"));
        assert_eq!(playlist.matches("#EXT-X-PROGRAM-DATE-TIME").count(), KEEP);
        assert!(playlist.contains(&format!("MEDIA-SEQUENCE:{}", first + 4)));
        assert_eq!(mux.last_gop().unwrap().as_ref(), &[32]);
    }
}
