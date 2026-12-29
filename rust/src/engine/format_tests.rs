//! Synthetic, seekable inputs with independent media clocks. Validate the
//! source layout first. A passing result requires matching decoded markers,
//! not merely monotonically increasing timestamps in the container.

use super::*;

#[derive(Clone,Copy,PartialEq,Eq)]
enum Layout { Together, AudioLater, AudioShort, VideoLater, Silent, Sound, Split }

#[derive(Clone,Copy)]
struct Case {
    name:&'static str,
    hz:u32,
    channels:u8,
    pcm:&'static str,
    fps:&'static str,
    layout:Layout,
    tempo:f64,
}

impl Case {
    async fn prepare(self, tools:&Tools, original:&Path) -> Result<Value> {
        let path = original.with_file_name(format!("{}.mkv",self.name));
        let clip = || json!({"combinedUrl":path,"cached":true,"duration":6.,
            "hasAudio":self.layout!=Layout::Silent,"hasVideo":self.layout!=Layout::Sound});
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).arg("-i").arg(original);
        if !matches!(self.layout,Layout::Sound|Layout::Split) {
            let trim = if self.layout==Layout::VideoLater {",trim=start_frame=4"} else {""};
            cmd.args(["-map","0:v:0","-vf",&format!("fps={}{}",self.fps,trim),
                "-fps_mode","passthrough","-c:v","libx264","-preset","ultrafast",
                "-threads","2","-bf","0","-g","15"]);
        }
        if self.layout!=Layout::Silent {
            let trim = match self.layout {
                Layout::AudioLater => "atrim=start=0.16,",
                Layout::AudioShort => "atrim=end=5.65,",
                _ => "",
            };
            let surround = if self.channels==6 {
                ",pan=5.1|FL=c0|FR=c1|FC=c0|LFE=c1|BL=c0|BR=c1"
            } else {""};
            cmd.args(["-map","0:a:0","-af",&format!("{trim}aresample={}{}",self.hz,surround),
                "-ac",&self.channels.to_string(),"-ar",&self.hz.to_string(),"-c:a",self.pcm]);
        }
        cmd.arg("-y").arg(&path);
        let source = ffmpeg::collect(cmd,None,22).await?;
        ensure!(source.status.success(),"{} input fixture failed",self.name);
        let mut probe=ffmpeg::command(tools.path("ffprobe"));
        probe.args(["-v","error","-show_entries","stream=codec_type,sample_rate,channels,start_time",
            "-of","json","-i"]).arg(&path);
        let output=ffmpeg::collect(probe,None,6).await?;
        ensure!(output.status.success());
        let meta:Value=serde_json::from_slice(&output.stdout)?;
        let streams=meta["streams"].as_array().context("no streams")?;
        let audio=streams.iter().find(|t|t["codec_type"]=="audio");
        let video=streams.iter().find(|t|t["codec_type"]=="video");
        ensure!(video.is_some() == !matches!(self.layout,Layout::Sound|Layout::Split));
        ensure!(audio.is_some() == (self.layout!=Layout::Silent));
        if let Some(a)=audio {
            ensure!(a["sample_rate"]==self.hz.to_string() && a["channels"]==self.channels);
            if self.layout==Layout::AudioLater {
                ensure!(profile::number(&a["start_time"],0.)>0.14,"audio offset missing");
            }
        }
        if let Some(v)=video && self.layout==Layout::VideoLater {
            ensure!(profile::number(&v["start_time"],0.)>0.11,"picture offset missing");
        }
        if self.layout==Layout::Split {
            Ok(json!({"videoUrl":original,"audioUrl":path,"duration":6.,"hasAudio":true,"hasVideo":true}))
        } else {
            Ok(clip())
        }
    }

    async fn run(self, tools:&Tools, original:&Path, features:ffmpeg::Features) -> Result<()> {
        let media=self.prepare(tools,original).await?;
        let mut cfg=settings(4717);
        cfg["playbackSpeed"]=json!(self.tempo);
        let profile=profile::Profile::from_settings(&cfg,profile::Encoder::Cpu,profile::Limits::default());
        let args=ffmpeg::queue(&cfg,&media,profile,0.,features,None)?;
        let mut cmd=tools.ffmpeg();
        cmd.args(args);
        let encoded=ffmpeg::collect(cmd,None,28).await?;
        ensure!(encoded.status.success(),"failed to encode {}",self.name);
        let mut parser=transport::Parser::default();
        let mut units=parser.read(&encoded.stdout)?;
        units.extend(parser.end()?);
        let first = units.iter().position(|f| f.key).context("no keyframe")?;
        let mut audio=None;
        let mut video=None;
        for frame in &units[first..] {
            let (last,step) = if frame.video {(&mut video,profile.frame_ticks())}
                else {(&mut audio,transport::AUDIO_TICKS)};
            if let Some(previous)=last.replace(frame.pts) {
                ensure!(frame.pts-previous==step,"irregular output clock for {}",self.name);
            }
        }
        let audio=audio.context("missing audio clock")?;
        let video=video.context("missing picture clock")?;
        let actual=(video-units[first].pts) as f64/transport::TICKS as f64;
        if self.layout==Layout::AudioShort {
            let count=units[first..].iter().filter(|f| f.video).count();
            ensure!(count==180,"short audio truncated the picture to {count} frames");
        }
        ensure!((audio-video).abs()<transport::TICKS/8,"tail desync in {}",self.name);
        ensure!((actual-6./self.tempo).abs()<0.20,"wrong duration {}: {actual:.3}",self.name);
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-loglevel","info","-nostats","-threads","1","-f","mpegts","-i","pipe:0"]);
        detectors(&mut cmd);
        let decoded=ffmpeg::collect(cmd,Some(&encoded.stdout),15).await?;
        ensure!(decoded.status.success(),"decoder failed");
        let (flashes,tones) = markers(&decoded.stderr);
        let offsets=flashes.iter().zip(&tones).map(|(v,a)|(a-v)*1000.).collect::<Vec<_>>();
        let peak=offsets.iter().map(|v|v.abs()).fold(0.,f64::max);
        let growth=offsets.last().copied().unwrap_or_default()-offsets.first().copied().unwrap_or_default();
        println!("FORMAT {} hz={} channels={} codec={} tempo={} length_s={actual:.3} flashes={} tones={} peak_ms={peak:.2} growth_ms={growth:.2} offsets_ms={offsets:.1?}",
            self.name,self.hz,self.channels,self.pcm,self.tempo,flashes.len(),tones.len());
        ensure!(flashes.len()==if self.layout==Layout::Sound {0}else{6},"wrong flash count {flashes:.3?}");
        ensure!(tones.len()==if self.layout==Layout::Silent {0}else{6},"wrong tone count {tones:.3?}");
        ensure!(peak<80. && growth.abs()<60., "decoded A/V drift {offsets:.1?}");
        Ok(())
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Origin { Local, SlowRange, RefuseRange, StalledRange }

/// Monotonic PTS are insufficient here. An encoder that starts at the old
/// playback position will repeat a portion of the picture and soundtrack.
/// Decode markers from the complete outgoing TS through the successor.
async fn switches(tools:&Tools,file:&Path,delays:[u64;3],origin:Origin) -> Result<()> {
    let mut sandbox=Sandbox::start(tools,480,30).await?;
    let engine=&sandbox.engine;
    let local=json!({"combinedUrl":file,"cached":true,"duration":6.,"hasAudio":true,"hasVideo":true});
    let behavior=OriginBehavior::default();
    let (media,_server)=if origin==Origin::Local {
        (local.clone(),None)
    } else {
        let (mut media,server)=clip_server(file,behavior.clone()).await?;
        // Make FFmpeg open independent video and audio connections against
        // the same known source. Both require the fixture's HTTP headers.
        let url=media["videoUrl"].as_str().context("missing HTTP video")?;
        media["audioUrl"]=json!(format!("{url}?track=sound"));
        (media,Some(server))
    };
    let deferred=matches!(origin,Origin::RefuseRange|Origin::StalledRange);
    let expected=if deferred {1}else{3};
    let rates=if origin==Origin::Local {[2100;3]} else {[2100,1800,2300]};
    let sidecar=file.with_extension("srt");
    let late_open=delays==[0,2500,0];
    let end=if late_open {6}else{5};
    fs::write(&sidecar,format!("1\n00:00:01,000 --> 00:00:0{end},000\nVRCast\n\n"))?;
    let mut marked=media.clone();
    marked["subtitle"]=json!({"kind":"external","path":sidecar});
    let mut frames=engine.subscribe_transport();
    engine.play("clock".into(),media.clone(),0.).await?;
    engine.queue_next("tail".into(),local).await?;
    let mut raw=Vec::new();
    let mut edits=0;
    let mut switches=0;
    let mut previous=None;
    let mut requests=Vec::new();
    let mut applied=Vec::new();
    let mut delays_seen=0;
    let mut pending_attempts=0;
    let mut pictures=0;
    let start=Instant::now();
    loop {
        let bytes=timeout(Duration::from_secs(2),frames.recv()).await
            .with_context(||format!("no packet after {pictures} frames edits={edits} switches={switches}"))??;
        let status=engine.status();
        ensure!(status["stream"]["error"]=="","switch failed: {}",status["stream"]["error"]);
        ensure!(status["running"]==true,"unexpected end of handoff source");
        let unit=transport::elementary(&bytes).context("invalid TS during replacement")?;
        let ready=status["playback"]["busy"]==false;
        if raw.is_empty() && (!unit.key || !ready) { continue; }
        if unit.video && let Some(last)=previous.replace(unit.pts) {
            ensure!(unit.pts-last==transport::TICKS/30,"video PTS jump of {} ticks",unit.pts-last);
        }
        raw.extend_from_slice(&bytes);
        pictures+=usize::from(unit.video);
        ensure!(start.elapsed()<Duration::from_secs(10) && raw.len()<10*1024*1024,"unbounded playback");
        if !ready { continue; }
        let t=status["progress"]["elapsed"].as_f64().context("missing clock")?;
        let perf=&status["performance"];
        let quality=&perf["quality"];
        if status["currentId"]=="tail" {
            ensure!(perf["outputProfile"]["bitrateKbps"]==rates[expected-1],
                "successor bitrate {} expected {} at {pictures} frames, edits={edits} applied={applied:?}",
                perf["outputProfile"]["bitrateKbps"],rates[expected-1]);
            if t>=0.65 { break; }
            continue;
        }
        if edits>switches {
            println!("HANDOFF_SETTLED origin={origin:?} edit={edits} frames={pictures} t={t:.3} rate={} applied={} deferred={} retries={} ready_ms={}",
                perf["outputProfile"]["bitrateKbps"],quality["handoffApplied"],quality["handoffDeferred"],
                quality["handoffRetries"],quality["handoffReadyMs"]);
            if deferred {
                ensure!(quality["handoffApplied"]==0 && quality["handoffDeferred"]==1
                    && perf["outputProfile"]["bitrateKbps"]==1500 && perf["pendingProfile"]==true,
                    "unavailable HTTP seek interrupted or replaced the original stream");
            } else {
                ensure!(quality["handoffApplied"]==edits && quality["handoffDeferred"]==0,
                    "replacement was never published");
                ensure!(perf["outputProfile"]["bitrateKbps"]==rates[edits-1],"bitrate change was lost");
            }
            let retries=quality["handoffRetries"].as_u64().unwrap_or_default();
            if retries>pending_attempts {delays_seen+=1;}
            pending_attempts=retries;
            applied.push((pictures,t));
            switches=edits;
        }
        let start=if origin==Origin::StalledRange {3.55} else {1.55};
        if edits>=expected || t<start+edits as f64 {continue;}
        requests.push((pictures,t));
        println!("HANDOFF_REQUEST origin={origin:?} edit={} frames={pictures} t={t:.3} rate={} delay_ms={}",
            edits+1,rates[edits],delays[edits]);
        sandbox.config["fixtureHandoffDelayMs"]=json!(delays[edits]);
        if edits==0 {
            match origin {
                Origin::SlowRange=>behavior.delay_next_ms.store(470,Ordering::Release),
                Origin::StalledRange=>behavior.delay_next_ms.store(5500,Ordering::Release),
                Origin::RefuseRange=>behavior.reject.store(true,Ordering::Release),
                Origin::Local=>{}
            }
        }
        sandbox.config["videoBitrate"]=json!(rates[edits]);
        engine.configure(sandbox.config.clone()).await?;
        match (origin,edits) {
            (Origin::Local,1) => engine.replace_tracks("clock".into(),marked.clone()).await?,
            (Origin::Local,2) => engine.replace_tracks("clock".into(),media.clone()).await?,
            _ => {},
        }
        ensure!(engine.status()["playback"]["busy"]==true,
            "replacement not scheduled at t={t:.3} frames={pictures} edits={edits} applied={applied:?}");
        edits+=1;
    }
    sandbox.close().await?;
    println!("HANDOFF origin={origin:?} injected_ms={delays:?} requests_frame_s={requests:.3?} settled_frame_s={applied:.3?} stale_rejected={pending_attempts} deferred={deferred}");
    ensure!(switches==expected,"only {switches} changes processed");
    ensure!(delays_seen>=delays.iter().filter(|ms|**ms>0).count(),"delayed handoff not exercised");
    ensure!(behavior.delay_next_ms.load(Ordering::Acquire)==0,"HTTP delay not exercised");
    if origin==Origin::SlowRange {ensure!(pending_attempts>0,"slow HTTP IDR was not rejected");}
    if origin==Origin::RefuseRange {ensure!(behavior.rejected.load(Ordering::Acquire)>0,"no rejected GET");}
    let mut cmd=tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-loglevel","info","-nostats","-threads","1","-f","mpegts","-i","pipe:0"]);
    detectors(&mut cmd);
    let decoded=ffmpeg::collect(cmd,Some(&raw),15).await?;
    ensure!(decoded.status.success(),"handoff decoder failed");
    let (flashes,tones)=markers(&decoded.stderr);
    let error=|list:&[f64]|list.windows(2).map(|p|(p[1]-p[0]-1.).abs()*1000.).fold(0.,f64::max);
    let skew=flashes.iter().zip(&tones).map(|(v,a)|(a-v).abs()*1000.).fold(0.,f64::max);
    println!("HANDOFF edits={switches} flashes_s={flashes:.3?} tones_s={tones:.3?} video_delta_ms={:.2} audio_delta_ms={:.2} peak_av_ms={skew:.2}",
        error(&flashes),error(&tones));
    let mut cmd=tools.ffmpeg();
    cmd.args(ffmpeg::base()).args(["-threads","1","-f","mpegts","-i","pipe:0","-an","-vf",COUNTER_FILTER,
        "-fps_mode","passthrough","-threads","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
    let decoded=ffmpeg::collect(cmd,Some(&raw),12).await?;
    ensure!(decoded.status.success() && decoded.stdout.len()==pictures*24,"handoff picture decode");
    let numbers=decoded.stdout.chunks_exact(24).map(source_number).collect::<Option<Vec<_>>>()
        .context("missing frame number on a handoff")?;
    let mismatches=numbers.iter().enumerate().filter(|(index,number)|**number!=(*index%180) as i32)
        .collect::<Vec<_>>();
    println!("HANDOFF frames={} mismatches={} first_errors={:?} boundary={:?}",
        numbers.len(),mismatches.len(),&mismatches[..mismatches.len().min(8)],
        &numbers[175.min(numbers.len())..185.min(numbers.len())]);
    // Include the first marker of the successor. Collect both diagnostics
    // before enforcing either check, with no trimming around the boundary.
    ensure!(flashes.len()==7 && tones.len()==7,"missing or repeated handoff marker");
    ensure!(error(&flashes)<67. && error(&tones)<67. && skew<80.,"handoff repeated or skipped content");
    ensure!(numbers.len()>=195 && mismatches.is_empty(),"lost, repeated or shifted source frame");
    if late_open {
        // The left half is black except for known flashes. Verify real
        // glyphs after the retry and their removal before the next item.
        let mut cmd=tools.ffmpeg();
        cmd.args(ffmpeg::base()).args(["-threads","1","-f","mpegts","-i","pipe:0","-an",
            "-vf","crop=112:96:iw/2-124:ih-96,format=gray","-fps_mode","passthrough",
            "-threads","1","-f","rawvideo","pipe:1"]);
        let out=ffmpeg::collect(cmd,Some(&raw),12).await?;
        ensure!(out.status.success() && out.stdout.len()==pictures*112*96,"subtitle pixel decode");
        let visible=out.stdout.chunks_exact(112*96).enumerate()
            .filter(|(index,frame)| !(9..=13).contains(&(index%30))
                && frame.iter().filter(|&&v|v>160).take(16).count()==16)
            .map(|(index,_)|index).collect::<Vec<_>>();
        println!("HANDOFF_SUBTITLE visible_frames={} first={:?} last={:?}",visible.len(),visible.first(),visible.last());
        ensure!(visible.len()>=3 && visible.iter().all(|&n|(84..176).contains(&n)),
            "late subtitle was not added and then removed: {visible:?}");
    }
    Ok(())
}

pub(crate) async fn check() -> Result<()> {
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    cadence_trial(&tools).await?;
    let file=dir.path().join("base.mp4");
    timed_fixture(&tools,&file).await?;
    let features=ffmpeg::Features::detect(&tools).await;
    let base=Case{name:"baseline",hz:48000,channels:2,pcm:"pcm_s16le",fps:"30",layout:Layout::Together,tempo:1.};
    let cases=[
        Case{name:"half",tempo:0.5,..base},
        Case{name:"fast",tempo:1.25,..base},
        Case{name:"double",tempo:2.,..base},
        base,
        Case{name:"late-audio",hz:44100,channels:1,layout:Layout::AudioLater,..base},
        Case{name:"late-video",hz:32000,pcm:"pcm_s24le",fps:"25",layout:Layout::VideoLater,..base},
        Case{name:"surround",hz:96000,channels:6,pcm:"pcm_f32le",fps:"24000/1001",..base},
        Case{name:"split",hz:44100,layout:Layout::Split,..base},
        Case{name:"no-video",hz:22050,channels:1,layout:Layout::Sound,..base},
        Case{name:"no-audio",fps:"30000/1001",layout:Layout::Silent,..base},
        Case{name:"short-audio",layout:Layout::AudioShort,..base},
    ];
    let mut failures=Vec::new();
    for batch in cases.chunks(3) {
        let futures=batch.iter().map(|case|case.run(&tools,&file,features));
        for (case,result) in batch.iter().zip(futures_util::future::join_all(futures).await) {
            if let Err(reason)=result {
                println!("FORMAT {} failed {reason:#}",case.name);
                failures.push(case.name);
            }
        }
    }
    // Collect handoff diagnostics even when an independent format failed.
    for (origin,delays) in [
        (Origin::Local,[0,0,0]),(Origin::Local,[450,0,0]),(Origin::Local,[0,800,0]),
        // Recreate the observed first-use subtitle stall. The warm retry
        // and a second track edit must both fit before the same 6 s EOF.
        (Origin::Local,[0,1417,0]),
        // A 2.5 s first open used to run into the successor's preroll
        // deadline without ever trying a fresh cut on the local clip.
        (Origin::Local,[0,2500,0]),
        (Origin::SlowRange,[0;3]),(Origin::RefuseRange,[0;3]),(Origin::StalledRange,[0;3]),
    ] {
        if let Err(error)=switches(&tools,&file,delays,origin).await {
            println!("HANDOFF {origin:?} {delays:?} failed {error:#}");
            failures.push("handoff");
        }
    }
    ensure!(failures.is_empty(),"format or handoff failures: {failures:?}");
    Ok(())
}
