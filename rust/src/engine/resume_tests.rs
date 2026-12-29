//! Bound memory regardless of standby length. Each decoder stays attached
//! through real wall-clock standby. A second HLS client joins after resume.
use super::*;

#[path = "adaptive_tests.rs"]
mod adaptive;

#[path = "viewer_tests.rs"]
mod viewer;

#[path = "clip_audio_tests.rs"]
mod clip_audio;

const W: usize = 72;
const H: usize = 40;
const RATE: usize = 8000;
// The synthetic relay cycles its delays every 13 segments, each at most
// one second. Compare at least a full cycle on both sides of the cut,
// after allowing for the join and the decoder's live-edge buffer.
const RESUME_SECONDS: u32 = tunnel::JITTER_PERIOD as u32 + 8;
const RESUME_BITS: u32 = 11;
const _: () = assert!(RESUME_SECONDS * 60 <= 1 << RESUME_BITS);

async fn fixture(tools: &Tools, second: bool) -> Result<Value> {
    timed_clip(tools,second,12).await
}

pub(super) async fn timed_clip(tools: &Tools, second: bool,seconds:u32) -> Result<Value> {
    let (left, right, hz) = if second { ("blue","red",883) } else { ("red","blue",617) };
    let clip = tools.data.join(format!("resume-{hz}.mp4"));
    let bits=if seconds==RESUME_SECONDS { RESUME_BITS } else { 10 };
    let image = with_counter_bits(&format!("testsrc2=size=854x480:rate=60,\
        drawbox=x=0:y=48:w=128:h=96:color={left}:t=fill,\
        drawbox=x=726:y=48:w=128:h=96:color={right}:t=fill,\
        drawbox=x=350:y=48:w=154:h=96:color=black:t=fill,\
        drawbox=x=350:y=48:w=154:h=96:color=white:t=fill:enable='between(mod(n,60),18,26)'"),bits);
    // Keep a continuous, identifiable tone (including through recovery)
    // with an amplitude marker at the exact sample of each white flash.
    let audio=format!("aevalsrc='(0.10+0.38*between(mod(n,48000),14400,21599))*sin(2*PI*{hz}*t)':s=48000");
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner","-loglevel","error","-f","lavfi","-i",&image,
        "-f","lavfi","-i",&audio,"-t",&seconds.to_string(),
        "-c:v","libx264","-preset","ultrafast","-threads","2","-c:a","aac","-ac","2","-y"]).arg(&clip);
    let output = ffmpeg::collect(cmd,None,40).await?;
    ensure!(output.status.success(),"fixture encoding: {}",String::from_utf8_lossy(&output.stderr));
    Ok(json!({"combinedUrl":clip,"cached":true,"fps":60,"hasVideo":true,"hasAudio":true,"duration":seconds as f64}))
}

#[derive(Clone, Copy, Debug)]
struct Mark {
    second: bool,
    number: i32,
}

// Adaptive handoff tests use fixture() with its original 12-second counter.
fn identify(rgb: &[u8]) -> Option<Mark> {
    identify_counter(rgb, false)
}

fn identify_counter(rgb: &[u8], extended: bool) -> Option<Mark> {
    let pixel = |x:usize,y:usize| {
        let i = (y*W+x)*3;
        (rgb[i],rgb[i+1],rgb[i+2])
    };
    let red = |(r,g,b):(u8,u8,u8)| r>165 && g<80 && b<80;
    let blue = |(r,g,b):(u8,u8,u8)| r<80 && g<80 && b>165;
    let second = blue(pixel(2,7)) && red(pixel(69,7));
    if !(second || red(pixel(2,7)) && blue(pixel(69,7))) { return None; }
    for y in [5,10] {
        for x in [1,5,9] {
            let (left,right) = (pixel(x,y),pixel(W-1-x,y));
            let (r,b) = if second { (right,left) } else { (left,right) };
            if !red(r) || !blue(b) { return None; }
        }
    }
    let mut bits = [0;13];
    let cells=if extended {13}else{12};
    for (x,value) in bits[..cells].iter_mut().enumerate() {
        *value = pixel(2*x+1, 0).1;
    }
    let limit=if extended { RESUME_SECONDS as i32*60 } else { 720 };
    counter_row(&bits[..cells]).filter(|number|*number<limit).map(|number| Mark{second,number})
}

const JOIN_FRAMES: i32 = 5 * 60; // The source counter is always 60 Hz.

#[test]
fn extended_counter_retains_the_original_guard_and_crosses_bit_ten() {
    let mut row=[0u8;13];
    row[0]=255;
    for frame in 0..RESUME_SECONDS as i32*60 {
        for (bit,pixel) in row[2..].iter_mut().enumerate() {
            *pixel=if frame&(1<<bit)!=0 {255}else{0};
        }
        assert_eq!(counter_row(&row),Some(frame));
    }
    row[1]=255;
    assert_eq!(counter_row(&row),None);
}

// Keep the newest observation per source number. Replaying the same first
// title after idle replaces its earlier entries, so late joiners are compared
// against the same pictures without saving a clock sample per idle picture.
type Arrivals = HashMap<(bool,i32),Instant>;

#[derive(Default)]
struct Decoded {
    frames: Vec<Option<Mark>>,
    worst_gap: f64,
    arrivals: Arrivals,
}

// Read actual 100 ms PCM windows with bounded memory. A valid AAC cadence
// alone cannot prove that a continuous, audible source made it through.
fn tone_blocks(audio:&mut fs::File,first:usize,end:usize,fps:usize,tone:i32)->Result<(usize,usize,usize)>{
    use std::io::{Read,Seek,SeekFrom};
    let mut bad = 0;
    let mut block = [0;RATE/5];
    let skip = fps/3;
    ensure!(end>first+2*skip);
    let blocks=(end-first-2*skip)*10/fps;
    audio.seek(SeekFrom::Start(((first+skip)*RATE/fps*2) as u64))?;
    let (mut quiet,mut longest,mut mark)=(0,0,0);
    for index in 0..blocks {
        audio.read_exact(&mut block)?;
        let mut previous = 0;
        let mut high = 0;
        let mut rising = 0;
        let mut energy=0_i64;
        for (i,sample) in block.chunks_exact(2).enumerate() {
            let s = i32::from(i16::from_le_bytes([sample[0],sample[1]]));
            high = high.max(s.abs());
            energy+=i64::from(s)*i64::from(s);
            if s.abs()<100 { quiet+=1; } else { quiet=0; }
            if quiet>longest {
                longest=quiet;
                mark=(first+skip)*RATE/fps+index*RATE/10+i+1-quiet;
            }
            if previous<0 && s>=0 { rising+=1; }
            previous=s;
        }
        if high<100 || (rising*10_i32-tone).abs()>40 {
            if bad<6 {println!("PCM_GAP at_ms={} peak={high} rms={:.0} rising={rising} tone={tone}",
                (first+skip)*1000/fps+index*100,(energy as f64/(RATE/10) as f64).sqrt());}
            bad+=1;
        }
    }
    println!("PCM_TONE quiet_max_ms={:.3} start_ms={:.3} windows={blocks} bad={bad}",
        longest as f64*1000./RATE as f64,mark as f64*1000./RATE as f64);
    Ok((bad,blocks,longest))
}

impl Decoded {
    // Cross-check source identity, frame progression and tone *inside* the
    // decoded picture interval. Accept AAC priming only at the two edges.
    fn inspect(&self, label:&str, pcm:&Path, fps:usize, idle:u64, late:bool) -> Result<()> {
        let mut audio = fs::File::open(pcm)?;
        let mut runs:Vec<(usize,usize,bool)> = Vec::new();
        for (i,picture) in self.frames.iter().enumerate() {
            if let Some(mark) = picture {
                if let Some((_,end,second)) = runs.last_mut()
                    && *second == mark.second && *end == i {
                    *end += 1;
                } else {
                    runs.push((i,i+1,mark.second));
                }
            }
        }
        let seconds = self.frames.len() as f64/fps as f64;
        let sound = audio.metadata()?.len() as f64/(2*RATE) as f64;
        println!("RESUME {label} frames={} decoded_s={seconds:.3} audio_s={sound:.3} \
            peak_delivery_ms={:.1} runs={:?}",self.frames.len(),self.worst_gap*1000.,
            &runs[..runs.len().min(12)]);
        ensure!(runs.len()==if late {2} else {3},"{label} unexpected scene count {} (shift, corruption, missing source or freeze)",runs.len());
        ensure!((seconds-sound).abs()<0.45,"{label} decoded A/V length divergence");
        if !late {
            let gap = (runs[1].0-runs[0].1) as f64/fps as f64;
            ensure!((gap-idle as f64).abs()<2.,"{label} standby lasted {gap:.3}s");
        }
        for (i,&(first,end,second)) in runs.iter().enumerate() {
            ensure!(second == (i+1==runs.len()),"{label} wrong source order");
            ensure!(end-first>=fps*3,"{label} source visible for less than 3s");
            let mut steps = Vec::new();
            for pair in self.frames[first..end].windows(2) {
                steps.push(pair[1].unwrap().number-pair[0].unwrap().number);
            }
            let expected = 60/fps as i32;
            let peak = steps.iter().copied().max().unwrap_or_default();
            let min = steps.iter().copied().min().unwrap_or_default();
            let irregular = steps.iter().filter(|&&n|n!=expected).count();
            let tone = if second {883} else {617};
            let (bad,blocks,_)=tone_blocks(&mut audio,first,end,fps,tone)?;
            println!("RESUME {label} run={i} tone_hz={tone} bad_blocks={bad}/{blocks} \
                frame_step={expected} min={min} max={peak} irregular={irregular}/{}",steps.len());
            ensure!(bad==0,"{label} broken or missing audio during source {i}");
            ensure!(irregular==0,
                "{label} irregular decoded cadence in source {i}");
        }
        Ok(())
    }
}

// Third viewer on its own paced edge. Observe every decoded picture from the
// last deliberate seek through manual recovery and all later queue changes.
pub(super) async fn relay(tools:Tools,edge:tunnel::Edge,tag:String,stop:Arc<AtomicBool>,
                         fps:usize,duration:u64)->Result<()> {
    let seen=decode(tools.clone(),edge.playlist(),"relay",stop,false,false).await?;
    let first=seen.frames.iter().position(Option::is_some).context("no relay source pictures")?;
    let end=seen.frames.len();
    ensure!(end-first>=(duration as usize-5)*fps,"{tag} decoded only {} source seconds",(end-first)/fps);
    let mut audio=fs::File::open(tools.data.join("relay.pcm"))?;
    let mut cues=fs::read(tools.data.join("relay.video"))?;
    cues.extend(fs::read(tools.data.join("relay.audio"))?);
    let (flashes,tones)=tunnel::markers(&cues);
    let from=first+16*fps;
    let mut steps=0;
    let mut wraps=0;
    let mut dropouts=0;
    for (name,start,finish) in [("initial",first,first+6*fps),("steady",from,end)]{
        let mut previous=None;
        let mut irregular=Vec::new();
        for (i,picture) in seen.frames[start..finish].iter().enumerate(){
            let mark=picture.filter(|m|!m.second && m.number<360)
                .with_context(||format!("{tag} {name} bad color guards or frame stamp at {i}"))?;
            if let Some(last)=previous.replace(mark.number){
                if mark.number<last{
                    if wraps<6 {println!("RELAY_CUT {tag} at_ms={}",(start+i)*1000/fps);}
                    wraps+=1;
                }
                if (mark.number-last).rem_euclid(360)!=60/fps as i32 && irregular.len()<8{
                    irregular.push((i,last,mark.number));
                }
                steps+=1;
            }
        }
        let (bad,blocks,quiet)=tone_blocks(&mut audio,start,finish,fps,617)?;
        println!("RELAY_DECODE {tag} {name} frames={} bad_audio={bad}/{blocks} steps={steps} wraps={wraps} irregular={irregular:?}",finish-start);
        ensure!(irregular.is_empty(),"{tag} {name} motion discontinuity");
        // A terminal AAC half-window is only ~10 ms. A coarse 100 ms
        // tone check can miss it at the boundary between two blocks.
        ensure!(quiet*1000 < 8*RATE,"{tag} {name} audio gap of {quiet} samples at {RATE} Hz");
        dropouts+=bad;
    }
    // Both streams are measured on the demuxer's presentation clock. Use
    // complete marker intervals, with one second of room at either edge.
    let active=|t:f64|t>=from as f64/fps as f64+1. && t<end as f64/fps as f64-1.;
    let mut offsets=Vec::new();
    for &flash in flashes.iter().filter(|&&t|active(t)){
        let mut hits=tones.iter().copied().filter(|&t|(t-flash).abs()<0.25);
        offsets.push((hits.next().context("missing relay audio marker")?-flash)*1000.);
        ensure!(hits.next().is_none(),"duplicate relay audio marker");
    }
    for &tone in tones.iter().filter(|&&t|active(t)){
        ensure!(flashes.iter().any(|t|(*t-tone).abs()<0.25),"missing relay picture marker");
    }
    ensure!(offsets.len()>=duration.saturating_sub(24) as usize && wraps>=duration.saturating_sub(23) as usize/6,
        "{tag} incomplete active run");
    println!("RELAY_DECODE {tag} requests={:?} pictures={end} frame_arrival_peak_ms={:.1}",edge.requests(),seen.worst_gap*1000.);
    tunnel::check_offsets(&format!("relay-{tag}"),&offsets)?;
    ensure!(dropouts==0,"{tag} {dropouts} failed audio windows");
    Ok(())
}

async fn viewer(tools:Tools, url:String, label:&'static str, stop:Arc<AtomicBool>,
    fps:usize, idle:u64, late:bool, single:bool) -> Result<Arrivals> {
    let pcm=tools.data.join(format!("{label}.pcm"));
    let seen=decode(tools,url,label,stop,single,true).await?;
    seen.inspect(label,&pcm,fps,idle,late)?;
    let mut cues=fs::read(pcm.with_extension("video"))?;
    cues.extend(fs::read(pcm.with_extension("audio"))?);
    let (flashes,tones)=tunnel::markers(&cues);
    let mut offsets=Vec::new();
    println!("RESUME sync {label} flashes={} tones={} times={tones:.3?}",flashes.len(),tones.len());
    ensure!(tones.len()==flashes.len(),"{label} incomplete marker pair: audio {tones:.3?} video {flashes:.3?}");
    for (tone,flash) in tones.iter().zip(&flashes) {
        offsets.push((tone-flash)*1000.);
    }
    // An early viewer sees more than six seconds before idle. Both the returning and
    // late clients must witness the video replacement and the next track.
    ensure!(tones.len()>=if late {14}else{20},"{label} missing decoded audio cues");
    if !late {
        ensure!(tones.windows(2).any(|p|p[1]-p[0]>=idle as f64-1.),
            "{label} no matching standby interval in sound");
    }
    tunnel::check_offsets(&format!("resume-{label}"),&offsets)?;
    Ok(seen.arrivals)
}

// One common origin for all three decoders. Use the actual frame counter
// and the known source duration, not the arrival of the first
// frame in each client. Count startup separately for the late joiner.
fn playout(label:&str, frames:&Arrivals, play:Instant, joined:bool) -> Result<()> {
    let mut startup=Vec::new();
    let mut playing=Vec::new();
    for (&(second,number),&at) in frames {
        if at<play {continue;}
        let media=f64::from(number)/60.+if second {f64::from(RESUME_SECONDS)}else{0.};
        let seconds=(at-play).as_secs_f64()-media;
        if joined && !second && number<JOIN_FRAMES {startup.push(seconds);}else{playing.push(seconds);}
    }
    ensure!(!playing.is_empty(),"{label} no pictures after resume");
    let missed=|budget:f64| playing.iter().filter(|&&s|s>budget).count();
    println!("PLAYOUT {label} frames={} join_frames={} join_peak_ms={:.1} p50_ms={:.1} p99_ms={:.1} peak_ms={:.1} late_2500={} late_3000={} late_3500={}",
        playing.len(),startup.len(),startup.into_iter().fold(0.,f64::max)*1000.,
        percentile(&playing,0.5)*1000.,percentile(&playing,0.99)*1000.,
        playing.iter().copied().fold(0.,f64::max)*1000.,missed(2.5),missed(3.),missed(3.5));
    Ok(())
}

fn delivery_delta(label:&str, first:&Arrivals, other:&Arrivals, fps:u32, play:Instant, joined:bool) -> Result<()> {
    // Measure decode availability, not monitor presentation. HLS demuxers
    // read in bursts and the actual VRChat playback buffer is outside CI.
    let mut matched=Vec::new();
    let mut early=Vec::new();
    let mut settled=Vec::new();
    let mut late=Vec::new();
    let mut timeline=vec![Vec::<f64>::new();2*RESUME_SECONDS as usize];
    for (key,a) in first {
        let Some(b)=other.get(key) else { continue; };
        // A missing frame on replay can leave the same counter from before
        // standby in the map. Never pair pictures from different playbacks.
        if *a<play || *b<play { continue; }
        let delta=if b>=a { (*b-*a).as_secs_f64() } else { -(*a-*b).as_secs_f64() };
        if !key.0 && (60..JOIN_FRAMES).contains(&key.1) { early.push(delta); }
        if !key.0 && key.1>=JOIN_FRAMES { settled.push(delta); }
        if key.0 { late.push(delta); }
        ensure!((0..RESUME_SECONDS as i32*60).contains(&key.1),"out-of-range counter");
        timeline[usize::from(key.0)*RESUME_SECONDS as usize+key.1 as usize/60].push(delta);
        matched.push(delta.abs());
    }
    let p99=percentile(&matched,0.99);
    // A client connecting two seconds into the clip catches up in bursts.
    // Keep every sample in p99 and measure the gap through startup, but
    // compare signed drift only between two fully connected intervals.
    let baseline=if joined { &settled } else { &early };
    let growth=percentile(&late,0.5)-percentile(baseline,0.5);
    let gap=|v:&[f64]| percentile(&v.iter().map(|d|d.abs()).collect::<Vec<_>>(),0.5);
    let gap_change=gap(&late)-gap(&early);
    println!("ARRIVALS {label} median_delta_ms_per_second={:?}",
        timeline.iter().filter(|v|!v.is_empty()).map(|v|(1000.*percentile(v,0.5)).round() as i32).collect::<Vec<_>>());
    println!("VIEWERS {label} identical_frames={} median_ms={:.1} p99_ms={:.1} \
        early_ms={:.1} late_ms={:.1} growth_ms={:.1} settled_ms={:.1} gap_change_ms={:.1}",
        matched.len(),percentile(&matched,0.5)*1000.,p99*1000.,
        percentile(&early,0.5)*1000.,percentile(&late,0.5)*1000.,growth*1000.,
        percentile(&settled,0.5)*1000.,gap_change*1000.);
    let cycle=tunnel::JITTER_PERIOD as usize*fps as usize;
    println!("VIEWER_COVERAGE {label} early={} settled={} late={} required={cycle}",early.len(),settled.len(),late.len());
    ensure!(early.len()>=fps as usize && settled.len()>=cycle && late.len()>=cycle,
        "too few matching {label} pictures");
    ensure!(p99<2.5 && growth.abs()<1. && gap_change.abs()<1., "{label} viewers drifting apart");
    Ok(())
}

#[test]
fn viewer_drift_distinguishes_join_catchup_from_divergence() {
    let play=Instant::now();
    let compare=|offsets:[i64;19],joined:bool| {
        let mut a=Arrivals::new();
        let mut b=Arrivals::new();
        // Repeat the full connected part of the baseline. Its final
        // sample alone can already be in the next segment's burst.
        // Hold the final post-cut value to model recovery or drift.
        for second in 0..(2*RESUME_SECONDS as usize-2) {
            let next=second>=RESUME_SECONDS as usize;
            let local=second%RESUME_SECONDS as usize;
            let ms = offsets[if next {
                12 + local.min(6)
            } else if local < 12 {
                local
            } else {
                let join = (JOIN_FRAMES / 60) as usize;
                join + (local - join) % (12 - join)
            }];
            for frame in 0..30 {
                let key=(next,local as i32*60+frame*2);
                let at=play+Duration::from_secs(4+second as u64)+Duration::from_micros(frame as u64*1_000_000/30);
                let shift=Duration::from_millis(ms.unsigned_abs());
                a.insert(key,at);
                b.insert(key,if ms<0 {at-shift} else {at+shift});
            }
        }
        // The first second may have been dropped on replay at one end.
        // A pre-idle sample with that frame number is not a match.
        for n in 0..30 {
            a.insert((false,n*2+1),play-Duration::from_millis(1));
            b.insert((false,n*2+1),play+Duration::from_secs(8));
        }
        delivery_delta("fixture",&a,&b,30,play,joined)
    };
    // Per-second medians from the 31-minute 1080p30 run. The late decoder
    // caught up, then led by ~295 ms before the cut and ~245 ms after it.
    let observed=[897,786,783,291,-291,-295,-296,-295,-298,-294,-293,-291,459,854,280,-251,-246,-249,-247];
    compare(observed,true).unwrap();
    // Both 10 min/480p and 31 min/720p bounced back before the old
    // 5.7 s observation ended. Extend only the final measured second.
    let ten_minutes=[945,664,663,662,58,-502,-503,-602,-605,-603,-605,283,560,559,558,559,-6,-519,-519];
    let thirty_one=[600,413,410,412,-108,-63,-257,-258,-258,-257,-257,548,842,842,841,-33,-293,-295,-295];
    for transient in [ten_minutes,thirty_one] {
        compare(transient,true).unwrap();
        let mut persistent=transient;
        persistent[12..].fill(transient[12]);
        assert!(compare(persistent,true).is_err());
    }
    for sign in [-1,1] {
        let mut drift=[650*sign;19];
        drift[12..].fill(-650*sign);
        assert!(compare(drift,true).is_err()); // same size, different sign after startup
        drift[5..].fill(-650*sign);
        assert!(compare(drift,false).is_err()); // continuously attached
        drift[5..].fill(1800*sign);
        assert!(compare(drift,true).is_err()); // wider gap even before the cut
        let mut burst=[0;19];
        burst[0]=2600*sign;
        assert!(compare(burst,true).is_err()); // startup still counts in p99
    }
}

async fn decode(tools:Tools, url:String, label:&'static str, stop:Arc<AtomicBool>,single:bool,extended:bool) -> Result<Decoded> {
    let pcm = tools.data.join(format!("{label}.pcm"));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-nostdin","-hide_banner","-loglevel","error","-xerror","-threads","2","-filter_threads","1"]);
    if url.starts_with("rtsp:") {
        cmd.args(["-rtsp_transport","tcp"]);
    } else {
        // Keep the requested start the same number of seconds from the edge.
        cmd.args(["-live_start_index",if single{"-4"}else{"-2"}]);
    }
    // Record sparse events on the demuxer's presentation clock. Do not
    // infer a lip-sync offset from the independent raw output pipe lengths.
    let video=format!("split[raw][patch];[patch]crop=32:32:iw/2-16:ih/5-16,\
        blackdetect=d=0.1:pix_th=0.6,metadata=mode=print:key=lavfi.black_end:file={label}.video:direct=1,nullsink;\
        [raw]scale=72:40:flags=area,format=rgb24");
    let audio=format!("silencedetect=n=0.155:d=0.1,\
        ametadata=mode=print:key=lavfi.silence_end:file={label}.audio:direct=1");
    cmd.current_dir(&tools.data);
    cmd.args(["-analyzeduration","1000000","-probesize","1500000","-i",&url,
        "-map","0:v:0","-vf",&video,"-threads:v","1",
        "-fps_mode","passthrough","-f","rawvideo","pipe:1",
        "-map","0:a:0","-af",&audio,"-ac","1","-ar","8000","-flush_packets","1","-f","s16le","-y"]).arg(&pcm);
    let mut child = cmd.spawn()?;
    let mut pipe = child.stdout.take().context("missing decoder stdout")?;
    let mut picture = [0;W*H*3];
    let mut seen = Decoded::default();
    let mut last = Instant::now();
    let mut finishing=None;
    loop {
        if stop.load(Ordering::Acquire) {
            // A kill exactly at a flash boundary can leave the audio
            // metadata one frame ahead of the raw video pipe. Finish in
            // the quiet part of the second, retaining every complete cue.
            let Some(Some(mark))=seen.frames.last() else{break;};
            if (!mark.second && label!="relay") || (36..=42).contains(&(mark.number%60)){break;}
            ensure!(finishing.get_or_insert_with(Instant::now).elapsed()<Duration::from_secs(4),
                "{label} could not finish between markers");
        }
        if !matches!(timeout(Duration::from_secs(12),pipe.read_exact(&mut picture)).await, Ok(Ok(_))) {
            let _ = child.start_kill();
            let output = child.wait_with_output().await?;
            bail!("{label} decode stopped after {} frames: {}",seen.frames.len(),
                String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(900)]));
        }
        let now = Instant::now();
        if !seen.frames.is_empty() { seen.worst_gap=seen.worst_gap.max((now-last).as_secs_f64()); }
        last=now;
        let mark=identify_counter(&picture,extended);
        if let Some(frame)=mark { seen.arrivals.insert((frame.second,frame.number), now); }
        seen.frames.push(mark);
    }
    child.start_kill()?;
    let output = child.wait_with_output().await?;
    ensure!(output.stderr.is_empty(),"{label} decode errors: {}",
        String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(900)]));
    Ok(seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Paced FFmpeg on the isolated Linux runner"]
async fn pause_under_encoder_pressure() -> Result<()> {
    transport_under_pressure(false).await?;
    transport_under_pressure(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Paced FFmpeg on the isolated Linux runner"]
async fn overload_and_explicit_fps_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let mut media=timed_clip(&tools,false,18).await?;
    media["fixtureSlowFps"]=json!(true);
    for automatic in [false,true] {
        let mut sandbox=Sandbox::start(&tools,1080,60).await?;
        let engine=&sandbox.engine;
        sandbox.config["autoQuality"]=json!(automatic);
        sandbox.config["videoBitrate"]=json!(4200);
        engine.configure(sandbox.config.clone()).await?;
        let mut packets=engine.subscribe_transport();
        engine.play("pressure".into(),media.clone(),0.).await?;
        let mut raw=Vec::new();
        let mut pts=Vec::new();
        let mut audio=Vec::new();
        let mut limited=None;
        let mut retry=None;
        let mut restored=None;
        let mut debt=0.0_f64;
        let start=Instant::now();
        while start.elapsed()<Duration::from_secs(22) {
            let bytes=timeout(Duration::from_secs(3),packets.recv()).await??;
            let unit=transport::elementary(&bytes).context("invalid TS in overload trial")?;
            let state=engine.status();
            if raw.is_empty() && (!unit.key || state["playback"]["busy"]!=false) { continue; }
            raw.extend_from_slice(&bytes);
            if !unit.video { audio.push(unit.pts); continue; }
            pts.push(unit.pts);
            let perf=&state["performance"];
            let active=&perf["outputProfile"];
            ensure!(state["currentId"]=="pressure" && state["rtsp"]["url"]==sandbox.rtsp
                && active["quality"]=="1080p" && active["bitrateKbps"]==4200,
                "overload replaced the source, route, bitrate or resolution");
            let elapsed=state["progress"]["elapsed"].as_f64().unwrap_or_default();
            debt=debt.max(perf["edgeLagSec"].as_f64().unwrap_or_default());
            if !automatic {
                ensure!(active["fps"]==60 && perf["quality"]["fpsLimited"]==false,"manual rate changed");
                if elapsed>=2. {break;}
            } else if active["fps"]==30 && retry.is_none() {
                ensure!(perf["quality"]["fpsLimited"]==true && elapsed<12.);
                if limited.is_none() {
                    limited=Some(elapsed);
                    // A normal settings sync must not reset CPU protection.
                    engine.configure(sandbox.config.clone()).await?;
                }else if elapsed>6.25 && elapsed>limited.unwrap()+1. {
                    retry=Some(elapsed);
                    engine.configure_selection(sandbox.config.clone(),true).await?;
                }
            } else if retry.is_some() && active["fps"]==60 {
                ensure!(perf["quality"]["fpsLimited"]==false);
                let first=*restored.get_or_insert(elapsed);
                if elapsed>first+1.5 && state["stream"]["ready"]==true {break;}
            }
        }
        sandbox.close().await?;
        let step=transport::TICKS/60;
        let gaps=pts.windows(2).map(|p|p[1]-p[0]).collect::<Vec<_>>();
        let bad=gaps.iter().filter(|&&d| d!=step && d!=2*step).count();
        let slow=gaps.iter().filter(|&&d| d==2*step).count();
        let bad_audio=audio.windows(2).filter(|p|p[1]-p[0]!=1920).count();
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-threads","1","-f","mpegts","-i","pipe:0","-an","-vf",COUNTER_FILTER,
            "-fps_mode","passthrough","-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
        let decoded=ffmpeg::collect(cmd,Some(&raw),18).await?;
        ensure!(decoded.status.success() && decoded.stdout.len()==pts.len()*24,"invalid AVC after overload");
        let numbers=decoded.stdout.chunks_exact(24).map(source_number).collect::<Option<Vec<_>>>()
            .context("missing picture number during overload")?;
        println!("FPS_GUARD auto={automatic} max_debt={debt:.3} limited={limited:?} retry={retry:?} restored={restored:?} frames={} at30={slow} bad_pts={bad} audio={} bad_audio={bad_audio}",
            pts.len(),audio.len());
        ensure!(debt>=0.25 && pts.len()>100 && audio.len()>70 && bad==0 && bad_audio==0);
        ensure!(numbers.windows(2).all(|p|(-1..=4).contains(&(p[1]-p[0]))),"source jumped during FPS recovery");
        if automatic {
            ensure!(limited.is_some() && restored.is_some() && slow>=25 && gaps.ends_with(&[step;60]));
        }else{ensure!(slow==0);}
    }
    Ok(())
}

async fn transport_under_pressure(recover:bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let mut media=fixture(&tools,false).await?;
    media["fixtureSlowPlayout"]=json!(true);
    let mut sandbox=Sandbox::start(&tools,480,30).await?;
    let engine=&sandbox.engine;
    sandbox.config["autoQuality"]=json!(false);
    engine.configure(sandbox.config.clone()).await?;
    let mut packets=engine.subscribe_transport();
    engine.play("slow".into(),media,0.).await?;
    let mut raw=Vec::new();
    let mut pts=Vec::new();
    let mut pause_at=None;
    let mut resume_at=None;
    let mut requested_at=None;
    let mut applied_ms=None;
    let start=Instant::now();
    while start.elapsed()<Duration::from_secs(14) {
        let bytes=timeout(Duration::from_secs(3),packets.recv()).await??;
        let unit=transport::elementary(&bytes).context("invalid TS while pausing")?;
        let status=engine.status();
        if raw.is_empty() && (!unit.key || status["playback"]["busy"]!=false) { continue; }
        raw.extend_from_slice(&bytes);
        if !unit.video {continue;}
        pts.push(unit.pts);
        if let Some(after)=resume_at {
            if pts.len()>=after+55 {break;}
        }else if let Some((before,_,_))=pause_at {
            if recover && status["performance"]["quality"]["handoffApplied"]==1 {
                resume_at=Some(pts.len());
                applied_ms=requested_at.map(|t:Instant|t.elapsed().as_millis());
            } else if !recover && status["playback"]["stillReady"]==true && pts.len()>=before+18
                && status["performance"]["edgeLagSec"].as_f64().unwrap_or(1.)<0.1 {
                resume_at=Some(pts.len());
                engine.resume().await?;
            }
        }else if pts.len()>=75 {
            let lag=status["performance"]["edgeLagSec"].as_f64().context("missing encoder lag")?;
            let elapsed=status["progress"]["elapsed"].as_f64().context("missing position")?;
            pause_at=Some((pts.len(),lag,elapsed));
            if recover {
                requested_at=Some(Instant::now());
                engine.recover_video(status["playback"]["revision"].as_u64().unwrap()).await?;
            } else {
                engine.pause().await?;
            }
        }
    }
    sandbox.close().await?;
    let (before,lag,progress)=pause_at.context("never reached pause")?;
    let after=resume_at.context("never reached resume")?;
    ensure!(lag>0.8 && pts.len()>=after+55,"missing encoder pressure or resumed frames");
    let mut cmd=tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-threads","1","-f","mpegts","-i","pipe:0","-an","-vf",COUNTER_FILTER,
        "-fps_mode","passthrough","-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
    let decoded=ffmpeg::collect(cmd,Some(&raw),12).await?;
    ensure!(decoded.status.success() && decoded.stdout.len()==pts.len()*24,"pause decoder failed");
    let numbers=decoded.stdout.chunks_exact(24).map(source_number).collect::<Option<Vec<_>>>()
        .context("missing picture number during pause")?;
    let largest=numbers.windows(2).map(|p|p[1]-p[0]).max().unwrap_or(0);
    let unexpected=pts.windows(2).filter(|p|p[1]-p[0]!=transport::TICKS/30).count();
    let last=numbers[before-1];
    if recover {
        let ms=applied_ms.context("replacement not applied")?;
        println!("SLOW_RESTART lag_s={lag:.3} progress={progress:.3} applied_ms={ms} max_jump_ticks={largest} bad_pts={unexpected} frames={}",pts.len());
        ensure!(unexpected==0 && largest<=4 && numbers.windows(2).all(|p|p[1]>=p[0]-1),
            "restart skipped or replayed source pictures under pressure");
        ensure!(ms<1500,"restart waited for pre-existing encoder debt");
        return Ok(());
    }
    println!("SLOW_PAUSE lag_s={lag:.3} progress={progress:.3} last_tick={last} held_tick={} max_jump_ticks={largest} bad_pts={unexpected} frames={} end_tick={}",
        numbers[after-1],pts.len(),numbers.last().unwrap());
    ensure!(numbers[after-1].abs_diff(last)<=3 && numbers.last().unwrap()-last>=60,
        "pause lost the last picture or did not resume");
    ensure!(unexpected==0 && largest<=4 && numbers.windows(2).all(|p|p[1]>=p[0]-1),
        "pause skipped or replayed source pictures under pressure");
    Ok(())
}

pub(in super::super) async fn picture_loss() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let mut media = fixture(&tools,false).await?;
    media["fixturePictureLoss"]=json!(true);
    // Verify the fault independently, using exactly the same encoder graph.
    let config=settings(4717);
    let p=profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
    let args=ffmpeg::queue(&config,&media,p,0.,ffmpeg::Features::default(),None)?;
    let mut cmd=tools.ffmpeg();
    cmd.args(args);
    let output=ffmpeg::collect(cmd,None,25).await?;
    ensure!(output.status.success(),"fixture encoder failed: {}",String::from_utf8_lossy(&output.stderr));
    let mut parser=transport::Parser::default();
    let packets=parser.read(&output.stdout)?.into_iter().chain(parser.end()?);
    let (mut video,mut last_pic,mut last_audio)=(0,0,0);
    for frame in packets {
        if frame.video { video+=1; last_pic=frame.pts; } else { last_audio=frame.pts; }
    }
    println!("PICTURE_LOSS input_frames={video} audio_only_ms={}",(last_audio-last_pic)/90);
    ensure!(video==60 && last_audio-last_pic>8*transport::TICKS);

    let sandbox=Sandbox::start(&tools,480,30).await?;
    let engine=&sandbox.engine;
    let stop=Arc::new(AtomicBool::new(false));
    let viewer=AbortOnDropHandle::new(tokio::spawn(decode(tools.clone(),
        format!("{}/live.m3u8",sandbox.base),"fault",stop.clone(),false,false)));
    let segments=AbortOnDropHandle::new(tokio::spawn(Observer::watch_until(sandbox.base.clone(),25,Some(stop.clone()))));
    sleep(Duration::from_secs(2)).await;
    engine.play("fault".into(),media,0.).await?;
    let state=wait_for(engine,"automatic picture recovery",12,|s|
        s["progress"]["elapsed"].as_f64().unwrap_or(0.)>9.).await?;
    stop.store(true,Ordering::Release);
    let q=&state["performance"]["quality"];
    println!("PICTURE_LOSS recovery={q}");
    ensure!(q["videoGaps"]==1 && q["videoRepairs"]==1 && q["handoffApplied"]==1
        && q["waitingForVideo"]==false && q["manualRestarts"]==0);
    ensure!(state["currentId"]=="fault" && state["rtsp"]["url"]==sandbox.rtsp);
    let received=viewer.await??;
    let seen=segments.await??;
    seen.detail("picture-loss");
    seen.cadence("picture-loss",30)?;
    let initial=received.frames.iter().position(Option::is_some).context("no decoded source")?;
    let run=&received.frames[initial..];
    let gap=run.iter().position(Option::is_none).context("no cover")?;
    let back=gap+run[gap..].iter().position(Option::is_some).context("no picture after cover")?;
    let first=run[0].unwrap().number;
    let resumed=run[back].unwrap().number;
    ensure!(run.len()>=back+60 && run[back..].iter().all(Option::is_some),"failed to sustain recovered frames");
    ensure!(gap==60 && (back-gap)<75 && (resumed-first-back as i32*2).abs()<=3,
        "picture replay or skip: start={first} gap={gap} back={back} frame={resumed}");
    let audio=fs::read(tools.data.join("fault.pcm"))?;
    let lo=(initial+gap-10)*RATE/30*2;
    let hi=(initial+back+12)*RATE/30*2;
    let mut bad=0;
    for block in audio.get(lo..hi).context("missing sound across the cut")?.chunks_exact(RATE/10) {
        let tone=block.chunks_exact(2).map(|p|i16::from_le_bytes([p[0],p[1]])).collect::<Vec<_>>();
        let rises=tone.windows(2).filter(|s|s[0]<0 && s[1]>=0).count();
        if !(28..=34).contains(&rises) || !tone.iter().any(|&v|v>100) { bad+=1; }
    }
    println!("PICTURE_LOSS restored_at={resumed} cover_ms={} bad_audio_50ms={bad}",(back-gap)*1000/30);
    ensure!(bad==0,"interrupted tone");
    sandbox.close().await
}

pub(in super::super) async fn run() -> Result<()> {
    if std::env::var("VRCAST_SEGMENT_TRIAL").as_deref()!=Ok("1") {
        return scenario(false).await;
    }
    let mut failures=Vec::new();
    for (index,trial) in [false,true,true,false].into_iter().enumerate(){
        println!("SEGMENT_AB trial={index} single_gop={trial}");
        if let Err(e)=scenario(trial).await{failures.push(format!("trial {index}: {e:#}"));}
    }
    ensure!(failures.is_empty(),"{}",failures.join(" | "));
    Ok(())
}

// A busy 1080p60 host may already have switched to a cheaper encoder
// preset. Count this click and its completed IDR relative to the last
// settled state. A previous automatic cut alone is not a manual recovery.
fn manual_cut_completed(before: &Value, after: &Value) -> bool {
    let old = &before["performance"]["quality"];
    let new = &after["performance"]["quality"];
    let advanced_once = |key: &str| {
        old[key].as_u64().and_then(|n| n.checked_add(1))
            .is_some_and(|expected| new[key].as_u64() == Some(expected))
    };
    before["playback"]["busy"] == false && after["playback"]["busy"] == false
        && before["currentId"] == "resumed" && after["currentId"] == before["currentId"]
        && advanced_once("manualRestarts") && advanced_once("handoffApplied")
        && old["handoffDeferred"].as_u64().is_some()
        && new["handoffDeferred"] == old["handoffDeferred"]
}

#[test]
fn manual_restart_counts_only_a_new_cut_after_automatic_load_shedding() {
    let state = |cuts: u64, manual: u64, busy: bool| json!({
        "currentId":"resumed","playback":{"busy":busy},
        "performance":{"quality":{"handoffApplied":cuts,"manualRestarts":manual,"handoffDeferred":0}}
    });
    for prior in [0, 1, 2] {
        let before = state(prior, 0, false);
        assert!(manual_cut_completed(&before, &state(prior+1, 1, false)));
        assert!(!manual_cut_completed(&before, &before));
        assert!(!manual_cut_completed(&before, &state(prior, 1, false)));
        assert!(!manual_cut_completed(&before, &state(prior+1, 0, false)));
        assert!(!manual_cut_completed(&before, &state(prior+1, 1, true)));
        assert!(!manual_cut_completed(&before, &state(prior+2, 1, false)));
        let mut wrong = state(prior+1, 1, false);
        wrong["currentId"] = json!("other");
        assert!(!manual_cut_completed(&before, &wrong));
        let mut deferred = state(prior+1, 1, false);
        deferred["performance"]["quality"]["handoffDeferred"] = json!(1);
        assert!(!manual_cut_completed(&before, &deferred));
    }
}

async fn scenario(single:bool) -> Result<()> {
    let idle = std::env::var("VRCAST_IDLE_SECONDS").ok()
        .and_then(|s|s.parse::<u64>().ok()).unwrap_or(12).clamp(10,4200);
    let height = match std::env::var("VRCAST_IDLE_HEIGHT").as_deref() {
        Ok("480")=>480, Ok("1080")=>1080, _=>720,
    };
    let fps = if matches!(idle,1200|3600) || idle==12 && height==1080 { 60 } else { 30 };
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let alternate=std::env::var("VRCAST_ALTERNATE_HEADERS").as_deref()==Ok("1");
    let mut a = timed_clip(&tools,false,RESUME_SECONDS).await?;
    if alternate {a["fixtureAlternateHeaders"]=json!(true);}
    let b = timed_clip(&tools,true,RESUME_SECONDS).await?;
    let mut sandbox = Sandbox::start(&tools,height,fps).await?;
    let rate=profile::Profile::from_settings(&sandbox.config,profile::Encoder::Cpu,profile::Limits::default()).bitrate;
    let link=(rate+300)*8/5;
    sandbox.config["outputMode"]=json!("tunnel");
    sandbox.config["tunnelBudgetKbps"]=json!(rate.max(4500));
    sandbox.config["tunnelStartOffset"]=json!(2.5);
    let engine = &sandbox.engine;
    if single { engine.state.hls.trial_single_gop(); }
    engine.configure(sandbox.config.clone()).await?;
    let stop = Arc::new(AtomicBool::new(false));
    // Both FFmpeg processes keep the same public-facing address, including
    // the late join. Only the local relay injects jitter and body pacing.
    let edge=tunnel::Edge::new(&sandbox.base,link,45).await?;
    let playlist=edge.playlist();
    let connect = |label,url,late|AbortOnDropHandle::new(tokio::spawn(viewer(
        tools.clone(),url,label,stop.clone(),fps as usize,idle,late,single)));
    let hls = connect("hls",playlist.clone(),false);
    let rtsp = connect("tcp",sandbox.rtsp.clone(),false);
    let observer = AbortOnDropHandle::new(tokio::spawn(Observer::watch_until(
        sandbox.base.clone(),idle+90,Some(stop.clone()))));
    sleep(Duration::from_secs(3)).await;
    let sample=||AbortOnDropHandle::new(tokio::spawn(observe_delivery(
        engine.subscribe_transport(),Instant::now(),5)));
    let pressure=Pressure::new();
    let cold=sample();
    engine.play("initial".into(),a.clone(),0.).await?;
    // A real stop can fall between the start of an AAC packet and the
    // corresponding picture (e.g. picture 376 / 60, cue at 6.300 s). Cut
    // between flashes, after the entire 6.30–6.45 s marker has been sent.
    // Keep strict one-to-one pairing and rate checks on all three clients.
    let first=wait_for(engine,"initial frames",10,|s|s["progress"]["elapsed"].as_f64().unwrap_or(0.)>=6.55).await?;
    println!("RESUME stop_source_s={}",first["progress"]["elapsed"]);
    engine.stop().await?;
    drop(pressure);
    let start = Instant::now();
    println!("RESUME idle_s={idle} profile={height}p{fps} bitrate={rate} same URLs, continuous TCP, simulated HLS {link}kbps delay=45..255ms, direct segment observer");
    while start.elapsed().as_secs()<idle {
        sleep(Duration::from_secs(1)).await;
        if observer.is_finished() || hls.is_finished() || rtsp.is_finished() {
            if observer.is_finished() { observer.await??; }
            if hls.is_finished() { hls.await??; }
            if rtsp.is_finished() { rtsp.await??; }
            bail!("a viewer exited during standby at {:.1}s",start.elapsed().as_secs_f64());
        }
        let status = engine.status();
        ensure!(status["rtsp"]["url"]==sandbox.rtsp && status["stream"]["ready"]==true
            && status["rtsp"]["live"]==true,"link changed or expired during standby");
    }
    let pressure=Pressure::new();
    let warm=sample();
    let play=Instant::now();
    engine.play("resumed".into(),a,0.).await?;
    engine.queue_next("other".into(),b).await?;
    wait_for(engine,"resume",10,|s|s["progress"]["elapsed"].as_f64().unwrap_or(0.)>2.).await?;
    let late = connect("late",playlist,true);
    let before = wait_for(engine,"restart point",6,|s|s["progress"]["elapsed"].as_f64().unwrap_or(0.)>5.
        && s["currentId"]=="resumed" && s["playback"]["busy"]==false).await?;
    let restart=sample();
    engine.recover_video(before["playback"]["revision"].as_u64().unwrap()).await?;
    let recovered = wait_for(engine,"replacement IDR",5,|s|manual_cut_completed(&before,s)).await?;
    println!("RESUME manual_cut before={} after={} clicks={}",
        before["performance"]["quality"]["handoffApplied"],
        recovered["performance"]["quality"]["handoffApplied"],
        recovered["performance"]["quality"]["manualRestarts"]);
    ensure!(recovered["currentId"]=="resumed" && recovered["rtsp"]["url"]==sandbox.rtsp);
    wait_for(engine,"queued successor",u64::from(RESUME_SECONDS)*2,|s|s["currentId"]=="other"
        && s["progress"]["elapsed"].as_f64().unwrap_or(0.)>f64::from(RESUME_SECONDS)-3.).await?;
    let status=engine.status();
    let profile=&status["performance"]["outputProfile"];
    ensure!(profile["fps"]==fps && profile["quality"]==format!("{height}p") && profile["bitrateKbps"]==rate,
        "profile changed during the test: {profile}");
    println!("RESUME quality={} peak_lag_s={}",status["performance"]["quality"],status["performance"]["maxLiveLatencySec"]);
    ensure!(status["rtsp"]["url"]==sandbox.rtsp && status["rtsp"]["live"]==true);
    stop.store(true,Ordering::Release);
    drop(pressure);
    let mut failures = Vec::new();
    let mut clients=Vec::new();
    for job in [hls,rtsp,late] {
        match job.await? {
            Ok(arrivals)=>clients.push(arrivals),
            Err(error)=>failures.push(format!("{error:#}")),
        }
    }
    for (name,job) in [("cold",cold),("resumed",warm),("restart",restart)] {
        let [picture,sound]=job.await??;
        picture.describe(name,"video");
        sound.describe(name,"audio");
        if picture.peak.0>=0.65 || sound.peak.0>=0.65 { failures.push(format!("{name} producer stalled")); }
    }
    let segments=observer.await??;
    let [lists,chunks]=edge.requests();
    println!("SEGMENT_AB single_gop={single} playlist_requests={lists} segment_requests={chunks} total={}",lists+chunks);
    segments.detail("resume");
    segments.cadence("resume",fps)?;
    // In the alternate scenario only A has a different decoder contract.
    // Expect standby -> A -> standby -> A -> B. Recovery must not add one.
    let expected=if alternate {4}else{0};
    ensure!(segments.header_changes==expected,
        "expected {expected} SPS/PPS changes across standby, resume, recovery and next source");
    sandbox.close().await?;
    ensure!(failures.is_empty(),"{}",failures.join(" | "));
    for (i,label) in ["HLS","RTSP","late_HLS"].into_iter().enumerate() {
        playout(label,&clients[i],play,i==2)?;
    }
    delivery_delta("HLS-late_HLS",&clients[0],&clients[2],fps,play,true)?;
    delivery_delta("RTSP-HLS",&clients[1],&clients[0],fps,play,false)?;
    Ok(())
}
