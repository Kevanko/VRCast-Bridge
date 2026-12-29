//! VM-only endurance fixture. Two independent FFprobe readers and a live HLS
//! reader observe the same public frames. Only synthetic video and loopback
//! addresses are used. The workload and diagnostics are part of the test binary.

use std::{
    collections::HashMap,
    fs,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::bail;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::broadcast,
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;

use super::*;

#[path = "tunnel_tests.rs"]
pub(super) mod tunnel;
#[path = "resume_tests.rs"]
pub(super) mod resume;

struct Pressure {
    end: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    tid: Option<u32>,
}

impl Pressure {
    fn new() -> Self {
        let end = Arc::new(AtomicBool::new(false));
        let done = end.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            // Periodic competing work. Keep it bounded to one logical core.
            let tid = fs::read_link("/proc/thread-self").ok()
                .and_then(|path| path.file_name()?.to_str()?.parse::<u32>().ok());
            let _ = sender.send(tid);
            let mut value = 9u64;
            while !done.load(Ordering::Relaxed) {
                let started = Instant::now();
                while started.elapsed() < Duration::from_millis(12) {
                    for _ in 0..4096 {
                        value = std::hint::black_box(value.rotate_left(7).wrapping_add(17));
                    }
                }
                thread::sleep(Duration::from_millis(18));
            }
        });
        Self { end, worker: Some(worker), tid: receiver.recv().ok().flatten() }
    }
}

impl Drop for Pressure {
    fn drop(&mut self) {
        self.end.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

#[derive(Default)]
struct Cost {
    at: Option<Instant>,
    ticks: HashMap<u32,u64>,
    elapsed: f64,
    busy: u64,
    load_tid: Option<u32>,
    load_start: Option<u64>,
    load_busy: u64,
    max_rss_kb: u64,
    max_children_kb: u64,
    max_media_processes: usize,
}

impl Cost {
    fn sample(&mut self) {
        if let Some(tid) = self.load_tid
            && let Ok(stat) = fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
            && let Some((_, fields)) = stat.rsplit_once(") ")
        {
            let ticks: u64 = fields.split_ascii_whitespace().skip(11).take(2)
                .filter_map(|s|s.parse::<u64>().ok()).sum();
            let first = *self.load_start.get_or_insert(ticks);
            self.load_busy = ticks.saturating_sub(first);
        }
        let mut ids = vec![std::process::id()];
        // Limit diagnostics to the test process and the encoder/server it owns.
        // FFprobe viewer processes are excluded from the broadcaster numbers.
        if let Ok(threads) = fs::read_dir("/proc/self/task") {
            for task in threads.flatten() {
                if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                    for id in children.split_ascii_whitespace().filter_map(|s| s.parse::<u32>().ok()) {
                        let name = fs::read_to_string(format!("/proc/{id}/comm")).unwrap_or_default();
                        if matches!(name.trim(), "mediamtx" | "ffmpeg" | "original-ffmpeg") && !ids.contains(&id) { ids.push(id); }
                    }
                }
            }
        }
        let mut children = 0;
        let mut previous = std::mem::take(&mut self.ticks);
        for id in &ids {
            let stat = fs::read_to_string(format!("/proc/{id}/stat")).unwrap_or_default();
            let Some((_, fields)) = stat.rsplit_once(") ") else { continue; };
            let ticks: u64 = fields.split_ascii_whitespace().skip(11).take(2).filter_map(|v| v.parse::<u64>().ok()).sum();
            if self.at.is_some() {
                self.busy += ticks.saturating_sub(previous.remove(id).unwrap_or_default());
            }
            self.ticks.insert(*id, ticks);
            let status = fs::read_to_string(format!("/proc/{id}/status")).unwrap_or_default();
            let rss = status.lines().find(|line| line.starts_with("VmRSS:"))
                .and_then(|s|s.split_ascii_whitespace().nth(1)).and_then(|n|n.parse::<u64>().ok()).unwrap_or_default();
            if *id == std::process::id() { self.max_rss_kb = self.max_rss_kb.max(rss); }
            else { children += rss; }
        }
        self.max_children_kb = self.max_children_kb.max(children);
        self.max_media_processes = self.max_media_processes.max(ids.len().saturating_sub(1));
        if let Some(at) = self.at.replace(Instant::now()) { self.elapsed += at.elapsed().as_secs_f64(); }
    }

    fn detail(&self, hz: f64) -> String {
        let percent = 100. * self.busy as f64 / (hz * self.elapsed.max(0.01));
        let load = 100. * self.load_busy as f64 / (hz * self.elapsed.max(0.01));
        format!("cpu_core_pct={percent:.2} simulated_load_pct={load:.2} broadcaster_core_pct={:.2} engine_peak_mib={:.1} helpers_peak_mib={:.1} peak_children={}",
            percent - load,
            self.max_rss_kb as f64 / 1024., self.max_children_kb as f64 / 1024., self.max_media_processes)
    }
}

fn percentile(data: &[f64], q: f64) -> f64 {
    let mut list = data.to_owned();
    list.sort_unstable_by(f64::total_cmp);
    list.get(((list.len().saturating_sub(1)) as f64 * q).round() as usize).copied().unwrap_or_default()
}

#[derive(Default)]
struct Delivery {
    last: Option<f64>,
    gaps: Vec<f64>,
    peak: (f64,f64),
}

impl Delivery {
    fn push(&mut self, now: f64) {
        if let Some(last) = self.last.replace(now) {
            let gap = now - last;
            self.gaps.push(gap);
            if gap > self.peak.0 { self.peak = (gap,last); }
        }
    }

    fn describe(&self, tag: &str, track: &str) {
        println!("SOAK {tag} producer={track} wall_p99_ms={:.1} wall_peak_ms={:.1} peak_at_s={:.3} over_100ms={}",
            percentile(&self.gaps,0.99)*1000., self.peak.0*1000., self.peak.1,
            self.gaps.iter().filter(|g| **g > 0.1).count());
    }
}

// Encode the source picture number into 12 high-contrast cells in the top
// 1.7% of the test image. Guard cells distinguish it from a standby picture.
// The counter survives scaling, compression, 30 fps decimation and cuts.
fn numbered_source() -> String {
    with_counter("testsrc2=size=854x480:rate=60")
}

fn with_counter(source:&str) -> String {
    with_counter_bits(source,10)
}

fn with_counter_bits(source:&str,bits:u32) -> String {
    let width=(bits+2)*24;
    let mut source=format!("{source},drawbox=x=0:y=0:w={width}:h=24:color=black:t=fill,drawbox=x=0:y=0:w=24:h=24:color=white:t=fill");
    for bit in 0..bits {
        source.push_str(&format!(",drawbox=x={}:y=0:w=24:h=24:color=white:t=fill:enable='mod(floor(n/{}),2)'",
            24*(bit+2),1<<bit));
    }
    source
}

const COUNTER_FILTER:&str="crop=iw*288/854:ih/20:0:0,scale=12:2:flags=area,format=gray";

fn source_number(pixels:&[u8]) -> Option<i32> {
    if pixels.len()!=24 {return None;}
    counter_row(&pixels[..12]).filter(|n|*n<720)
}

fn counter_row(row:&[u8]) -> Option<i32> {
    if !matches!(row.len(),12|13) || row[0]<=180 || row[1]>=75 {return None;}
    Some(row[2..].iter().enumerate().fold(0_i32,
        |n,(bit,v)|n | (i32::from(*v>128)<<bit)))
}

/// Isolate the actual production video graph before encoding, changing
/// only the intermediate time base in the reference arm of the comparison.
async fn cadence_trial(tools:&Tools) -> Result<()> {
    let config=settings(4717);
    let profile=profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
    let media=json!({"combinedUrl":"https://example.test/unused","live":true,"fps":60,"hasVideo":true,"hasAudio":true});
    let args=ffmpeg::queue(&config,&media,profile,0.,ffmpeg::Features::default(),None)?;
    let graph=&args.windows(2).find(|a|a[0]=="-vf").context("missing video filter")?[1];
    let baseline=graph.replace(&format!("settb=expr=1/{}",ffmpeg::MEDIA_TICKS),"settb=AVTB");
    ensure!(baseline!=*graph,"missing frame timescale");
    for (name,filter) in [("AVTB",&baseline),("exact",graph)] {
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-f","lavfi","-i",&numbered_source(),
            "-vf",&format!("{filter},{COUNTER_FILTER}"),"-frames:v","90","-fps_mode","passthrough",
            "-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
        let output=ffmpeg::collect(cmd,None,8).await?;
        ensure!(output.status.success() && output.stdout.len()==90*24,"counter filter failed");
        let numbers=output.stdout.chunks_exact(24).map(source_number).collect::<Option<Vec<_>>>()
            .context("invalid frame counter")?;
        let gaps=numbers.windows(2).map(|p|p[1]-p[0]).collect::<Vec<_>>();
        let uneven=gaps.iter().filter(|n|**n!=2).count();
        println!("DECIMATE 60_to_30 clock={name} irregular={uneven}/{} first_steps={:?}",gaps.len(),&gaps[..12]);
        if name=="exact" {ensure!(uneven==0,"uneven sampling of a constant-rate input");}
    }
    // At 1.25x, each 60 fps input advances the 30 fps output by 0.4
    // frames. Varying the fast interval by one source frame sweeps all ten
    // residual phases at the return to normal speed. Use the same filter
    // expression as the live command, independent of OS support for ZMQ.
    let fast=ffmpeg::pts_expression(1.25,30);
    let normal=ffmpeg::pts_expression(1.,30);
    let old="if(isnan(PREV_OUTPTS),PTS,PREV_OUTPTS+(PTS-PREV_INPTS))";
    let source=numbered_source().replace("rate=60","rate=60:duration=10");
    for (name,expression) in [("carry",old),("aligned",normal.as_str())] {
        let switched=format!("if(lt(mod(N,60),floor(N/60)+1),{fast},{expression})");
        let filter=graph.replace(&normal,&switched);
        ensure!(filter!=*graph,"missing live speed filter");
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-f","lavfi","-i",&source,
            "-vf",&format!("{filter},{COUNTER_FILTER}"),"-fps_mode","passthrough",
            "-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
        let output=ffmpeg::collect(cmd,None,15).await?;
        ensure!(output.status.success() && output.stdout.len()%24==0,"phase filter failed");
        let mut samples=[0_usize;10];
        let mut odd=[0_usize;10];
        for pixels in output.stdout.chunks_exact(24) {
            let n=source_number(pixels).context("invalid phase counter")? as usize;
            ensure!(n<600);
            if (16..60).contains(&(n%60)) {
                samples[n/60]+=1;
                odd[n/60]+=n%2;
            }
        }
        println!("DECIMATE 1.25_to_1 clock={name} samples={samples:?} odd_source_frames={odd:?}");
        ensure!(samples.iter().all(|n|*n>=20),"missing phase window");
        if name=="aligned" {
            ensure!(odd==[0;10],"speed switch left a half-frame phase on the next cut");
        } else {
            ensure!(odd.iter().any(|n|*n>0),"phase regression was not reproduced in the control arm");
        }
    }
    Ok(())
}

struct Motion {
    file: tempfile::NamedTempFile,
    start:f64,
    end:f64,
    frames:usize,
    nominal:usize,
    bytes:usize,
}

impl Motion {
    fn new(tools:&Tools,start:f64,end:f64) -> Result<Self> {
        Ok(Self{file:tempfile::NamedTempFile::new_in(&tools.data)?,start,end,frames:0,nominal:0,bytes:0})
    }

    fn save(&mut self,now:f64,data:&[u8],video:bool) -> Result<()> {
        if !(self.start..self.end).contains(&now) {return Ok(());}
        // A PAT prefix means a complete, independently decodable key picture.
        if self.frames==0 && (!video || data[1]&31!=0 || data[2]!=0) {return Ok(());}
        self.bytes+=data.len();
        ensure!(self.bytes<=40*1024*1024,"oversized motion sample");
        std::io::Write::write_all(&mut self.file,data)?;
        self.frames+=usize::from(video);
        // The first window includes both bitrate cuts before the deliberate
        // speed change at t=19. The second runs entirely at normal speed.
        if now<19. || self.start>=25. {self.nominal=self.frames;}
        Ok(())
    }

    /// Decode only after the load and CPU sampling have stopped. PTS checks
    /// alone cannot detect an encoder repeating a portion of the source.
    async fn check(self,tools:&Tools,tag:&str,fps:u32) -> Result<()> {
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-threads","2","-f","mpegts","-i"]).arg(self.file.path())
            .args(["-an","-vf",COUNTER_FILTER,
                "-fps_mode","passthrough","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
        let output=ffmpeg::collect(cmd,None,40).await?;
        ensure!(output.status.success() && output.stdout.len()==self.frames*24,
            "motion decode {tag} expected {} pictures, got {}",self.frames,output.stdout.len()/24);
        ensure!(self.frames>fps as usize*2,"motion sample too short");
        let mut previous=None;
        let mut wraps=Vec::new();
        let mut bad_steps=Vec::new();
        let mut repeats=0;
        let mut held=0;
        let mut longest=0;
        let mut backward=0;
        let mut step=0;
        let mut uneven=0;
        for (i,pixels) in output.stdout.chunks_exact(24).enumerate() {
            let current=source_number(pixels).with_context(||format!("missing source guard in {tag} picture {i}"))?;
            if let Some(last)=previous.replace(current) {
                let delta=(current-last).rem_euclid(720);
                if delta!=60/fps as i32 {
                    uneven+=1;
                    if i<self.nominal {bad_steps.push((i,last,current));}
                }
                if delta>360 {
                    backward=backward.max(720-delta);
                } else {
                    if current<last {wraps.push((last,current));}
                    step=step.max(delta);
                }
                if delta==0 { repeats+=1; held+=1; longest=longest.max(held); } else {held=0;}
            }
        }
        println!("MOTION {tag} window_s={:.1}-{:.1} decoded={} wraps={} cuts={wraps:?} repeated={repeats} longest_repeat_ms={:.2} max_backward_frames={backward} max_forward_frames={step} non_unit_speed_steps={uneven} normal_frames={} irregular={} first_errors={:?}",
            self.start,self.end,self.frames,wraps.len(),f64::from(longest)*1000./f64::from(fps),
            self.nominal,bad_steps.len(),&bad_steps[..bad_steps.len().min(8)]);
        ensure!(longest<=1 && backward<=2 && step<=6,"missing or repeated motion in {tag}");
        ensure!(self.nominal>fps as usize*2 && bad_steps.is_empty(),
            "uneven motion at normal speed in {tag}");
        if self.start>=25. && self.end>=35. {
            ensure!(!wraps.is_empty(),"no automatic transition captured at normal speed in {tag}");
        }
        Ok(())
    }
}

async fn observe_delivery(
    receiver: broadcast::Receiver<Bytes>, start: Instant, duration:u64,
) -> Result<[Delivery;2]> {
    Ok(observe_motion(receiver,start,duration,[]).await?.0)
}

async fn observe_motion<const N:usize>(
    mut receiver: broadcast::Receiver<Bytes>, start: Instant, duration: u64, mut samples:[Motion;N],
) -> Result<([Delivery;2],[Motion;N])> {
    let mut tracks = [Delivery::default(), Delivery::default()];
    let deadline = tokio::time::Instant::from_std(start + Duration::from_secs(duration));
    while let Ok(received) = tokio::time::timeout_at(deadline, receiver.recv()).await {
        let unit = received?;
        let clock = start.elapsed().as_secs_f64();
        let pid = unit.chunks_exact(188).map(|p| u16::from_be_bytes([p[1] & 31,p[2]]))
            .find(|id| matches!(id, 256 | 257)).context("missing stream PID")?;
        tracks[usize::from(pid-256)].push(clock);
        for sample in &mut samples { sample.save(clock,&unit,pid==256)?; }
    }
    Ok((tracks,samples))
}

#[derive(Default)]
struct Track {
    samples: Vec<(f64, f64)>,
}

impl Track {
    fn gaps(&self) -> Vec<f64> {
        self.samples.windows(2).map(|p| p[1].0 - p[0].0).collect()
    }

    fn relative_delay(&self, end: bool) -> f64 {
        // The text output can be block-buffered. A median over several seconds
        // is less sensitive to FFprobe print batching than a single timestamp.
        let all: Vec<_> = self.samples.iter().map(|(pts, wall)| wall - pts).collect();
        let count = all.len().min(160);
        percentile(if end { &all[all.len() - count..] } else { &all[..count] }, 0.5)
    }

    fn growth(&self) -> f64 { self.relative_delay(true) - self.relative_delay(false) }

    fn span(&self) -> f64 {
        match (self.samples.first(), self.samples.last()) { (Some(a), Some(b)) => b.0-a.0, _ => 0. }
    }

    fn check(&self, seconds: u64) -> Result<()> {
        ensure!(self.span() >= seconds as f64 - 1.0, "missing viewer timeline {:.3}s", self.span());
        let delta = self.gaps();
        ensure!(delta.iter().all(|d| *d >= -0.00001), "viewer timestamp regression");
        ensure!(percentile(&delta, 1.) < 0.25, "viewer pause {:.3}s", percentile(&delta, 1.));
        ensure!(self.growth() < 1., "viewer latency increased {:.3}s", self.growth());
        Ok(())
    }
}

struct Viewer {
    transport: &'static str,
    tracks: [Track; 2],
}

impl Viewer {
    async fn read(tools: Tools, url: String, protocol: &'static str, seconds: u64, zero: Instant) -> Result<Self> {
        let mut cmd = ffmpeg::command(tools.path("ffprobe"));
        cmd.args(["-hide_banner", "-loglevel", "error", "-rtsp_transport", protocol, "-probesize", "300000",
            "-analyzeduration", "300000", "-read_intervals", &format!("%+{seconds}"), "-show_entries",
            "packet=stream_index,pts_time", "-of", "compact=p=0:nk=0", "-i", &url]).stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let mut lines = BufReader::new(child.stdout.take().context("ffprobe pipe")?).lines();
        let mut tracks = [Track::default(), Track::default()];
        timeout(Duration::from_secs(seconds + 20), async {
            while let Some(line) = lines.next_line().await? {
                let value = |key: &str| line.split('|').filter_map(|s| s.split_once('=')).find(|(k,_)| *k == key).map(|(_,v)|v);
                let Some(i) = value("stream_index").and_then(|s|s.parse::<usize>().ok()).filter(|n| *n < 2) else { continue; };
                if let Some(pts) = value("pts_time").and_then(|s|s.parse::<f64>().ok()).filter(|p|p.is_finite()) {
                    tracks[i].samples.push((pts, zero.elapsed().as_secs_f64()));
                }
            }
            ensure!(child.wait().await?.success(), "{protocol} viewer failed");
            Ok::<_,anyhow::Error>(())
        }).await.context("RTSP viewer timed out")??;
        Ok(Self { transport: protocol, tracks })
    }

    fn describe(&self, tag: &str) {
        for (i,t) in self.tracks.iter().enumerate() {
            let gaps = t.gaps();
            println!("SOAK {tag} rtsp={} track={i} packets={} span={:.3} gap_p99_ms={:.1} gap_peak_ms={:.1} pauses_100ms={} delay_growth_ms={:.1}",
                self.transport,t.samples.len(),t.span(),percentile(&gaps,0.99)*1000.,percentile(&gaps,1.)*1000.,
                gaps.iter().filter(|v|**v > 0.1).count(),t.growth()*1000.);
        }
    }

    fn check(&self, seconds: u64) -> Result<()> {
        for t in &self.tracks { t.check(seconds)?; }
        let difference = (self.tracks[0].span() - self.tracks[1].span()).abs();
        ensure!(difference < 0.3, "viewer A/V duration difference {difference:.3}s");
        Ok(())
    }
}

#[derive(Default)]
struct Observer {
    last: Option<u64>,
    counters: HashMap<u16,u8>,
    ages: Vec<f64>,
    video: Vec<i64>,
    audio: Vec<i64>,
    segments: usize,
    bytes: usize,
    packets: usize,
    previous_headers: Option<(Vec<u8>,Vec<u8>)>,
    header_changes: usize,
    independent_pictures: usize,
}

impl Observer {
    fn segment(&mut self, data: &[u8], index: u64) -> Result<()> {
        if let Some(previous) = self.last {
            ensure!(previous + 1 == index, "missing HLS segment {previous} -> {index}");
        }
        self.last = Some(index);
        self.segments += 1;
        self.bytes += data.len();
        ensure!(data.len().is_multiple_of(188), "incomplete TS segment");
        for packet in data.chunks_exact(188) {
            self.packets += 1;
            ensure!(packet[0] == 0x47 && packet[1]&0x80 == 0, "corrupt TS packet");
            let pid = u16::from_be_bytes([packet[1] & 31,packet[2]]);
            let count = packet[3] & 15;
            if let Some(previous) = self.counters.insert(pid,count) {
                let expected = (previous + u8::from(packet[3] & 16 != 0)) & 15;
                ensure!(count == expected, "PID {pid} continuity {previous}->{count}");
            }
        }
        let mut parser = transport::Parser::default();
        let mut frames = parser.read(data)?;
        frames.extend(parser.end()?);
        ensure!(frames.first().is_some_and(|f| f.key), "HLS begins mid-GOP");
        for frame in frames {
            if frame.key {
                let picture=transport::elementary(frame.as_ref()).context("incomplete H.264 PES")?;
                let (sps,pps)=rtsp::parameter_sets(picture.as_ref()).context("not an independent IDR")?;
                self.independent_pictures+=1;
                let before=self.previous_headers.as_ref();
                if before.is_none_or(|(s,p)|s.as_slice()!=sps || p.as_slice()!=pps) {
                    if before.is_some(){ self.header_changes+=1; }
                    if self.header_changes<6 {
                        println!("H264 seq={} profile={} flags={:02x} level={} sps_change={} pps_change={}",
                            self.independent_pictures,sps[1],sps[2],sps[3],
                            before.is_some_and(|(s,_)|s.as_slice()!=sps),before.is_some_and(|(_,p)|p.as_slice()!=pps));
                    }
                    self.previous_headers=Some((sps.to_vec(),pps.to_vec()));
                }
            }
            let pts = if frame.video { &mut self.video } else { &mut self.audio };
            if let Some(last) = pts.last() { ensure!(frame.pts > *last, "non-monotonic HLS timestamps"); }
            pts.push(frame.pts);
        }
        Ok(())
    }

    async fn watch(base: String, seconds: u64) -> Result<Self> {
        Self::watch_until(base, seconds, None).await
    }

    async fn watch_until(base: String, seconds: u64, stop: Option<Arc<AtomicBool>>) -> Result<Self> {
        let mut observed = Self::default();
        let mut previous_epoch=None;
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
        let start = Instant::now();
        while start.elapsed().as_secs() < seconds
            && !stop.as_ref().is_some_and(|s| s.load(Ordering::Acquire)) {
            let raw = client.get(format!("{base}/live.m3u8")).send().await?.error_for_status()?.text().await?;
            let mut date = None;
            let mut duration = None;
            let mut epoch=0_u64;
            for line in raw.lines() {
                if let Some(value)=line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
                    epoch=value.parse()?;
                }else if line=="#EXT-X-DISCONTINUITY" {
                    epoch+=1;
                }else if let Some(value) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
                    date = Some(chrono::DateTime::parse_from_rfc3339(value)?.timestamp_millis());
                } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                    duration = Some(value.trim_end_matches(',').parse::<f64>()?);
                } else if let Some(n) = line.strip_prefix("segment-").and_then(|v| v.strip_suffix(".ts")) {
                    let index = n.parse::<u64>()?;
                    if observed.last.is_some_and(|i| index <= i) { continue; }
                    let data = client.get(format!("{base}/{line}")).send().await?.error_for_status()?.bytes().await?;
                    let before=observed.header_changes;
                    observed.segment(&data,index)?;
                    let changes=observed.header_changes-before;
                    if let Some(last)=previous_epoch {
                        ensure!(changes<=1 && epoch==last+changes as u64,
                            "HLS {index}: discontinuity {last} -> {epoch}, actual header changes {changes}");
                    }
                    previous_epoch=Some(epoch);
                    let age = (chrono::Utc::now().timestamp_millis() - date.context("no program clock")?) as f64/1000.
                        - duration.context("no segment duration")?;
                    if observed.segments > 4 { observed.ages.push(age); }
                }
            }
            sleep(Duration::from_millis(420)).await;
        }
        Ok(observed)
    }

    fn detail(&self, tag: &str) {
        println!("H264 {tag} independent_pictures={} parameter_changes={}",self.independent_pictures,self.header_changes);
        let max_gap = |samples: &[i64]| samples.windows(2).map(|x|x[1]-x[0]).max().unwrap_or_default() as f64 / 90.;
        println!("SOAK {tag} hls_segments={} ts_packets={} bytes={} edge_age_p99_ms={:.1} gap_video_ms={:.1} gap_audio_ms={:.1}",
            self.segments,self.packets,self.bytes,percentile(&self.ages,0.99)*1000.,max_gap(&self.video),max_gap(&self.audio));
    }

    fn cadence(&self, tag: &str, fps: u32) -> Result<()> {
        for (track, samples, step) in [
            ("video",&self.video,transport::TICKS/i64::from(fps)),
            ("audio",&self.audio,transport::AUDIO_TICKS),
        ] {
            let mut irregular = samples.windows(2).enumerate()
                .filter_map(|(i,x)| (x[1]-x[0] != step).then_some((i,x[1]-x[0])));
            let examples: Vec<_> = irregular.by_ref().take(6).collect();
            let count = examples.len() + irregular.count();
            println!("SOAK {tag} {track}_step_ticks={step} irregular={count} samples={} examples={examples:?}",samples.len());
            ensure!(!samples.is_empty() && count == 0, "irregular {track} cadence at {examples:?}");
        }
        Ok(())
    }
}

struct Sandbox {
    engine: Engine,
    config: Value,
    base: String,
    rtsp: String,
    server: AbortOnDropHandle<()>,
}

impl Sandbox {
    async fn start(tools: &Tools, height: u32, fps: u32) -> Result<Self> {
        Self::with_routes(tools,height,fps,axum::Router::new()).await
    }

    async fn with_routes(tools: &Tools, height: u32, fps: u32, extra: axum::Router) -> Result<Self> {
        let listener = output::fixture_http_listener()?;
        let port = listener.local_addr()?.port();
        let mut config = settings(port);
        for key in ["quality", "mediaQuality"] { config[key] = json!(format!("{height}p")); }
        for key in ["fps", "mediaFps"] { config[key] = json!(fps); }
        config["videoBitrate"] = json!(0);
        config["autoQuality"] = json!(true);
        let engine = Engine::new(tools.data.clone(), tools.directory.clone(), config.clone())?;
        let routes = engine.routes().merge(extra);
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = axum::serve(listener, routes).await;
        }));
        let output = wait_for(&engine, "idle RTSP and HLS", 20, |v|
            v["stream"]["ready"] == true && v["rtsp"]["live"] == true
        ).await?;
        let rtsp = output["rtsp"]["url"].as_str().context("no RTSP URL")?.to_owned();
        Ok(Self { engine, config, base:format!("http://127.0.0.1:{port}/stream"), rtsp, server })
    }

    async fn close(self) -> Result<()> {
        self.engine.shutdown().await?;
        self.server.abort();
        Ok(())
    }
}

async fn profile_run(tools: &Tools, media: &Value, height: u32, fps: u32, duration: u64, hz: f64) -> Result<()> {
    let tag = format!("{height}p{fps}");
    let mut sandbox = Sandbox::start(tools,height,fps).await?;
    let engine = &sandbox.engine;
    let mut idle = Cost::default();
    idle.sample();
    sleep(Duration::from_secs(3)).await;
    idle.sample();
    println!("SOAK {tag} idle {}",idle.detail(hz));
    ensure!(idle.max_media_processes <= 1, "idle FFmpeg process still active");
    let mut events = engine.subscribe();
    let mut active = Cost::default();
    let pressure = Pressure::new();
    active.load_tid = pressure.tid;
    let start = Instant::now();
    active.sample();
    let tail=(duration as f64-16.).max(25.);
    let samples=[Motion::new(tools,10.,25.)?,Motion::new(tools,tail,duration as f64)?];
    let arrivals = AbortOnDropHandle::new(tokio::spawn(observe_motion(engine.subscribe_transport(),start,duration,samples)));
    let tcp = AbortOnDropHandle::new(tokio::spawn(Viewer::read(tools.clone(),sandbox.rtsp.clone(),"tcp",duration,start)));
    let udp = AbortOnDropHandle::new(tokio::spawn(Viewer::read(tools.clone(),sandbox.rtsp.clone(),"udp",duration,start)));
    let hls = AbortOnDropHandle::new(tokio::spawn(Observer::watch(sandbox.base.clone(),duration)));
    let mut n = 0u32;
    engine.play("track-0".into(),media.clone(),0.).await?;
    engine.queue_next("track-1".into(),media.clone()).await?;
    let mut peak_lag: f64 = 0.;
    let mut last_cost = Instant::now();
    let mut state = engine.status();
    let mut edits = 0;
    let mut advances = 0;
    let mut wanted = String::new();
    let mut pending = 0;
    let mut samples = 0;
    while start.elapsed().as_secs() < duration + 2 {
        loop {
            match events.try_recv() {
                Ok(Event::Advanced(id)) => {
                    n += 1;
                    advances += 1;
                    ensure!(id == format!("track-{n}"), "wrong successor {id} at {n}");
                    engine.queue_next(format!("track-{}",n+1),media.clone()).await?;
                }
                Ok(Event::Ended(id)) => bail!("unexpected end of {id}"),
                Ok(Event::Failed(_,reason)) => bail!("encoder error: {reason}"),
                Ok(Event::Changed) => {}
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(error) => bail!("control channel {error}"),
            }
        }
        let seconds = start.elapsed().as_secs_f64();
        state = engine.status();
        let perf = &state["performance"];
        peak_lag = peak_lag.max(perf["liveLatencySec"].as_f64().unwrap_or_default());
        let quality = format!("{}x{}",perf["outputProfile"]["quality"],perf["outputProfile"]["fps"]);
        if wanted != quality {
            println!("SOAK {tag} effective_profile={quality} at_s={seconds:.2} bitrate={}",perf["outputProfile"]["bitrateKbps"]);
            wanted = quality;
        }
        if state["playback"]["busy"] == true { pending += 1; }
        samples += 1;
        if last_cost.elapsed() >= Duration::from_secs(1) {
            active.sample();
            last_cost = Instant::now();
        }
        // Exercise cancellation before a new encoder can publish its first IDR,
        // pause/seek, the real bitrate control and hot volume/speed changes.
        if edits == 0 && seconds > 4.0 {
            engine.seek(1.0).await?;
            engine.seek(2.0).await?;
            engine.seek(3.0).await?;
            edits += 1;
        } else if edits == 1 && seconds > 8.0 {
            engine.pause().await?;
            engine.seek(1.5).await?;
            edits += 1;
        } else if edits == 2 && seconds > 9.0 {
            ensure!(state["playback"]["paused"] == true && state["progress"]["elapsed"] == 1.5);
            engine.resume().await?;
            edits += 1;
        } else if edits == 3 && seconds > 13. {
            sandbox.config["videoBitrate"] = json!(2500);
            engine.configure(sandbox.config.clone()).await?;
            edits += 1;
        } else if edits == 4 && seconds > 16. {
            ensure!(perf["outputProfile"]["bitrateKbps"] == 2500, "manual bitrate did not reach running producer");
            sandbox.config["videoBitrate"] = json!(0);
            engine.configure(sandbox.config.clone()).await?;
            edits += 1;
        } else if edits == 5 && seconds > 19. {
            sandbox.config["mediaVolume"] = json!(0.65);
            sandbox.config["playbackSpeed"] = json!(1.25);
            engine.configure(sandbox.config.clone()).await?;
            edits += 1;
        } else if edits == 6 && seconds > 22. {
            sandbox.config["mediaVolume"] = json!(1.);
            sandbox.config["playbackSpeed"] = json!(1.);
            engine.configure(sandbox.config.clone()).await?;
            edits += 1;
        }
        sleep(Duration::from_millis(100)).await;
    }
    drop(pressure);
    let tcp = tcp.await??;
    let udp = udp.await??;
    let hls = hls.await??;
    let ([picture, sound],motion) = arrivals.await??;
    picture.describe(&tag,"video");
    sound.describe(&tag,"audio");
    tcp.describe(&tag);
    udp.describe(&tag);
    hls.detail(&tag);
    let divergence = (tcp.tracks[0].growth() - udp.tracks[0].growth()).abs();
    let quality = &state["performance"]["quality"];
    println!("SOAK {tag} active {} transitions={advances} edge_peak_ms={:.1} viewer_growth_delta_ms={:.1} busy_pct={:.1} quality={quality}",
        active.detail(hz),peak_lag*1000.,divergence*1000.,100.*f64::from(pending)/f64::from(samples));
    sandbox.close().await?;
    for sample in motion { sample.check(tools,&tag,fps).await?; }
    hls.cadence(&tag,fps)?;
    tcp.check(duration)?;
    udp.check(duration)?;
    ensure!(advances > 0, "no pre-roll transition");
    ensure!(quality["freezes"] == 0, "source freezes");
    ensure!(divergence < 1., "viewers drifted apart by {divergence:.3}s");
    ensure!(peak_lag < 2., "live edge lag {peak_lag:.3}s");
    ensure!(picture.peak.0 < 0.65 && sound.peak.0 < 0.65, "producer delivery stalled");
    ensure!(hls.segments as u64 >= duration * 3 / 4 && percentile(&hls.ages,0.99) < 2., "HLS fell behind");
    Ok(())
}

pub(super) async fn run() -> Result<()> {
    let seconds = std::env::var("VRCAST_SOAK_SECONDS").ok()
        .and_then(|s|s.parse::<u64>().ok()).unwrap_or(90).clamp(30,1800);
    let hz = std::process::Command::new("getconf").arg("CLK_TCK").output().ok()
        .and_then(|o|String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok()).unwrap_or(100.);
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let clip = dir.path().join("broadcast fixture.mp4");
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner","-loglevel","error","-f","lavfi","-i",&numbered_source(),
        "-f","lavfi","-i","sine=frequency=617:sample_rate=48000","-t","12",
        "-c:v","libx264","-preset","ultrafast","-threads","2","-c:a","aac","-ac","2","-y"]).arg(&clip);
    let output = ffmpeg::collect(cmd,None,40).await?;
    ensure!(output.status.success(),"fixture encoding failed");
    let media = json!({"combinedUrl":clip,"cached":true,"fps":60,"hasVideo":true,"hasAudio":true,"duration":12.0});
    println!("SOAK seconds_per_profile={seconds} cores={} pressure=one_thread_12ms_busy_18ms_sleep cpu_pct_per_core_includes_pressure",
        std::thread::available_parallelism().map_or(0,|v| v.get()));
    let mut failures = vec![];
    for height in [480,720,1080] {
        for fps in [30,60] {
            if let Err(error) = profile_run(&tools,&media,height,fps,seconds,hz).await {
                println!("SOAK {height}p{fps} failure={error:#}");
                failures.push(format!("{height}p{fps}: {error}"));
            }
            sleep(Duration::from_millis(600)).await;
        }
    }
    ensure!(failures.is_empty(),"{}",failures.join(" | "));
    Ok(())
}

pub(super) async fn stall() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let local = dir.path().join("recovery.mp4");
    synthesize(&tools,&local).await?;
    let media = json!({"combinedUrl":local,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6.0});
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner","-loglevel","error","-i"]).arg(&local)
        .args(["-t","4","-map","0:v","-map","0:a","-c","copy","-f","mpegts","pipe:1"]);
    let output = ffmpeg::collect(cmd,None,10).await?;
    ensure!(output.status.success());
    let fixture = Bytes::from(output.stdout);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}",listener.local_addr()?);
    let server = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((mut peer,_)) = listener.accept().await {
            let video = fixture.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let _ = peer.read(&mut request).await;
                if request.starts_with(b"GET /reject-") {
                    if request.starts_with(b"GET /reject-slow.ts ") {
                        sleep(Duration::from_millis(5100)).await;
                    }
                    let _ = peer.write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                if request.starts_with(b"GET /partial.ts ") {
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",video.len()*3);
                    let _ = peer.write_all(head.as_bytes()).await;
                    let _ = peer.write_all(&video).await;
                }
                // Simulate a valid origin which stops sending bytes without EOF.
                let _ = timeout(Duration::from_secs(35),peer.read(&mut request)).await;
            });
        }
    }));
    let sandbox = Sandbox::start(&tools,480,30).await?;
    let engine = &sandbox.engine;
    let blocked = |path:&str|json!({"combinedUrl":format!("{origin}/{path}.ts"),"hasVideo":true,"hasAudio":true});
    engine.play("cancelled".into(),blocked("hang"),0.).await?;
    sleep(Duration::from_millis(500)).await;
    let pending = engine.status();
    ensure!(pending["playback"]["busy"] == true && pending["progress"]["elapsed"] == 0.);
    engine.play("valid".into(),media.clone(),0.).await?;
    wait_for(engine,"cancelled source replaced",5,|v|v["currentId"] == "valid" && v["playback"]["busy"] == false).await?;
    engine.play("slow".into(),blocked("partial"),0.).await?;
    wait_for(engine,"partial origin",6,|v|v["currentId"] == "slow" && v["playback"]["busy"] == false).await?;
    let observer = AbortOnDropHandle::new(tokio::spawn(Observer::watch(sandbox.base.clone(),14)));
    let frozen = wait_for(engine,"freeze detected",10,|v|v["performance"]["quality"]["currentFreezeSec"].as_f64().unwrap_or_default() > 0.25).await?;
    ensure!(frozen["stream"]["ready"] == true, "the encoder stall also stopped HLS");
    let recovered = wait_for(engine,"watchdog recovery",13,|v|v["performance"]["quality"]["driftCorrections"].as_u64().unwrap_or_default() >= 1).await?;
    ensure!(recovered["stream"]["ready"] == true,"the standby relay did not survive an origin stall");
    engine.play("restored".into(),media,0.).await?;
    wait_for(engine,"restored video",6,|v|v["currentId"] == "restored" && v["playback"]["busy"] == false).await?;
    let observed = observer.await??;
    observed.detail("controlled_stall");
    ensure!(percentile(&observed.ages,0.99)<1.5,"HLS fell behind during stalled input");
    println!("STALL controlled origin stall recovered, cancelled source stayed detached");
    // Keep an already playing source through both a fast refusal and a
    // resolver that outlives the old four-second replacement timeout.
    engine.stop().await?;
    let active=resume::timed_clip(&tools,false,18).await?;
    engine.play("continue".into(),active,0.).await?;
    let ready=|s:&Value|s["currentId"]=="continue" && s["playback"]["busy"]==false;
    wait_for(engine,"start outgoing source",6,|s|ready(s) && s["progress"]["elapsed"].as_f64().unwrap_or_default()>1.4).await?;
    let mut config=sandbox.config.clone();
    config["playbackSpeed"]=json!(1.25);
    engine.configure(config).await?;
    sleep(Duration::from_millis(1100)).await;
    let mut errors=Vec::new();
    for path in ["reject-fast","reject-slow"] {
        let before=wait_for(engine,"prepared source",5,ready).await?;
        engine.play(path.into(),blocked(path),0.).await?;
        let after=wait_for(engine,"failed replacement resolved",10,|s|s["playback"]["busy"]==false).await?;
        let elapsed=|s:&Value|s["progress"]["elapsed"].as_f64().unwrap_or(-100.);
        let clock=|s:&Value|s["performance"]["streamClock"].as_f64().unwrap();
        let change=clock(&after)-clock(&before);
        let error=elapsed(&after)-elapsed(&before)-1.25*change;
        println!("STALE_REPLACEMENT input={path} kept={} wait_ms={:.1} position_error_ms={:.1} same_url={}",
            ready(&after),change*1000.,error*1000.,after["localPlaybackUrl"]==before["localPlaybackUrl"]);
        if !ready(&after) || after["stream"]["ready"]!=true || after["rtsp"]["url"]!=sandbox.rtsp
            || after["localPlaybackUrl"]!=before["localPlaybackUrl"] || error.abs()>0.05
            || (path=="reject-slow" && change<5.) {
            errors.push(path);
        }
        if !ready(&after){break;}
    }
    sandbox.close().await?;
    server.abort();
    ensure!(errors.is_empty(),"lost previous source or playback position after {errors:?}");
    Ok(())
}

/// Delay reads on a known loopback connection only. RTSP viewer sockets go
/// directly to the second server, independent of the publishing connection.
async fn delayed_loopback(
    port: u16, blocked: Arc<AtomicBool>,
) -> Result<(u16, AbortOnDropHandle<()>)> {
    let proxy = tokio::net::TcpSocket::new_v4()?;
    proxy.set_recv_buffer_size(16_384)?;
    proxy.bind(([127,0,0,1],0).into())?;
    let listener = proxy.listen(8)?;
    let local = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            let blocked = blocked.clone();
            tokio::spawn(async move {
                let Ok(mut to) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return; };
                let (mut client,mut replies) = from.split();
                let (mut responses,mut send) = to.split();
                let upstream = async {
                    let mut data = [0;16_384];
                    loop {
                        while blocked.load(Ordering::Relaxed) { sleep(Duration::from_millis(10)).await; }
                        let n = client.read(&mut data).await?;
                        if n == 0 { break; }
                        send.write_all(&data[..n]).await?;
                    }
                    Ok::<_,std::io::Error>(())
                };
                tokio::select! {
                    _ = upstream => {},
                    _ = tokio::io::copy(&mut responses, &mut replies) => {},
                };
            });
        }
    });
    Ok((local,AbortOnDropHandle::new(task)))
}

pub(super) async fn remote() -> Result<()> {
    pressure_on_server(false).await?;
    if std::env::var("VRCAST_REMOTE_MAX").as_deref()==Ok("1") {
        pressure_on_server(true).await?;
    }
    Ok(())
}

async fn pressure_on_server(maximum:bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let file = dir.path().join("original.mp4");
    synthesize(&tools,&file).await?;
    let long = dir.path().join("loop.mp4");
    let mut cmd = tools.ffmpeg();
    let repeats=if maximum {18}else{8};
    cmd.args(["-hide_banner","-loglevel","error","-stream_loop",&(repeats-1).to_string(),"-i"]).arg(&file)
        .args(["-map","0:v","-map","0:a","-c","copy","-y"]).arg(&long);
    ensure!(ffmpeg::collect(cmd,None,15).await?.status.success(), "source generation failed");
    let media = json!({"combinedUrl":long,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6*repeats});
    let target=if maximum {8000u64}else{4800};
    let mut sandbox = Sandbox::start(&tools,if maximum{1080}else{720},60).await?;
    if maximum {sandbox.config["videoBitrate"]=json!(target);}
    let engine = &sandbox.engine;
    let (port, password, _remote) = output::isolated_server(&tools).await?;
    let blocked = Arc::new(AtomicBool::new(false));
    let (route, _proxy) = delayed_loopback(port, blocked.clone()).await?;
    let playback = format!("rtspt://127.0.0.1:{port}/live");
    sandbox.config["outputMode"] = json!("remote");
    sandbox.config["remoteBindAddress"] = json!("127.0.0.1");
    sandbox.config["remoteBudgetKbps"] = json!(7500);
    sandbox.config["remotePushUrl"] = json!(format!("rtsp://vrcast:{password}@127.0.0.1:{route}/live"));
    sandbox.config["remotePlaybackUrl"] = json!(&playback);
    engine.configure(sandbox.config.clone()).await?;
    engine.play("loop".into(),media,0.).await?;
    let started = wait_for(engine, "own server publishing",10, |v|
        v["rtsp"]["remote"]["live"] == true && v["performance"]["outputProfile"]["bitrateKbps"] == target
    ).await?;
    ensure!(started["rtsp"]["remote"]["url"] == playback && !started.to_string().contains(&password));
    ensure!(started["rtsp"]["remote"]["sourceAddress"]=="127.0.0.1"
        && started["rtsp"]["remote"]["tunPeer"]==false,"unexpected publishing route");
    let hls = AbortOnDropHandle::new(tokio::spawn(Observer::watch(sandbox.base.clone(),14)));
    let viewer = AbortOnDropHandle::new(tokio::spawn(Viewer::read(
        tools.clone(),sandbox.rtsp.clone(),"tcp",12,Instant::now(),
    )));
    // Give the original receiver enough time to consume a complete GOP.
    sleep(Duration::from_secs(2)).await;
    let at = Instant::now();
    blocked.store(true,Ordering::Relaxed);
    let reduced = wait_for(engine, "server rate reduction",14, |v|
        v["performance"]["outputProfile"]["bitrateKbps"].as_u64().is_some_and(|r| r < target)
    ).await;
    blocked.store(false,Ordering::Relaxed);
    let seconds = at.elapsed().as_secs_f64();
    let reduced = reduced?;
    let rate = &reduced["performance"]["outputProfile"]["bitrateKbps"];
    ensure!(*rate == target*7/10 && reduced["rtsp"]["live"] == true && reduced["stream"]["ready"] == true);
    ensure!(reduced["performance"]["remoteRateLimited"]==true
        && reduced["performance"]["bitrateLimited"]==maximum
        && reduced["rtsp"]["remote"]["url"]==playback);
    let healthy = wait_for(engine,"server recovery",10,|v|
        v["rtsp"]["remote"]["live"] == true && v["performance"]["remoteBacklogSec"].as_f64().is_some_and(|s|s < 0.1)
    ).await?;
    let peer = Viewer::read(tools.clone(),format!("rtsp://127.0.0.1:{port}/live"),"tcp",4,Instant::now()).await?;
    peer.describe("remote_recovered");
    peer.check(4)?;
    let local_port=sandbox.config["port"].as_u64().context("missing local port")? as u16;
    crate::delivery::check_recovered_viewer(&tools.data,local_port,port,&playback).await?;
    let local = viewer.await??;
    local.describe("local_during_pressure");
    local.check(12)?;
    let hls = hls.await??;
    hls.detail("remote_pressure");
    hls.cadence("remote_pressure",60)?;
    ensure!(healthy["performance"]["quality"]["freezes"] == 0);
    if maximum {
        // Keep the new rate through the cooldown. The first recovery step
        // must not disturb the link or change the user's configured target.
        let protected=Instant::now();
        let raised=wait_for(engine,"gradual recovery of the maximum preset",75,|v|
            v["performance"]["outputProfile"]["bitrateKbps"].as_u64().is_some_and(|r|r>5600)
        ).await?;
        ensure!(raised["performance"]["outputProfile"]["bitrateKbps"]==7000
            && raised["rtsp"]["remote"]["url"]==playback && raised["rtsp"]["remote"]["live"]==true
            && raised["performance"]["remoteRateLimited"]==true
            && engine.state.settings.read().unwrap()["videoBitrate"]==8000);
        println!("UPLINK max target=8000 reduced=5600 raised=7000 protected_s={:.2} same_url=true",
            protected.elapsed().as_secs_f64());
    }
    // Selecting another delivery method must immediately forget this
    // publisher's temporary rate cap without mutating user quality settings.
    sandbox.config["outputMode"] = json!("local");
    engine.configure(sandbox.config.clone()).await?;
    wait_for(engine,"switch to local",8,|v|
        v["rtsp"]["remote"].is_null() && v["performance"]["outputProfile"]["bitrateKbps"] == target
            && v["performance"]["remoteRateLimited"]==false
    ).await?;
    println!("UPLINK initial={target} reduced={rate} local={target} blocked_s={seconds:.2} local + remote viewers verified");
    sandbox.close().await?;
    Ok(())
}
