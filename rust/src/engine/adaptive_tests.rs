//! Change the same quality presets exposed by the UI while two decoders
//! stay attached to the original HLS and RTSP URLs.
use super::*;

const PLAY_TIME: &str = "10";
const STAGES: [(&str, i32); 3] = [("1920x1080", 1), ("1280x720", 2), ("1920x1080", 1)];

fn preset(config: &mut Value, id: &str) -> Result<()> {
    let patch = crate::model::Quality::patch(id).context("unknown quality preset")?;
    config.as_object_mut().context("missing settings")?
        .extend(patch.as_object().context("invalid quality preset")?.clone());
    Ok(())
}

fn elapsed(status: &Value) -> f64 {
    status["progress"]["elapsed"].as_f64().unwrap_or_default()
}

async fn late_viewer(tools:Tools, url:String, expected:&'static str) -> Result<()> {
    let mut cmd=tools.ffmpeg();
    cmd.args(["-nostdin","-hide_banner","-loglevel","info","-nostats","-threads","1",
        "-filter_threads","1","-rtsp_transport","tcp","-analyzeduration","200000",
        "-probesize","1500000","-i",&url,"-map","0:v:0","-an","-frames:v","1",
        "-vf","showinfo=checksum=0,scale=72:40:flags=area,format=rgb24",
        "-threads:v","1","-f","rawvideo","pipe:1"]);
    let out=ffmpeg::collect(cmd,None,8).await?;
    let log=String::from_utf8_lossy(&out.stderr);
    let size=log.lines().filter(|l|l.contains("Parsed_showinfo_")).find_map(|s|field(s,"s:"));
    ensure!(out.status.success() && out.stdout.len()==W*H*3 && size==Some(expected),
        "late RTSP expected {expected}, decoded={size:?} bytes={}",out.stdout.len());
    let mark=identify(&out.stdout).context("late RTSP picture invalid")?;
    ensure!(!mark.second);
    println!("LIVE_PROFILE late_rtsp={expected} frame={}",mark.number);
    Ok(())
}

async fn switch_live(sandbox: &mut Sandbox, tools:&Tools, hls: &str) -> Result<()> {
    let engine = &sandbox.engine;
    // Change the delivery decision, with no external target and enough
    // measured capacity to keep the very same x264 profile. Both clients
    // stay on our local test endpoints throughout this and the real edits.
    let before=engine.status();
    sandbox.config["tunnelBudgetKbps"]=json!(8500);
    sandbox.config["remoteBudgetKbps"]=json!(8500);
    for mode in ["tunnel","remote","local"] {
        sandbox.config["outputMode"]=json!(mode);
        engine.configure(sandbox.config.clone()).await?;
        let current=engine.status();
        ensure!(current["playback"]["revision"]==before["playback"]["revision"]
            && current["playback"]["busy"]==false && current["performance"]["pendingProfile"]==false
            && current["currentId"]=="switch" && current["localPlaybackUrl"]==hls
            && current["rtsp"]["url"]==sandbox.rtsp && elapsed(&current)>=elapsed(&before),
            "route-only {mode} edit reopened or replaced the active source");
        println!("LIVE_ROUTE mode={mode} same_producer=true time_s={:.3}",elapsed(&current));
        sleep(Duration::from_millis(100)).await;
    }
    let mut late=Vec::new();
    let mut after = 2.7;
    for (i, (id, height, fps)) in [("auto", "720p", 30), ("max", "1080p", 60)].into_iter().enumerate() {
        wait_for(engine, "on-air quality change", 8, |s| s["currentId"] == "switch" && elapsed(s) > after).await?;
        preset(&mut sandbox.config, id)?;
        engine.configure(sandbox.config.clone()).await?;
        let switching=engine.status();
        ensure!(switching["stream"]["ready"]==false && switching["stream"]["serving"]==true
            && switching["stream"]["state"]=="switching",
            "live change withdrew the working link or prematurely advertised the new profile: {}",switching["stream"]);
        let applied = wait_for(engine, "quality change applied on IDR", 6, |s| {
            let p = &s["performance"]["outputProfile"];
            s["playback"]["busy"] == false && p["fps"] == fps && p["quality"] == height
                && s["performance"]["quality"]["handoffApplied"] == (i + 1) as u64
        }).await?;
        ensure!(applied["currentId"] == "switch" && elapsed(&applied) >= after,
            "quality change restarted or replaced the source");
        ensure!(applied["localPlaybackUrl"] == hls && applied["rtsp"]["url"] == sandbox.rtsp,
            "quality change replaced the playback URL");
        println!("LIVE_PROFILE applied={height}/{fps} source_s={:.3}", elapsed(&applied));
        late.push(AbortOnDropHandle::new(tokio::spawn(late_viewer(
            tools.clone(),sandbox.rtsp.clone(),STAGES[i+1].0))));
        after = elapsed(&applied) + 2.0;
    }
    for join in late {join.await??;}
    Ok(())
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace().find_map(|value| value.strip_prefix(key)).filter(|value| !value.is_empty())
}

async fn viewer(tools: Tools, url: String, label: &'static str) -> Result<()> {
    let pcm = tools.data.join(format!("profile-{label}.pcm"));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "info", "-nostats", "-xerror",
        "-threads", "2", "-filter_threads", "1"]);
    if label == "rtsp" {
        cmd.args(["-rtsp_transport", "tcp"]);
    } else {
        cmd.args(["-live_start_index", "-2"]);
    }
    // Measure the native decoder output before resizing to a fixed-size pipe.
    // Each subprocess gets exactly one input connection and decodes both tracks.
    cmd.args(["-analyzeduration", "1000000", "-probesize", "1500000", "-i", &url,
        "-map", "0:v:0", "-vf", "showinfo=checksum=0,scale=72:40:flags=area,format=rgb24",
        "-threads:v", "1", "-fps_mode", "passthrough", "-t", PLAY_TIME, "-f", "rawvideo", "pipe:1",
        "-map", "0:a:0", "-af", "ashowinfo,silencedetect=n=0.155:d=0.1",
        "-ac", "1", "-ar", "8000", "-t", PLAY_TIME, "-f", "s16le", "-y"]).arg(&pcm);
    let output = ffmpeg::collect(cmd, None, 25).await.with_context(|| format!("{label} decoder"))?;
    let log = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{label} FFmpeg {}: {}", output.status,
        String::from_utf8_lossy(&output.stderr[output.stderr.len().saturating_sub(1300)..]));
    let decoded: Vec<_> = log.lines().filter(|line| line.contains("Parsed_showinfo_"))
        .filter_map(|line| Some((field(line, "pts_time:")?.parse::<f64>().ok()?, field(line, "s:")?, field(line, "fmt:")?)))
        .collect();
    let frames: Vec<_> = output.stdout.chunks_exact(W * H * 3).collect();
    ensure!(output.stdout.len().is_multiple_of(W * H * 3) && decoded.len() >= frames.len(),
        "{label} incomplete frame data ({} pictures, {} timestamps)", frames.len(), decoded.len());
    let first = frames.iter().position(|rgb| identify(rgb).is_some()).context("no decoded source")?;
    let last = frames.iter().rposition(|rgb| identify(rgb).is_some()).context("no decoded source")?;
    let (begin, end) = (decoded[first].0, decoded[last].0);
    let mut counts = [0; 3];
    let mut stage = 0;
    let mut previous = None;
    let mut was_white = true;
    let mut flashes = Vec::new();
    for i in first..=last {
        let (pts, size, format) = decoded[i];
        let mark = identify(frames[i]).with_context(|| format!("{label} shifted or damaged frame at {pts:.3}s"))?;
        ensure!(!mark.second && format == "yuv420p", "{label} wrong source or pixel format at {pts:.3}s ({format})");
        let transition = size != STAGES[stage].0;
        if transition {
            stage += 1;
            ensure!(STAGES.get(stage).is_some_and(|s| s.0 == size),
                "{label} unexpected decoded size {size} at {pts:.3}s");
            println!("LIVE_PROFILE {label} size={size} pts={pts:.3} frame={}", mark.number);
        }
        counts[stage] += 1;
        if let Some((prior, number)) = previous {
            let interval: f64 = pts - prior;
            let step = mark.number - number;
            if transition {
                ensure!((0.015..0.035).contains(&interval) && (1..=3).contains(&step),
                    "{label} broken cut at {pts:.3}s: {interval:.4}s, source step {step}");
            } else {
                let expected = STAGES[stage].1;
                ensure!((interval - f64::from(expected) / 60.).abs() < 0.001 && step == expected,
                    "{label} broken cadence at {pts:.3}s: {interval:.4}s, source step {step}, expected {expected}");
            }
        }
        previous = Some((pts, mark.number));
        let white = (18..=26).contains(&(mark.number % 60));
        for (x, y) in [(31, 6), (36, 8), (40, 10)] {
            let pixel = (y * W + x) * 3;
            let rgb = &frames[i][pixel..pixel + 3];
            ensure!(rgb.iter().all(|c| if white { *c > 190 } else { *c < 70 }),
                "{label} wrong RGB marker at {pts:.3}s (source frame {}, {x},{y}: {rgb:?})", mark.number);
        }
        if white && !was_white { flashes.push(pts); }
        was_white = white;
    }
    println!("LIVE_PROFILE {label} pictures_1080_720_1080={counts:?} decoded_source_s={:.3}", end - begin);
    ensure!(counts[0] >= 60 && counts[1] >= 30 && counts[2] >= 90,
        "{label} did not decode all three profiles for long enough: {counts:?}");
    inspect_audio(label, &pcm, &log, begin, end, &flashes)
}

fn inspect_audio(label: &str, pcm: &Path, log: &str, begin: f64, end: f64, flashes: &[f64]) -> Result<()> {
    let samples = fs::read(pcm)?;
    let blocks: Vec<_> = samples.chunks_exact(RATE / 5).map(|block| {
        let mut previous = 0;
        let mut peak = 0;
        let mut crossings = 0;
        for sample in block.chunks_exact(2) {
            let s = i16::from_le_bytes([sample[0], sample[1]]);
            peak = peak.max(s.unsigned_abs());
            crossings += i32::from(previous < 0 && s >= 0);
            previous = s;
        }
        (peak, (crossings * 10 - 617).abs() <= 40)
    }).collect();
    let first = blocks.iter().position(|(peak, _)| *peak > 100).context("no decoded audio")?;
    let last = blocks.iter().rposition(|(peak, _)| *peak > 100).context("no decoded audio")?;
    ensure!(last>first,"{label} missing sustained tone");
    let active=|p:&[u8]|i16::from_le_bytes([p[0],p[1]]).unsigned_abs()>500;
    let onset=samples.chunks_exact(2).position(active).context("missing start of tone")?;
    let finish=samples.chunks_exact(2).rposition(active).context("missing end of tone")?+1;
    let audio_duration=(finish-onset) as f64/RATE as f64;
    ensure!(blocks[first + 1..last].iter().all(|(peak, valid)| *peak > 100 && *valid),
        "{label} gap or wrong tone inside the decoded broadcast");

    let stamps: Vec<f64> = log.lines().filter(|line| line.contains("Parsed_ashowinfo_"))
        .filter_map(|line| field(line, "pts_time:")?.parse().ok()).collect();
    // Audio can be decoded immediately after PLAY. The first usable RTSP
    // picture may be up to one GOP later. Compare each endpoint on its
    // original PTS grid rather than assuming both pipes began at zero.
    let tone_start=stamps.first().context("missing decoded audio time")?+onset as f64/RATE as f64;
    let tone_end=tone_start+audio_duration;
    println!("LIVE_PROFILE {label} tone_range={tone_start:.4}..{tone_end:.4} video_range={begin:.4}..{end:.4}");
    let early_limit=if label=="rtsp"{0.5+0.1}else{0.12};
    let clock:Vec<_>=stamps.into_iter().filter(|t|(begin+0.15..end-0.15).contains(t)).collect();
    let gap = clock.windows(2).find(|p| (p[1] - p[0] - 1024. / 48000.).abs() >= 0.001);
    ensure!(clock.len() > 200 && gap.is_none(),
        "{label} irregular decoded AAC timestamps ({} frames, first gap {gap:.6?})", clock.len());
    let tones: Vec<f64> = log.lines().filter_map(|line| line.split_once("silence_end: ")?.1
        .split_ascii_whitespace().next()?.parse().ok()).collect();
    let closest = |cue: f64, other: &[f64]| other.iter().map(|t| (t - cue).abs()).fold(f64::INFINITY, f64::min);
    let peak = |cues: &[f64], other: &[f64]| cues.iter().filter(|t| (begin + 0.15..end - 0.15).contains(*t))
        .map(|&cue| closest(cue, other)).fold(0., f64::max);
    let skew = peak(flashes, &tones).max(peak(&tones, flashes));
    println!("LIVE_PROFILE {label} tone_s={audio_duration:.3} aac_frames={} flashes={flashes:.3?} audio_cues={tones:.3?} peak_av_ms={:.1}",
        clock.len(), skew * 1000.);
    ensure!((-0.12..early_limit).contains(&(begin-tone_start)) && (tone_end-end).abs()<0.15,
        "{label} decoded tone did not cover the picture interval");
    ensure!(flashes.len() >= 5 && tones.len() >= 5 && skew < 0.080,
        "{label} missing or misaligned audio/video cues");
    Ok(())
}

fn inspect_hls(observed: Observer) -> Result<()> {
    observed.detail("live-profile-switch");
    ensure!(observed.header_changes == 2, "HLS expected two independent SPS/PPS changes");
    ensure!(observed.video.windows(2).all(|p| matches!(p[1] - p[0], 1500 | 3000)),
        "HLS missing or repeated video PTS after profile change");
    ensure!(observed.audio.windows(2).all(|p| p[1] - p[0] == transport::AUDIO_TICKS),
        "HLS discontinuous audio PTS after profile change");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Requires FFmpeg and MediaMTX on a disposable Linux CI runner"]
async fn live_profile_switch_pipeline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data: dir.path().to_path_buf(), directory: dir.path().join("tools") };
    let media = fixture(&tools, false).await?;
    let mut sandbox = Sandbox::start(&tools, 1080, 60).await?;
    sandbox.config["autoQuality"] = json!(false);
    preset(&mut sandbox.config, "max")?;
    sandbox.engine.configure(sandbox.config.clone()).await?;
    let hls_url = format!("{}/live.m3u8", sandbox.base);
    let stop = Arc::new(AtomicBool::new(false));
    let observer = AbortOnDropHandle::new(tokio::spawn(Observer::watch_until(sandbox.base.clone(), 30, Some(stop.clone()))));
    sandbox.engine.play("switch".into(), media, 0.).await?;
    wait_for(&sandbox.engine, "initial pictures", 8, |s| s["playback"]["busy"] == false && elapsed(s) > 0.8).await?;
    let hls = AbortOnDropHandle::new(tokio::spawn(viewer(tools.clone(), hls_url.clone(), "hls")));
    let rtsp = AbortOnDropHandle::new(tokio::spawn(viewer(tools.clone(), sandbox.rtsp.clone(), "rtsp")));
    let changed = switch_live(&mut sandbox, &tools, &hls_url).await;
    let (hls, rtsp) = tokio::join!(hls, rtsp);
    stop.store(true, Ordering::Release);
    let observed = observer.await?.and_then(inspect_hls);
    sandbox.close().await?;
    let mut errors = Vec::new();
    for (label, result) in [("settings", changed), ("hls", hls?), ("rtsp", rtsp?), ("segments", observed)] {
        if let Err(error) = result { errors.push(format!("{label}: {error:#}")); }
    }
    ensure!(errors.is_empty(), "live quality change failed:\n{}", errors.join("\n"));
    Ok(())
}
