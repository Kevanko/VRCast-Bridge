//! Disposable loopback edge with paced HTTP bodies and deterministic jitter.
//! No public tunnel, credentials, DNS, interface changes or live media needed.

use std::{collections::BTreeMap, convert::Infallible, hash::{DefaultHasher, Hasher}};
use std::sync::atomic::AtomicU64;

use axum::{
    Router,
    body::Body,
    extract::{Path as Route, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::stream;
use tokio::time::sleep_until;

use super::*;

#[path = "rtcp_tests.rs"]
mod timing;
#[path = "format_tests.rs"]
pub(crate) mod formats;

const START: f64 = 2.5;
const PIECE: usize = 32768;
pub(super) const JITTER_PERIOD: u64 = 13;

#[derive(Clone)]
struct Shape {
    origin: String,
    client: reqwest::Client,
    kbps: u32,
    delay_ms: u64,
    requests: Arc<[AtomicU64;2]>,
}

fn index(name: &str) -> Option<u64> {
    name.strip_prefix("segment-")?.strip_suffix(".ts")?.parse().ok()
}

async fn forward(State(link):State<Shape>,Route(name):Route<String>,RawQuery(query):RawQuery,headers:HeaderMap) -> Response {
    let n = index(&name);
    let path=if name=="speedtest.bin" {
        let Some(ticket)=query.filter(|s|s.len()==32 && s.bytes().all(|c|c.is_ascii_hexdigit()))
            else{return StatusCode::NOT_FOUND.into_response();};
        format!("{name}?{ticket}")
    }else{
        if name != "live.m3u8" && n.is_none() { return StatusCode::NOT_FOUND.into_response(); }
        link.requests[usize::from(n.is_some())].fetch_add(1,Ordering::Relaxed);
        name
    };
    let Ok(result) = link.client.get(format!("{}/{}",link.origin,path)).send().await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if !result.status().is_success() { return result.status().into_response(); }
    let kind = result.headers().get(header::CONTENT_TYPE).cloned();
    let clock = result.headers().get("x-vrcast-clock-ms").cloned();
    let Ok(data) = result.bytes().await else { return StatusCode::BAD_GATEWAY.into_response(); };
    let jitter = match n.map(|v|v%JITTER_PERIOD) {
        Some(1) => 210, Some(7) => 120, Some(i) => i*3, None => 0,
    };
    sleep(Duration::from_millis(link.delay_ms+jitter)).await;
    let size = data.len();
    let start = Instant::now();
    let scale=match headers.get("x-fixture-pace").and_then(|v|v.to_str().ok()) {
        Some("2")=>2.,Some("3")=>3.,_=>1.,
    };
    let paced = stream::unfold((data,0_usize),move |(bytes,at)| async move {
        if at >= bytes.len() { return None; }
        let end = (at+PIECE).min(bytes.len());
        let delta = Duration::from_secs_f64(end as f64 * 8. * scale / (1000.*f64::from(link.kbps)));
        sleep_until((start+delta).into()).await;
        Some((Ok::<_,Infallible>(bytes.slice(at..end)),(bytes,end)))
    });
    let mut response = Response::new(Body::from_stream(paced));
    if let Some(value) = clock && std::env::var("VRCAST_WATCH_CLOCK").as_deref()!=Ok("0") {
        response.headers_mut().insert("x-vrcast-clock-ms",value);
    }
    if let Some(kind) = kind { response.headers_mut().insert(header::CONTENT_TYPE,kind); }
    response.headers_mut().insert(header::CONTENT_LENGTH,size.into());
    response
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(8)).build()?)
}

pub(super) struct Edge {
    base: String,
    kbps:u32,
    offset:f64,
    requests:Arc<[AtomicU64;2]>,
    _task: AbortOnDropHandle<()>,
}

impl Edge {
    pub(super) fn playlist(&self) -> String { format!("{}/live.m3u8",self.base) }

    pub(super) fn requests(&self) -> [u64;2] {
        std::array::from_fn(|i|self.requests[i].load(Ordering::Relaxed))
    }

    pub(super) async fn new(origin:&str,kbps:u32,delay_ms:u64) -> Result<Self> {
        Self::with_routes(origin,kbps,delay_ms,Router::new()).await
    }

    pub(super) async fn with_routes(origin:&str,kbps:u32,delay_ms:u64,extra:Router) -> Result<Self> {
        ensure!(origin.starts_with("http://127.0.0.1:") && kbps > 0);
        let requests=Arc::new([AtomicU64::new(0),AtomicU64::new(0)]);
        let shape = Shape { origin:origin.to_owned(),client:client()?,kbps,delay_ms,requests:requests.clone() };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/stream",listener.local_addr()?);
        let router = Router::new().route("/stream/{name}",get(forward)).with_state(shape).merge(extra);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener,router).await;
        });
        Ok(Self { base, kbps, offset:START, requests, _task:AbortOnDropHandle::new(task) })
    }

    async fn receive(self, duration:u64, capture:bool, bursts:bool) -> Result<Playback> {
        let start = Instant::now();
        let http = client()?;
        let mut read = Playback{offset:self.offset,..Playback::default()};
        let expected=format!("TIME-OFFSET=-{},",self.offset);
        while start.elapsed().as_secs() < duration {
            let playlist = http.get(format!("{}/live.m3u8",self.base)).send().await?.error_for_status()?.text().await?;
            ensure!(playlist.contains(&expected) && playlist.contains("#EXT-X-INDEPENDENT-SEGMENTS"));
            ensure!(!playlist.contains("ENDLIST") && !playlist.contains("DISCONTINUITY"));
            let mut first = None;
            let mut length = None;
            let mut available = Vec::new();
            for line in playlist.lines() {
                if let Some(value) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
                    first = Some(chrono::DateTime::parse_from_rfc3339(value)?.timestamp_millis());
                } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                    length = Some(value.trim_end_matches(',').parse::<f64>()?);
                } else if let Some(i) = index(line) {
                    available.push((line,i,first.take().context("missing PDT")?,length.take().context("missing duration")?));
                }
            }
            ensure!(!available.is_empty() && available.len() <= 12, "invalid tunnel window");
            let mut fetched = false;
            let newest = available.last().unwrap().1;
            for (name,i,pdt,len) in available {
                if read.hls.last.map_or(i < newest,|last|i <= last) { continue; }
                let pace=match (bursts,read.hls.segments) {
                    (true,3)=>2_u32,(true,8)=>3,_=>1,
                };
                let before=Instant::now();
                let data = http.get(format!("{}/{}",self.base,name)).header("x-fixture-pace",pace)
                    .send().await?.error_for_status()?.bytes().await?;
                if pace>1 {
                    let expected=data.len() as f64*8.*f64::from(pace)/(1000.*f64::from(self.kbps));
                    let elapsed=before.elapsed().as_secs_f64();
                    ensure!(elapsed>=expected*0.98 && expected>0.1,"requested pressure missing");
                    read.bursts.push((i,pace,elapsed));
                }
                let now = chrono::Utc::now().timestamp_millis();
                let ready = (now - pdt) as f64 / 1000. - len;
                read.longest=read.longest.max(len);
                if ready+len>self.offset {
                    println!("EDGE_LATE rate={} len_s={len:.3} bytes={} read_ms={} age_ms={:.1}",
                        self.kbps,data.len(),before.elapsed().as_millis(),(ready+len)*1000.);
                }
                read.hls.segment(&data,i)?;
                if read.hls.segments > 2 {
                    read.hls.ages.push(ready);
                    let mut digest = DefaultHasher::new();
                    digest.write(&data);
                    read.received.insert(i,(ready+len,digest.finish()));
                }
                if capture {
                    ensure!(read.raw.len()+data.len() < 24*1024*1024, "capture exceeded synthetic fixture size");
                    read.raw.extend_from_slice(&data);
                }
                fetched = true;
            }
            if !fetched { sleep(Duration::from_millis(95)).await; }
        }
        Ok(read)
    }
}

#[derive(Default)]
struct Playback {
    offset:f64,
    hls: Observer,
    received: BTreeMap<u64,(f64,u64)>,
    raw: Vec<u8>,
    bursts:Vec<(u64,u32,f64)>,
    longest:f64,
}

impl Playback {
    fn recovery(&self,reference:&Self) -> Result<()> {
        ensure!(self.bursts.len()==2,"missing simulated link pressure");
        let mut common=0;
        for (i,(_,hash)) in &self.received {
            if let Some((_,other))=reference.received.get(i) {
                ensure!(hash==other,"different segment data after link pressure");
                common+=1;
            }
        }
        ensure!(common>=8,"not enough shared segments across link speeds");
        for &(i,scale,time) in &self.bursts {
            let peak=self.received.get(&i).context("missing delayed segment")?.0;
            let (n,(recovered,_))=self.received.range(i+1..=i+3).find(|(_,v)|v.0<1.9)
                .context("no return to common playout headroom within three segments")?;
            println!("BUFFER scale={scale}x transfer_ms={:.1} margin_ms={:.1} restored_after_segments={} restored_margin_ms={:.1} identical={common}",
                time*1000.,(START-peak)*1000.,n-i,(START-recovered)*1000.);
        }
        Ok(())
    }

    fn verify(&self, label:&str, fps:u32, duration:u64) -> Result<()> {
        self.hls.detail(label);
        self.hls.cadence(label,fps)?;
        let ages = &self.hls.ages;
        ensure!(ages.len() >= (duration as usize * 7 / 10).saturating_sub(2), "too few completed segments");
        let k = ages.len().min(6);
        let growth = percentile(&ages[ages.len()-k..],0.5) - percentile(&ages[..k],0.5);
        let missed = self.received.values().filter(|(age,_)| *age > self.offset).count();
        let latest = self.received.values().map(|(age,_)|*age).fold(0.,f64::max);
        println!("EDGE {label} age_median_ms={:.1} age_peak_ms={:.1} age_growth_ms={:.1} min_playout_margin_ms={:.1} over_offset={missed} longest_segment_s={:.3}",
            percentile(ages,0.5)*1000.,percentile(ages,1.)*1000.,growth*1000.,(self.offset-latest)*1000.,self.longest);
        ensure!(self.longest<=1.,"overlong HLS segment");
        ensure!(missed == 0 && growth < 0.6, "delayed segments {missed}, age growth {growth:.3}s");
        Ok(())
    }
}

async fn timed_fixture(tools:&Tools,file:&Path) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    // A white patch and a short 617 Hz signal start at the same instant.
    // Motion on the other half prevents an unrealistically cheap video.
    // Floating point mod(2.3,1) can be slightly below .3. Use integer
    // sample and picture indices so the source flash is never a frame late.
    let video = "testsrc2=size=854x480:rate=30:duration=6,drawbox=x=0:y=0:w=iw/2:h=ih:color=black:t=fill,\
        drawbox=x=0:y=0:w=iw/2:h=ih:color=white:t=fill:enable='between(mod(n,30),9,13)'";
    let audio = "aevalsrc='0.22*sin(2*PI*617*t)*between(mod(n,48000),14400,21119)':s=48000:d=6";
    let video=with_counter(video);
    cmd.args(["-hide_banner","-loglevel","error","-f","lavfi","-i",&video,"-f","lavfi","-i",audio,
        "-c:v","libx264","-preset","ultrafast","-threads","2","-c:a","aac","-ac","2","-movflags","+faststart","-y"]).arg(file);
    let output = ffmpeg::collect(cmd,None,20).await?;
    ensure!(output.status.success(),"fixture: {}",String::from_utf8_lossy(&output.stderr));
    Ok(())
}

fn detectors(cmd: &mut tokio::process::Command) {
    // Measure both tracks on the original presentation clock, before CFR
    // resampling, zero-filling or zipping two independent raw byte streams.
    cmd.args(["-map","0:v:0","-map","0:a:0","-vf",
        "crop=32:32:iw/4:ih/2,blackdetect=d=0.1:pix_th=0.6,metadata=mode=print:key=lavfi.black_end",
        "-af","silencedetect=n=0.03:d=0.1,ametadata=mode=print:key=lavfi.silence_end","-f","null","-"]);
}

pub(super) fn markers(log:&[u8]) -> (Vec<f64>,Vec<f64>) {
    let log = String::from_utf8_lossy(log);
    let parse = |key:&str|log.lines().filter_map(|line|line.split_once(key)?.1
        .split_ascii_whitespace().next()?.parse::<f64>().ok()).collect::<Vec<_>>();
    (parse("lavfi.black_end="),parse("lavfi.silence_end="))
}

fn inspect(label:&str,log:&[u8],baseline:bool) -> Result<()> {
    let (flashes,tones) = markers(log);
    println!("MARKERS {label} flashes_s={flashes:.3?} tones_s={tones:.3?}");
    let mut offsets = Vec::new();
    for t in tones.iter().filter(|t|**t>0.15) {
        let nearest = flashes.iter().min_by(|a,b|(**a-t).abs().total_cmp(&(**b-t).abs()))
            .context("missing decoded picture markers")?;
        offsets.push((t-nearest)*1000.);
    }
    if baseline {
        ensure!(offsets.len() == 6 && offsets.iter().all(|v|v.abs()<3.),"misaligned A/V source: {offsets:.1?}");
        return Ok(());
    }
    check_offsets(label,&offsets)
}

async fn inspect_copy(tools:&Tools,label:&str,ts:&[u8],baseline:bool) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-loglevel","info","-nostats","-threads","1","-i","pipe:0"]);
    detectors(&mut cmd);
    let result = ffmpeg::collect(cmd,Some(ts),15).await?;
    ensure!(result.status.success(),"marker decoder failed: {label}");
    inspect(label,&result.stderr,baseline)
}

async fn rtsp_capture(tools:Tools, url:String) -> Result<(Vec<u8>,Vec<u8>)> {
    let mut cmd = tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-loglevel","info","-nostats","-threads","1","-rtsp_transport","tcp",
        "-probesize","300000","-analyzeduration","300000","-i",&url,
        "-t","13","-map","0:v:0","-map","0:a:0","-c","copy","-f","mpegts","pipe:1","-t","13"]);
    detectors(&mut cmd);
    let output = ffmpeg::collect(cmd,None,25).await?;
    ensure!(output.status.success() && !output.stdout.is_empty(),"RTSP capture failed");
    Ok((output.stdout,output.stderr))
}

fn onsets(values:impl Iterator<Item=bool>, rate:f64) -> Vec<f64> {
    let mut edges = Vec::new();
    let mut previous = false;
    for (i,on) in values.enumerate() {
        let t = i as f64 / rate;
        if on && !previous && edges.last().is_none_or(|last|t-last > 0.3) { edges.push(t); }
        previous = on;
    }
    edges
}

async fn decoded(tools:&Tools,label:&str,ts:&[u8]) -> Result<()> {
    // Both output streams must use the same demuxer. Mapping video and
    // audio separately can remove a different leading offset from each
    // track, especially when an RTSP viewer joins in the middle of a GOP.
    let mut cmd = tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-loglevel","quiet","-nostats","-threads","1",
        "-copyts","-start_at_zero","-f","mpegts","-i","pipe:0",
        "-map","0:v:0","-an","-vf","crop=32:32:iw/4:ih/2,scale=8:8,fps=30:start_time=0,format=gray",
        "-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1",
        "-map","0:a:0","-vn","-af","aresample=48000:async=1:first_pts=0",
        "-ac","1","-ar","48000","-f","s16le","pipe:2"]);
    let output = ffmpeg::collect(cmd,Some(ts),15).await?;
    ensure!(output.status.success() && output.stdout.len()%64==0 && output.stderr.len()%2==0,"A/V decoding failed");
    let flashes = onsets(output.stdout.chunks_exact(64).map(|p|p[32]>190),30.);
    let tones = onsets(output.stderr.chunks_exact(480).map(|s|s.chunks_exact(2)
        .any(|v|i16::from_le_bytes([v[0],v[1]]).unsigned_abs()>1200)),200.);
    let end = (output.stdout.len() as f64/64./30.).min(output.stderr.len() as f64/2./48000.);
    let mut differences = Vec::new();
    for tone in tones.iter().copied().filter(|v|*v>0.25 && *v < end-0.1) {
        let nearest = flashes.iter().min_by(|a,b|(**a-tone).abs().total_cmp(&(**b-tone).abs()))
            .context("no decoded flashes")?;
        differences.push((tone-nearest)*1000.);
    }
    check_offsets(label,&differences)
}

pub(super) fn check_offsets(label:&str,differences:&[f64]) -> Result<()> {
    ensure!(differences.len() >= 8, "too few markers in {label}: {differences:.2?}");
    let early = percentile(&differences[..4],0.5);
    let late = percentile(&differences[differences.len()-4..],0.5);
    let peak = differences.iter().map(|d| d.abs()).fold(0.,f64::max);
    println!("SYNC {label} marks={} early_ms={early:.1} late_ms={late:.1} abs_peak_ms={peak:.1} first_offsets_ms={:.1?}",
        differences.len(),&differences[..differences.len().min(28)]);
    ensure!(peak < 80. && (late-early).abs() < 60., "decoded audio/video mismatch in {label}");
    Ok(())
}

pub(in super::super) async fn sync_check() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let file = dir.path().join("markers.mp4");
    timed_fixture(&tools,&file).await?;
    inspect_copy(&tools,"fixture",&fs::read(&file)?,true).await?;
    let media = json!({"combinedUrl":file,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6.});
    let mut sandbox = Sandbox::start(&tools,480,30).await?;
    sandbox.config["outputMode"] = json!("tunnel");
    sandbox.config["tunnelStartOffset"] = json!(START);
    sandbox.config["tunnelBudgetKbps"] = json!(2200);
    let engine = &sandbox.engine;
    engine.configure(sandbox.config.clone()).await?;
    let edge = Edge::new(&sandbox.base,2900,60).await?;
    let hls = AbortOnDropHandle::new(tokio::spawn(edge.receive(14,true,false)));
    let burst = Edge::new(&sandbox.base,5900,25).await?;
    let burst = AbortOnDropHandle::new(tokio::spawn(burst.receive(14,true,true)));
    let (observed,receiver) = timing::start(&sandbox.rtsp,engine.subscribe_transport()).await?;
    let rtsp = AbortOnDropHandle::new(tokio::spawn(rtsp_capture(tools.clone(),observed)));
    sleep(Duration::from_millis(650)).await;
    engine.play("mark-1".into(),media.clone(),0.).await?;
    engine.queue_next("mark-2".into(),media.clone()).await?;
    wait_for(engine,"marker transition",9,|v| v["currentId"] == "mark-2" && v["playback"]["busy"] == false).await?;
    engine.queue_next("mark-3".into(),media).await?;
    sandbox.config["playbackSpeed"] = json!(1.25);
    engine.configure(sandbox.config.clone()).await?;
    let (hls,rtsp,burst) = tokio::try_join!(hls,rtsp,burst)?;
    let (hls,(rtsp,live),burst) = (hls?,rtsp?,burst?);
    let timing = timeout(Duration::from_secs(3),receiver).await.context("RTCP observer timeout")?
        .context("RTCP observer task")?.and_then(|observation|observation.check());
    sandbox.close().await?;
    hls.verify("sync_hls",30,14)?;
    burst.verify("burst_hls",30,14)?;
    burst.recovery(&hls)?;
    inspect_copy(&tools,"burst_hls_pts",&burst.raw,false).await?;
    let session = inspect("rtsp_live",&live,false);
    let (hls_pts,remux_pts) = tokio::join!(inspect_copy(&tools,"hls_pts",&hls.raw,false),
        inspect_copy(&tools,"rtsp_copy_pts",&rtsp,false));
    let (a,b) = tokio::join!(decoded(&tools,"paced_hls",&hls.raw),decoded(&tools,"rtsp_tcp",&rtsp));
    session?;
    hls_pts?;
    remux_pts?;
    timing?;
    a?;
    b?;
    Ok(())
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Channel { Preset, Single, Paired, Measured }

async fn two_edges(tools:&Tools,media:&Value,height:u32,fps:u32,duration:u64,trial:Channel) -> Result<()> {
    let tag = format!("{height}p{fps}{}",match trial {
        Channel::Preset=>"",Channel::Single=>"_single",Channel::Paired=>"_paired",Channel::Measured=>"_auto"});
    let probe=if trial==Channel::Measured {Some(crate::delivery::TunnelProbe::new()?)}else{None};
    let extra=probe.as_ref().map(|p|p.routes()).unwrap_or_default();
    let mut sandbox = Sandbox::with_routes(tools,height,fps,extra).await?;
    let requested = profile::Profile::from_settings(&sandbox.config,profile::Encoder::Cpu,profile::Limits::default());
    let rate = requested.bitrate;
    sandbox.config["outputMode"] = json!("tunnel");
    let engine = &sandbox.engine;
    if trial==Channel::Single { engine.state.hls.trial_single_gop(); }
    // Both sides of the comparison get the same constrained channel.
    // Request round trips can dominate small chunks on a slow last mile.
    let (slow,slow_ms) = if trial!=Channel::Preset { ((rate+300)*5/4,120) } else { ((rate+300)*8/5,65) };
    let fast = (rate+300)*13/5;
    let mut a = Edge::new(&sandbox.base,fast,25).await?;
    let mut b = Edge::new(&sandbox.base,slow,slow_ms).await?;
    // The full-preset runs intentionally pin quality. The calibrated run
    // downloads real one-use speed blocks via the slower shaped channel.
    let (budget,offset)=if let Some(probe)=probe {
        let (large,small,ttfb,budget,offset)=probe.measure(b.base.trim_end_matches("/stream")).await?;
        println!("CAPACITY {tag} actual={slow} large={large} short={small} ttfb_ms={ttfb} budget={budget} offset={offset}");
        ensure!(large.abs_diff(slow)<slow/10 && small<slow*5/4,"speed probes exceeded the shaped channel");
        (budget,offset)
    }else{(rate.max(4500),START)};
    a.offset=offset;
    b.offset=offset;
    sandbox.config["tunnelBudgetKbps"] = json!(budget);
    sandbox.config["tunnelStartOffset"] = json!(offset);
    engine.configure(sandbox.config.clone()).await?;
    let output=profile::Profile::from_settings(&sandbox.config,profile::Encoder::Cpu,profile::Limits::default());
    if trial!=Channel::Measured {
        ensure!((output.height,output.fps,output.bitrate)==(height,fps,rate),"preset reduced under test");
    }
    let (height,fps,rate)=(output.height,output.fps,output.bitrate);
    println!("OUTPUT {tag} {height}p{fps} video_kbps={rate}");
    if trial==Channel::Measured {
        // Connect at the very first ready indication, without a grace sleep.
        wait_for(engine,"calibrated HLS",8,|state|state["stream"]["ready"]==true).await?;
    }
    let mut events = engine.subscribe();
    let pressure = Pressure::new();
    let stop=Arc::new(AtomicBool::new(false));
    let decoded=if media["fps"]==60 {
        let link=Edge::new(&sandbox.base,slow,slow_ms).await?;
        Some(AbortOnDropHandle::new(tokio::spawn(resume::relay(
            tools.clone(),link,tag.clone(),stop.clone(),fps as usize,duration))))
    }else{None};
    let start = Instant::now();
    let a = AbortOnDropHandle::new(tokio::spawn(a.receive(duration,false,false)));
    let b = AbortOnDropHandle::new(tokio::spawn(b.receive(duration,false,false)));
    let arrivals = AbortOnDropHandle::new(tokio::spawn(observe_delivery(engine.subscribe_transport(),start,duration)));
    engine.play("cut-0".into(),media.clone(),0.).await?;
    engine.queue_next("cut-1".into(),media.clone()).await?;
    let mut cuts = 0;
    let mut edits = 0;
    while start.elapsed().as_secs() < duration + 2 {
        while let Ok(event) = events.try_recv() {
            match event {
                Event::Advanced(id) => {
                    cuts += 1;
                    ensure!(id == format!("cut-{cuts}"),"unexpected queue order");
                    engine.queue_next(format!("cut-{}",cuts+1),media.clone()).await?;
                }
                Event::Ended(_) => bail!("ended early"),
                Event::Failed(_,why) => bail!("source failed: {why}"),
                Event::Changed => {}
            }
        }
        let seconds = start.elapsed().as_secs_f64();
        if edits == 0 && seconds > 8.3 {
            engine.pause().await?;
            engine.seek(1.0).await?;
            edits += 1;
        } else if edits == 1 && seconds > 9.3 {
            engine.resume().await?;
            edits += 1;
        } else if edits == 2 && seconds > 13.5 {
            engine.seek(2.5).await?;
            edits += 1;
        } else if decoded.is_some() && edits==3 && seconds>20. {
            let revision=engine.status()["playback"]["revision"].as_u64().context("missing live item")?;
            engine.recover_video(revision).await?;
            edits+=1;
        }
        let status = engine.status();
        let profile = &status["performance"]["outputProfile"];
        ensure!(profile["fps"] == fps && profile["quality"] == format!("{height}p")
            && profile["bitrateKbps"] == rate, "unexpected profile {profile}");
        ensure!(status["performance"]["quality"]["freezes"] == 0, "source freeze");
        sleep(Duration::from_millis(100)).await;
    }
    drop(pressure);
    stop.store(true,Ordering::Release);
    let (a,b,arrivals) = tokio::try_join!(a,b,arrivals)?;
    let (a,b,[picture,sound]) = (a?,b?,arrivals?);
    let decoded=if let Some(viewer)=decoded{
        let q=&engine.status()["performance"]["quality"];
        ensure!(q["manualRestarts"]==1 && q["handoffApplied"].as_u64().unwrap_or_default()>0,
            "manual video replacement did not complete: {q}");
        viewer.await?
    }else{Ok(())};
    sandbox.close().await?;
    picture.describe(&tag,"video");
    sound.describe(&tag,"audio");
    let mut skew = Vec::new();
    let mut overruns = 0;
    for (number,(first,hash)) in &a.received {
        if let Some((second,other)) = b.received.get(number) {
            ensure!(hash == other, "two clients received different data for the same segment");
            skew.push((first-second).abs());
            if first.max(*second) > offset { overruns += 1; }
        }
    }
    let k = skew.len().min(6);
    let growth = percentile(&skew[skew.len()-k..],0.5) - percentile(&skew[..k],0.5);
    println!("TUNNEL {tag} video_kbps={rate} links_kbps={fast}/{slow} cuts={cuts} equal_segments={} arrival_delta_p99_ms={:.1} delta_growth_ms={:.1} late={overruns}",
        skew.len(),percentile(&skew,0.99)*1000.,growth*1000.);
    a.verify(&format!("{tag}_A"),fps,duration)?;
    b.verify(&format!("{tag}_B"),fps,duration)?;
    ensure!(cuts >= 3 && skew.len() >= (duration as usize * 7 / 10).saturating_sub(3));
    ensure!(growth < 0.6 && overruns == 0,"viewers fell behind the shared playout point");
    decoded
}

pub(in super::super) async fn all() -> Result<()> {
    let seconds = std::env::var("VRCAST_TUNNEL_SECONDS").ok()
        .and_then(|s|s.parse::<u64>().ok()).unwrap_or(35).clamp(30,1800);
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let clip = dir.path().join("pattern.mp4");
    let media=if std::env::var("VRCAST_FULL_DECODE").as_deref()==Ok("1"){
        resume::timed_clip(&tools,false,6).await?
    }else{
        synthesize(&tools,&clip).await?;
        json!({"combinedUrl":clip,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6.})
    };
    let mut failures = vec![];
    let compare=std::env::var("VRCAST_SEGMENT_TRIAL").as_deref()==Ok("1");
    let measure=std::env::var("VRCAST_MEASURED_LINK").as_deref()==Ok("1");
    let delay=if compare||measure{120}else{65};
    println!("TUNNEL synthetic HTTP only, seconds={seconds}, response_delay_ms=25/{delay} + jitter 0..210, auto={measure}");
    for height in [480,720,1080] {
        for fps in [30,60] {
            let mut pair=[Channel::Paired,Channel::Single];
            if fps==60{pair.reverse();}
            let trials:&[Channel]=if measure{&[Channel::Measured]}else if compare{&pair}else{&[Channel::Preset]};
            for &trial in trials {
                if let Err(error) = two_edges(&tools,&media,height,fps,seconds,trial).await {
                    println!("TUNNEL {height}p{fps} mode={trial:?} error={error:#}");
                    failures.push(format!("{height}p{fps} mode={trial:?}: {error}"));
                }
                sleep(Duration::from_millis(400)).await;
            }
        }
    }
    ensure!(failures.is_empty(),"{}",failures.join(" | "));
    Ok(())
}
