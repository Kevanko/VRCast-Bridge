//! Optional Linux CI measurement with the native encoder. Only testsrc2 and
//! generated test tones, no user input, player, settings, app or control API.
//! Separate opt-in, deadline and byte/request limits, even for the guest.
use super::*;
use crate::engine::Engine;
use axum::{body::to_bytes, middleware::{self, Next}};
use serde_json::Value;
use std::path::Path;
use tokio::process::Command;

const MAX_PAYLOAD: usize = 2 << 20;
const MAX_TOTAL: usize = 48 << 20;

struct Limit {
    auth: Arc<Markers>,
    sent: AtomicUsize,
}

fn index(name: &str) -> Option<u64> {
    let n = name.strip_prefix("segment-")?.strip_suffix(".ts")?;
    // The engine starts with microseconds since epoch, not a short counter.
    let id = n.parse::<u64>().ok()?;
    (id.to_string() == n).then_some(id)
}

#[test]
fn exact_segment_name_only() {
    assert_eq!(index("segment-1798491735200000.ts"),Some(1798491735200000));
    for bad in ["segment-+5.ts","segment-005.ts","segment-2.ts?x=3","segment-18446744073709551616.ts","../segment-1.ts"] {
        assert_eq!(index(bad),None);
    }
}

async fn gate(State(limit): State<Arc<Limit>>, request: Request<Body>, next: Next) -> Response {
    let key = &limit.auth;
    if key.requests.fetch_add(1, Ordering::Relaxed) >= 128 || key.stop.is_cancelled() {
        key.stop.cancel();
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let file = request.uri().path().strip_prefix("/stream/").unwrap_or("");
    if !request.headers().get(HEADER).is_some_and(|v| v.as_bytes() == key.key.as_bytes())
        || request.method() != Method::GET || request.uri().query().is_some()
        || (!matches!(file, "live.m3u8" | "ping") && index(file).is_none()) {
        key.blocked.fetch_add(1, Ordering::Relaxed);
        return StatusCode::NOT_FOUND.into_response();
    }
    if file == "ping" { key.probes.fetch_add(1, Ordering::Relaxed); }
    let (parts, body) = next.run(request).await.into_parts();
    if let Ok(bytes) = to_bytes(body, MAX_PAYLOAD).await
        && limit.sent.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len() <= MAX_TOTAL {
        return Response::from_parts(parts, Body::from(bytes));
    }
    key.stop.cancel();
    StatusCode::TOO_MANY_REQUESTS.into_response()
}

fn settings(port: u16, height: u32, fps: u32) -> Value {
    json!({"port":port, "outputMode":"tunnel", "lanAccess":false, "directAccess":false,
        "encoderMode":"cpu", "autoQuality":false, "mediaVolume":1, "audioMode":"none",
        "fps":fps, "mediaFps":fps, "quality":format!("{height}p"), "mediaQuality":format!("{height}p"),
        "videoBitrate":0, "tunnelBudgetKbps":8000, "playbackSpeed":1,"loopMode":"once"})
}

async fn fixture(dir: &Path, second: bool) -> Result<Value> {
    let (left, right, hz) = if second { ("blue","red",883) } else { ("red","blue",617) };
    let clip = dir.join(format!("fixture-{hz}.mp4"));
    let picture = format!("testsrc2=size=854x480:rate=60,drawbox=x=0:y=72:w=160:h=336:color={left}:t=fill,\
                          drawbox=x=694:y=72:w=160:h=336:color={right}:t=fill");
    let output = Command::new("ffmpeg").kill_on_drop(true).args([
        "-nostdin","-v","error","-f","lavfi","-i",&picture,"-f","lavfi","-i",
        &format!("sine=frequency={hz}:sample_rate=48000"),"-t","65","-c:v","libx264",
        "-threads","2","-preset","ultrafast","-c:a","aac","-ac","2"
    ]).arg(&clip).output().await?;
    ensure!(output.status.success(), "could not encode fixture");
    Ok(json!({"combinedUrl":clip,"cached":true,"fps":60,"hasVideo":true,"hasAudio":true,"duration":65.0}))
}

// Never pass an address to a decoder. Compare the two independently fetched
// payloads byte for byte, then decode their common TS in the guest sandbox.
async fn decode(dir: &Path, ts: &[u8], height: u32, fps: u32, second: bool, resume: bool) -> Result<()> {
    let input = dir.join("pair.ts");
    let audio = dir.join("audio.raw");
    fs::write(&input, ts)?;
    let probe = Command::new("ffprobe").kill_on_drop(true)
        .args(["-v","error","-f","mpegts","-show_entries",
            "stream=codec_type,height:packet=codec_type,pts_time,flags","-of","json"])
        .arg(&input).output().await?;
    ensure!(probe.status.success() && probe.stderr.is_empty(),"TS probe errors");
    let data: Value = serde_json::from_slice(&probe.stdout)?;
    ensure!(data["streams"].as_array().context("streams")?.iter()
        .any(|s| s["codec_type"] == "video" && s["height"] == height), "resolution mismatch");
    let stamps = |kind: &str| -> Result<Vec<f64>> {
        data["packets"].as_array().context("no packets")?.iter().filter(|p| p["codec_type"] == kind)
            .map(|p| Ok(p["pts_time"].as_str().context("missing PTS")?.parse::<f64>()?)).collect()
    };
    let (video, sound) = (stamps("video")?, stamps("audio")?);
    ensure!(video.len() >= fps as usize && sound.len() > 40, "short A/V sample");
    let jitter = |v:&[f64], step:f64| v.windows(2)
        .map(|p| (p[1]-p[0]-step).abs()).fold(0., f64::max);
    let av_ms = 1000. * (video[0] - sound[0]).abs().max(
        (video[video.len()-1] - sound[sound.len()-1]).abs());
    ensure!(jitter(&video, 1./fps as f64) < 0.0001 && jitter(&sound, 1024./48000.) < 0.0001,
        "unexpected A/V clock step");
    ensure!(av_ms <= 65., "A/V sample boundary mismatch {av_ms:.1}ms");
    let decoded = Command::new("ffmpeg").kill_on_drop(true)
        .args(["-nostdin","-v","error","-xerror","-threads","2","-f","mpegts","-i"]).arg(&input)
        .args(["-map","0:v:0","-vf","scale=64:36","-vsync","0","-pix_fmt","rgb24","-f","rawvideo","pipe:1",
            "-map","0:a:0","-ar","8000","-ac","1","-f","s16le","-y"]).arg(audio.clone()).output().await?;
    ensure!(decoded.status.success() && decoded.stderr.is_empty(), "decoder reported damage");
    let bytes = 64*36*3;
    ensure!(decoded.stdout.len() == bytes*video.len(), "frame count mismatch");
    let mut repeated = 0;
    let mut last = None;
    let mut standby = 0;
    for frame in decoded.stdout.chunks_exact(bytes) {
        let is_red = |x:usize| { let n=(18*64+x)*3; frame[n]>155 && frame[n+1]<90 && frame[n+2]<90 };
        let is_blue = |x:usize| { let n=(18*64+x)*3; frame[n]<90 && frame[n+1]<90 && frame[n+2]>155 };
        let aligned = is_red(if second {58} else {5}) && is_blue(if second {5} else {58});
        if resume && last.is_none() && !aligned { standby += 1; continue; }
        ensure!(aligned, "invalid edge markers");
        if last == Some(frame) { repeated += 1; }
        last = Some(frame);
    }
    ensure!(video.len()-standby >= fps as usize && repeated < (video.len()-standby)/8, "motion stalled");
    let pcm: Vec<_> = fs::read(audio)?.chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0],b[1]])).collect();
    ensure!(pcm.len() > 6400, "missing audio samples");
    let expected = if second {883.} else {617.};
    let start = if resume {
        // Include the last idle segment and every subsequent access unit.
        // The silent splash and the active tone have distinct onset samples.
        ensure!(standby>0, "missing pre-roll");
        let onset=pcm.windows(80).position(|w| w.iter().filter(|v| v.unsigned_abs()>180).count()>32)
            .context("missing resumed tone")?;
        let skew=(sound[0]+onset as f64/8000.-video[standby])*1000.;
        println!("GUEST-JOIN idle_frames={standby} first_audio_sample={onset} audio_minus_video_ms={skew:.2}");
        ensure!(skew.abs()<85., "resume drift");
        onset+640
    } else {640};
    ensure!(pcm.len()>start+1920, "insufficient tone");
    for window in pcm[start..pcm.len()-320].chunks_exact(1600) {
        let hz = window.windows(2).filter(|p| p[0]<=0 && p[1]>0).count() as f64 * 5.;
        ensure!((hz-expected).abs()<18. && window.iter().any(|v| v.unsigned_abs()>180), "tone mismatch {hz}");
    }
    println!("GUEST-DECODE {height}p{fps} pictures={} audio_packets={} repeats={repeated} boundary_ms={av_ms:.2} tone={expected}",video.len(),sound.len());
    Ok(())
}

async fn fetch(client: &Client, url: &str, file: &str) -> Result<(Vec<u8>,u128)> {
    let time = Instant::now();
    let response = client.get(format!("{url}/stream/{file}")).header("cache-control", "no-cache")
        .send().await.map_err(|e| anyhow!("public request failed: {}", transport_category(&e)))?;
    ensure!(response.status() == 200, "guest response {}", response.status().as_u16());
    let body = limited_body(response,MAX_PAYLOAD).await.map_err(|_|anyhow!("incomplete body"))?;
    Ok((body,time.elapsed().as_millis()))
}

async fn playlist(client: &Client, url: &str) -> Result<u64> {
    let (body,_) = fetch(client,url,"live.m3u8").await?;
    let text = std::str::from_utf8(&body)?;
    ensure!(text.starts_with("#EXTM3U") && !text.contains("#EXT-X-ENDLIST"),"bad playlist");
    text.lines().rev().find_map(index).context("no segment")
}

async fn until(engine:&Engine, predicate: impl Fn(&Value)->bool) -> Result<Value> {
    timeout(secs(15), async {
        loop {
            let state=engine.status();
            if predicate(&state) {return state;}
            sleep(ms(50)).await;
        }
    }).await.context("encoder deadline")
}

fn newest(s: &Value) -> Option<u64> {
    s["stream"]["latest"].as_str().and_then(index)
}

async fn sample(engine: &Engine, url: &str, clients: &[Client;2], dir: &Path,
                profile: (u32,u32), second: bool, restart: bool, idle_id: Option<u64>) -> Result<u64> {
    let (h,f) = profile;
    let active = until(engine, |s| {
        let p=&s["performance"]["outputProfile"];
        p["quality"]==format!("{h}p") && p["fps"]==f && s["currentId"]==if second {"blue"} else {"red"}
            && s["playback"]["busy"]==false && s["progress"]["elapsed"].as_f64().unwrap_or(0.)>=1.5
    }).await.context("active profile")?;
    let first = idle_id.unwrap_or(newest(&active).context("invalid active segment ID")?+2);
    let pairs = if idle_id.is_some() {6} else {3};
    let (mut biggest, mut delta, mut slow) = (0,0,0);
    let mut sample = vec![];
    for id in first..first+pairs {
        until(engine, |s|newest(s).is_some_and(|latest| latest>=id)).await.context("next segment")?;
        let (a,b) = tokio::try_join!(playlist(&clients[0],url),playlist(&clients[1],url))?;
        ensure!(a>=id && b>=id && a.abs_diff(b)<=1, "viewer timeline error {a} {b} {id}");
        let file = format!("segment-{id}.ts");
        let ((v,x),(w,y)) = tokio::try_join!(fetch(&clients[0],url,&file),fetch(&clients[1],url,&file))?;
        ensure!(!v.is_empty() && v == w && v.len().is_multiple_of(188)
            && v.chunks_exact(188).all(|p| p[0]==0x47), "unequal or malformed TS");
        biggest = biggest.max(x.max(y));
        delta = delta.max(x.abs_diff(y));
        if x.max(y)>1000 {slow+=1;}
        sample.extend(v);
        if id==first && restart {
            let revision = engine.status()["playback"]["revision"].as_u64().context("missing revision")?;
            engine.recover_video(revision).await?;
        }
    }
    if restart {
        until(engine, |s| s["performance"]["quality"]["manualRestarts"]==1
            && s["performance"]["quality"]["handoffApplied"].as_u64().unwrap_or(0)>0
            && s["playback"]["busy"]==false).await.context("manual restart")?;
    }
    println!("GUEST-LINK {h}p{f} first={first} pairs={pairs} bytes_per_viewer={} peak_ms={biggest} delta_ms={delta} over_second={slow} restart={restart}",sample.len());
    decode(dir,&sample,h,f,second,idle_id.is_some()).await?;
    Ok(first+pairs-1)
}

async fn exercise(pool:&mut Pool, rx:&mut mpsc::Receiver<Event>, limit:&Limit, dir:&Path, engine:&Engine,
                  clips: [Value;2], idle:u64) -> Result<()> {
    let state=&limit.auth;
    let port=pool.opts.port;
    until(engine, |s|s["stream"]["ready"]==true).await.context("idle frame")?;
    verified_auto(pool,rx,state).await?;
    let url = &pool.status.base;
    let a = state.client()?;
    let initial = [a.clone(),state.client()?];
    engine.play("red".into(),clips[0].clone(),0.).await?;
    let before=sample(engine,url,&initial,dir,(480,30),false,false,None).await?;
    engine.stop().await?;
    drop(initial);
    println!("GUEST-IDLE seconds={idle} before={before}");
    tokio::select! {
        _ = sleep(secs(idle)) => {}
        _ = state.stop.cancelled() => return Err(anyhow!("guest budget exhausted")),
        _ = rx.recv() => return Err(anyhow!("connector changed during idle")),
    }
    let clients=[a, state.client()?]; // Late join with a separate connection pool.
    let after=playlist(&clients[0],url).await?;
    ensure!(after>before, "stale playlist after idle");
    println!("GUEST-RESUME after={after} same_url=true");
    for (n,(h,f)) in [(480,30),(480,60),(720,30),(720,60),(1080,30),(1080,60)].into_iter().enumerate() {
        println!("GUEST-START {h}p{f}");
        engine.configure(settings(port,h,f)).await?;
        if n==0 {engine.play("red".into(),clips[0].clone(),0.).await?;}
        if n==3 {engine.play("blue".into(),clips[1].clone(),0.).await?;}
        sample(engine,url,&clients,dir,(h,f),n>=3,n==2,(n==0).then_some(after)).await?;
    }
    ensure!(!state.stop.is_cancelled() && rx.try_recv().is_err(), "connector changed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "opt-in synthetic guest stream on a disposable hosted Linux VM"]
async fn paired_video() -> Result<()> {
    ensure!(env::var("VRCAST_QA_SYNTHETIC_GUEST").as_deref()==Ok("1")
        && env::var("GITHUB_ACTOR").as_deref()==Ok("Kevanko")
        && env::var("GITHUB_EVENT_NAME").as_deref()==Ok("push"),"not a guest measurement");
    let binary = connector()?;
    let idle = match env::var("VRCAST_QA_SYNTHETIC_IDLE").as_deref() {
        Ok("12") => 12, Ok("1860") => 1860, _ => return Err(anyhow!("invalid idle")),
    };
    let home=tempfile::tempdir()?;
    let dir=home.path();
    let clips=[fixture(dir,false).await?,fixture(dir,true).await?];
    let listener=TcpListener::bind("127.0.0.1:0").await?;
    let port=listener.local_addr()?.port();
    let auth=Markers::new();
    let limit=Arc::new(Limit{auth:auth.clone(),sent:AtomicUsize::new(0)});
    let options=Options {
        port,data_dir:dir.to_owned(),tools_dir:dir.to_owned(),offline:false,
        tools:Tools{cloudflared:Some(binary),ssh:Some("/usr/bin/ssh".into()),..Tools::default()},
        client:auth.client()?,samples:speed::Samples::default(),latest:tokio::sync::watch::channel((0,0)).0,
        marker_stop:Some(auth.stop.clone()),
    };
    let routes=Settings::new(&json!({"tunnelProvider":"auto"}),vec![None],&Reach::default(),true,&options.tools);
    let (tx,mut rx)=mpsc::channel(16);
    let mut pool=Pool::new(options,routes,Air::default(),tx);
    let engine=Engine::new(dir.into(),dir.join("tools"),settings(port,480,30))?;
    let origin=engine.routes().layer(middleware::from_fn_with_state(limit.clone(),gate));
    let server=Task(tokio::spawn(async move {let _=axum::serve(listener,origin).await;}));
    let result=timeout(secs(235+idle),exercise(&mut pool,&mut rx,&limit,dir,&engine,clips,idle)).await;
    auth.stop.cancel();
    drop(server);
    engine.shutdown().await?;
    for slot in pool.slots.values_mut() {
        if let Some(mut task)=slot.process.take() {
            timeout(secs(5),&mut task.0).await.context("cleanup timeout")??;
        }
    }
    println!("GUEST-END requests={} bytes={} blocked={} stopped=true",auth.requests.load(Ordering::Relaxed),
        limit.sent.load(Ordering::Relaxed),auth.blocked.load(Ordering::Relaxed));
    result?
}
