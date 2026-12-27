//! Integration tests run only on disposable CI runners with synthetic media.
//! No desktop, microphone, system audio, user profile or external endpoint is used.

use std::{path::Path, time::{Duration, Instant}};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::sleep};

use super::*;

#[path = "desktop_tests.rs"]
mod desktop;

#[path = "poster_tests.rs"]
mod poster;

#[cfg(target_os = "linux")]
#[path = "soak.rs"]
mod soak;

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "CPU load and six real-time synthetic broadcasts on Linux CI only"]
async fn long_pipeline() -> Result<()> {
    soak::run().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Real-time idle and decoded HLS/RTSP clients on disposable Linux guests"]
async fn resume_pipeline() -> Result<()> {
    soak::resume::run().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Linux VM with real FFmpeg, fixture loss after the first 60 pictures"]
async fn picture_loss_pipeline() -> Result<()> {
    soak::resume::picture_loss().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Loopback origin and MediaMTX on Linux CI only"]
async fn stalled_pipeline() -> Result<()> {
    soak::stall().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Two loopback MediaMTX instances and controlled backpressure on Linux CI only"]
async fn remote_pipeline() -> Result<()> {
    soak::remote().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Decode A/V markers from synthetic paced HLS and RTSP on Linux CI only"]
async fn av_sync_pipeline() -> Result<()> {
    soak::tunnel::sync_check().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Synthetic media with varied clocks and missing tracks, Linux CI only"]
async fn format_pipeline() -> Result<()> {
    soak::tunnel::formats::check().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "Two paced HTTP viewers under CPU load, all profiles, Linux CI only"]
async fn tunnel_pipeline() -> Result<()> {
    soak::tunnel::all().await
}

async fn wait_for(engine: &Engine, label: &str, seconds: u64, predicate: impl Fn(&Value) -> bool) -> Result<Value> {
    let start = Instant::now();
    loop {
        let state = engine.status();
        if predicate(&state) { return Ok(state); }
        ensure!(start.elapsed() < Duration::from_secs(seconds), "Timeout {label}: {state}");
        sleep(Duration::from_millis(50)).await;
    }
}

fn settings(port: u16) -> Value {
    json!({
        "port":port,"outputMode":"local","quality":"480p","mediaQuality":"480p",
        "fps":30,"mediaFps":30,"videoBitrate":1500,"encoderMode":"cpu","audioMode":"none",
        "mediaVolume":1,"playbackSpeed":1,"loopMode":"once","lanAccess":false,"directAccess":false
    })
}

// Compare the actual encoded parameter sets. Matching width and height in
// the command line does not guarantee a matching H.264 decoder configuration.
async fn decoder_headers(tools:&Tools, p:profile::Profile, variant:&str) -> Result<(Vec<u8>,Vec<u8>)> {
    let mut args=ffmpeg::base();
    let image=match variant {
        "standby"|"pause"=>{
            ffmpeg::push(&mut args,&["-framerate",&p.fps.to_string(),"-f","image2pipe","-i","pipe:0"]);
            let kind=if variant=="standby"{ffmpeg::Video::Standby}else{ffmpeg::Video::Pause};
            args=ffmpeg::still(args,p,ffmpeg::Features::default(),"",None,kind);
            Some(ffmpeg::STANDBY)
        }
        _=>{
            ffmpeg::push(&mut args,&["-f","lavfi","-i",&format!("testsrc2=size=854x480:rate={}",p.fps),
                "-f","lavfi","-i",ffmpeg::SILENCE,"-map","0:v:0","-map","1:a:0","-t","0.15","-vf",&p.scale()]);
            ffmpeg::output(&mut args,p,ffmpeg::Video::Motion,ffmpeg::Features::default());
            None
        }
    };
    let mut cmd=tools.ffmpeg();
    cmd.args(args);
    let start=Instant::now();
    let output=ffmpeg::collect(cmd,image,15).await?;
    ensure!(output.status.success(),"encoder {variant}: {}",String::from_utf8_lossy(&output.stderr));
    let mut parser=transport::Parser::default();
    let frame=parser.read(&output.stdout)?.into_iter().chain(parser.end()?).find(|f|f.key).context("no key")?;
    let picture=transport::elementary(frame.as_ref()).context("incomplete picture")?;
    let (sps,pps)=rtsp::parameter_sets(picture.as_ref()).context("not an independent IDR")?;
    println!("CONTRACT {variant} {}p{} idc={} flags={:02x} level={} setup_ms={} bytes={}",p.height,p.fps,
        sps[1],sps[2],sps[3],start.elapsed().as_millis(),output.stdout.len());
    Ok((sps.to_owned(),pps.to_owned()))
}

#[tokio::test]
#[ignore = "Hosted FFmpeg comparison of the actual standby, active and fallback encoders"]
async fn decoder_contract_pipeline() -> Result<()> {
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    for (height,fps) in [(480,30),(480,60),(720,30),(720,60),(1080,30),(1080,60)] {
        let p=profile::Profile{height,fps,bitrate:if height==1080{8000}else{3200},
            encoder:profile::Encoder::Cpu,remote:true,light:false};
        let (s,pic)=decoder_headers(&tools,p,"active").await?;
        ensure!(s[1]==77, "expected H.264 Main profile for {height}p{fps}");
        for variant in ["standby","pause","light"] {
            let (sps,pps)=decoder_headers(&tools,profile::Profile{light:variant=="light",..p},variant).await?;
            println!("CONTRACT {height}p{fps} {variant} same_sps={} same_pps={}",s==sps,pic==pps);
            ensure!(s==sps && pic==pps,"{variant} changed decoder parameters for {height}p{fps}");
        }
    }
    rejected_parallel_encoder(&tools).await?;
    let mut failures=0;
    for (video,audio) in [(true,true),(false,true),(true,false)] {
        if let Err(error)=direct_manifest(&tools,video,audio).await {
            println!("DIRECT_HLS video={video} audio={audio} failed={error:#}");
            failures+=1;
        }
    }
    ensure!(failures==0,"{failures} direct playlist variants failed to start or decode");
    Ok(())
}

// Start with an unprobed URL, as when a viewer pastes an HLS playlist.
// Verify both encoded tracks and decode the picture and tone independently.
async fn direct_manifest(tools:&Tools,video:bool,audio:bool)->Result<()> {
    use axum::{http::header,routing::get};
    use producer::{Message,Producer,Setup};
    use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
    let mut cmd=tools.ffmpeg();
    cmd.args(["-v","error","-f","lavfi","-i","testsrc2=size=320x180:rate=30",
        "-f","lavfi","-i","sine=frequency=617:sample_rate=48000","-t","3"]);
    if video {cmd.args(["-map","0:v","-c:v","libx264","-preset","ultrafast","-threads:v","2"]);}
    if audio {cmd.args(["-map","1:a","-c:a","aac"]);}
    cmd.args(["-f","mpegts","pipe:1"]);
    let source=ffmpeg::collect(cmd,None,20).await?;
    ensure!(source.status.success() && !source.stdout.is_empty(),"fixture creation failed");
    let bytes=Bytes::from(source.stdout);
    let hits=Arc::new(AtomicUsize::new(0));
    let counter=hits.clone();
    let routes=Router::new().route("/stream.m3u8",get(move || {
        counter.fetch_add(1,Ordering::Relaxed);
        async { ([(header::CONTENT_TYPE,"application/vnd.apple.mpegurl")],
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n#EXTINF:3,\npart.ts\n#EXT-X-ENDLIST\n") }
    })).route("/part.ts",get(move ||{
        let body=bytes.clone();
        async move { ([(header::CONTENT_TYPE,"video/mp2t")],body) }
    }));
    let socket=TcpListener::bind("127.0.0.1:0").await?;
    let url=format!("http://{}/stream.m3u8",socket.local_addr()?);
    let _server=tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move{axum::serve(socket,routes).await}));
    let lib=crate::library::Library::open(tools.data.join(format!("manifest-{video}-{audio}")),tools.directory.clone())?;
    lib.request("POST","/api/queue",json!({"url":url})).await?;
    let id=lib.queue()[0]["id"].as_str().context("missing manifest id")?.to_owned();
    let media=lib.resolve(&id).await?;
    ensure!(media["live"]==true && hits.load(Ordering::Relaxed)==0,"unexpected manifest probe before playback");
    let config=settings(0);
    let profile=profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
    let setup=Setup{tools:tools.clone(),settings:config,profile,concurrent_gpu:false,pacing:ffmpeg::Pacing::Normal,library:None,planned_cut:false,
        features:ffmpeg::Features::default(),audio:screen::Audio::default()};
    let mut producer=Producer::open(setup,Source::from_media(id,media,0.)?);
    let mut mux=transport::Mux::default();
    let mut data=Vec::new();
    let mut counts=[0usize,0];
    tokio::time::timeout(Duration::from_secs(12),async {
        while let Some(message)=producer.receiver.recv().await {
            let frame=match message{
                Message::First(frame,..)|Message::Unit{frame,..}=>frame,
                Message::Error(reason,_)=>anyhow::bail!("producer: {reason}"),
                Message::End=>break,
                #[cfg(windows)]
                Message::ReplaceCapture|Message::WindowClock(_)=>anyhow::bail!("unexpected window recovery"),
            };
            counts[usize::from(!frame.video)]+=1;
            let time=frame.pts;
            data.extend_from_slice(&mux.emit(frame,time));
            ensure!(data.len()<8*1024*1024,"unbounded manifest output");
        }
        Ok::<(),anyhow::Error>(())
    }).await??;
    lib.shutdown();
    ensure!((85..=98).contains(&counts[0]) && (134..=150).contains(&counts[1]),"unexpected duration {counts:?}");
    let mut video_cmd=tools.ffmpeg();
    video_cmd.args(["-v","error","-xerror","-i","pipe:0","-an","-vf","scale=64:36,format=gray",
        "-threads:v","1","-f","rawvideo","pipe:1"]);
    let image=ffmpeg::collect(video_cmd,Some(&data),10).await?;
    ensure!(image.status.success() && image.stdout.len()>=80*64*36,"picture did not decode");
    let moving=image.stdout.chunks_exact(64*36).filter(|frame|frame.iter().any(|&v|v>100)).count();
    let mut audio_cmd=tools.ffmpeg();
    audio_cmd.args(["-v","error","-xerror","-i","pipe:0","-vn","-ac","1","-ar","48000","-f","s16le","pipe:1"]);
    let pcm=ffmpeg::collect(audio_cmd,Some(&data),10).await?;
    ensure!(pcm.status.success() && pcm.stdout.len()>=2*48000*2,"audio did not decode");
    let loud=pcm.stdout.chunks_exact(960).filter(|block|block.chunks_exact(2)
        .any(|v|i16::from_le_bytes([v[0],v[1]]).unsigned_abs()>500)).count();
    let requests=hits.load(Ordering::Relaxed);
    println!("DIRECT_HLS video={video} audio={audio} requests={requests} frames={counts:?} pattern={moving} tone_10ms={loud}");
    ensure!(if video {moving>=80}else{moving==0});
    ensure!(if audio {loud>=280}else{loud==0});
    ensure!(requests==if video && audio {1}else{2},"unexpected number of playlist opens");
    Ok(())
}

// Exercise the real child process and command diagnostics. An invalid
// encoder name never accesses a device. Software is the only actual codec.
async fn rejected_parallel_encoder(tools:&Tools) -> Result<()> {
    use producer::{Message,Producer,Setup};
    use profile::Encoder;
    let path=tools.data.join("parallel.mp4");
    synthesize(tools,&path).await?;
    let config=settings(0);
    let profile=profile::Profile{height:480,fps:30,bitrate:1500,encoder:Encoder::Nvenc,remote:false,light:false};
    let media=json!({"combinedUrl":path,"cached":true,"fps":30,"hasVideo":true,"hasAudio":true,
        "duration":6.,"fixtureNoSecondEncoder":true});
    for concurrent_gpu in [false,true] {
        let setup=Setup{tools:tools.clone(),settings:config.clone(),profile,concurrent_gpu,pacing:ffmpeg::Pacing::Normal,library:None,planned_cut:false,
            features:ffmpeg::Features::default(),audio:screen::Audio::default()};
        let source=Source::from_media("parallel".into(),media.clone(),2.)?;
        let mut producer=Producer::open(setup,source);
        let first=tokio::time::timeout(Duration::from_secs(8),producer.receiver.recv()).await?;
        match first {
            Some(Message::Error(_,true)) if !concurrent_gpu=>{},
            Some(Message::First(frame,_,_,Encoder::Cpu,..)) if concurrent_gpu=>{
                ensure!(frame.key && frame.config.is_some());
                let mut count=[1,0];
                loop {
                    match producer.receiver.recv().await {
                        Some(Message::Unit{frame,..})=>count[usize::from(!frame.video)]+=1,
                        Some(Message::End)=>break,
                        _=>anyhow::bail!("unexpected second IDR handoff or early EOF"),
                    }
                }
                println!("ENCODER_OVERLAP rejected_secondary=true actual=libx264 video={} audio={}",count[0],count[1]);
                ensure!((119..=121).contains(&count[0]) && (186..=191).contains(&count[1]),
                    "fallback lost the requested seek or track");
            }
            _=>anyhow::bail!("unsafe GPU failure handling (overlap={concurrent_gpu})"),
        }
    }
    Ok(())
}

async fn synthesize(tools: &Tools, path: &Path) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner","-loglevel","error","-f","lavfi","-i","testsrc2=size=854x480:rate=30",
        "-f","lavfi","-i","sine=frequency=617:sample_rate=48000","-t","6",
        "-c:v","libx264","-preset","ultrafast","-threads","2","-c:a","aac","-ac","2","-y"]).arg(path);
    let output = ffmpeg::collect(cmd, None, 25).await?;
    ensure!(output.status.success(), "Synthetic media: {}", String::from_utf8_lossy(&output.stderr));
    Ok(())
}

#[derive(Clone,Default)]
struct OriginBehavior {
    delay_next_ms:std::sync::Arc<std::sync::atomic::AtomicU64>,
    reject:std::sync::Arc<std::sync::atomic::AtomicBool>,
    rejected:std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

async fn clip_server(file:&Path, behavior:OriginBehavior) -> Result<(Value,tokio_util::task::AbortOnDropHandle<()>)> {
    use axum::{http::{HeaderMap,StatusCode,header},response::IntoResponse,routing::get};
    use std::sync::atomic::Ordering;
    let clip = Bytes::from(tokio::fs::read(file).await?);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/movie.mp4",listener.local_addr()?);
    let app = Router::new().route("/movie.mp4",get(move |headers:HeaderMap|{
        let data = clip.clone();
        let behavior=behavior.clone();
        async move {
            if headers.get(header::USER_AGENT).and_then(|v|v.to_str().ok()) != Some("fixture-player") {
                return StatusCode::FORBIDDEN.into_response();
            }
            if behavior.reject.load(Ordering::Acquire) {
                behavior.rejected.fetch_add(1,Ordering::Relaxed);
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
            let delay=behavior.delay_next_ms.swap(0,Ordering::AcqRel);
            if delay>0 {sleep(Duration::from_millis(delay)).await;}
            let mut first = 0;
            let mut last = data.len()-1;
            let mut status = StatusCode::OK;
            if let Some((a,b)) = headers.get(header::RANGE).and_then(|v|v.to_str().ok())
                .and_then(|v|v.strip_prefix("bytes=")).and_then(|v|v.split_once('-'))
            {
                first = a.parse::<usize>().unwrap_or_default();
                last = b.parse::<usize>().unwrap_or(last).min(last);
                if first>last { return StatusCode::RANGE_NOT_SATISFIABLE.into_response(); }
                status = StatusCode::PARTIAL_CONTENT;
            }
            let mut response = (status,[(header::CONTENT_TYPE,"video/mp4"),(header::ACCEPT_RANGES,"bytes")],
                data.slice(first..=last)).into_response();
            if status == StatusCode::PARTIAL_CONTENT {
                response.headers_mut().insert(header::CONTENT_RANGE,
                    format!("bytes {first}-{last}/{}",data.len()).parse().unwrap());
            }
            response
        }
    }));
    let task = tokio::spawn(async move { let _ = axum::serve(listener,app).await; });
    let media = json!({"videoUrl":url,"audioUrl":url,"hasVideo":true,"hasAudio":true,
        "duration":6.,"headers":{"User-Agent":"fixture-player"}});
    Ok((media,tokio_util::task::AbortOnDropHandle::new(task)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "CI VM with FFmpeg + libx264, simulated PCM sink"]
async fn preview_pipeline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let file = dir.path().join("личный просмотр.mp4");
    let original = dir.path().join("original.mp4");
    synthesize(&tools,&original).await?;
    let mut tracks = tools.ffmpeg();
    tracks.args(ffmpeg::base()).arg("-i").arg(&original).args(["-f","lavfi","-i",ffmpeg::SILENCE,
        "-map","0:v","-map","0:a","-map","1:a","-c","copy","-c:a:1","aac","-t","6"]).arg(&file);
    ensure!(ffmpeg::collect(tracks,None,10).await?.status.success(),"dual audio fixture");
    let sidecar = file.with_extension("srt");
    std::fs::write(&sidecar,"1\n00:00:02,100 --> 00:00:03,000\nVRCast subtitle marker\n\n")?;
    let listener = output::fixture_http_listener()?;
    let config = settings(listener.local_addr()?.port());
    let engine = Engine::new(tools.data, tools.directory, config)?;
    let media = json!({"combinedUrl":file,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6.0});
    let ready = |v:&Value| v["localPreview"]["ready"] == true;
    ensure!(engine.local_open("web".into(),json!({"combinedUrl":"https://example.test/clip.mp4"})).await.is_err());
    // Exercise the move-only GPUI path before registering a shared observer.
    engine.local_open("native".into(),media.clone()).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    engine.preview_options(true,false);
    wait_for(&engine,"first UI update",8,ready).await?;
    let PreviewUpdate::Frame(800,450,initial)=engine.poll_preview() else {
        anyhow::bail!("no initial GPUI frame");
    };
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Unchanged));
    engine.preview_options(false,false);
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    engine.preview_options(true,false);
    wait_for(&engine,"first UI update after returning",8,ready).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Frame(800,450,p) if p==initial));
    engine.local_control("play",0.).await?;
    wait_for(&engine,"advance UI clock",8,|v| v["localPreview"]["elapsed"].as_f64().is_some_and(|s|s>0.3)).await?;
    engine.local_control("pause",0.).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Frame(800,450,p) if p!=initial));
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Unchanged));
    engine.local_control("stop",0.).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    engine.preview_options(false,false);
    drop(initial);
    engine.local_open("file".into(),media.clone()).await?;
    ensure!(engine.preview_frame().is_none());
    engine.preview_options(true, false);
    let start = wait_for(&engine, "first private frame", 10, ready).await?;
    ensure!(start["localPreview"]["paused"] == true && start["running"] == false);
    ensure!(engine.preview().await?.starts_with(b"\x89PNG"), "Private media reached phone preview");
    let (width, height, first) = engine.preview_frame().context("missing GPUI frame")?;
    ensure!((width, height) == (800, 450) && first.len() == 800*450*4);
    ensure!(first.chunks_exact(4).all(|p| p[3] == 255));
    let peak = engine.state.monitor.test_audio().await?;
    ensure!(peak > 0.02 && peak < 0.25, "Invalid decoded PCM peak {peak}");
    ensure!(engine.status()["localPreview"]["elapsed"] == 0.);
    engine.local_control("play",0.).await?;
    wait_for(&engine, "local play", 8, |v| v["localPreview"]["elapsed"].as_f64().unwrap_or_default() > 0.45).await?;
    ensure!(first != engine.preview_frame().context("local play frame")?.2);
    engine.preview_options(false, false);
    let hidden = engine.status()["localPreview"]["elapsed"].clone();
    sleep(Duration::from_millis(300)).await;
    ensure!(engine.preview_frame().is_none() && engine.status()["localPreview"]["elapsed"] == hidden);
    engine.local_control("pause",0.).await?;
    engine.local_control("seek",2.5).await?;
    engine.preview_options(true,false);
    let seek = wait_for(&engine,"paused seek",8,ready).await?;
    ensure!(seek["localPreview"]["elapsed"] == 2.5 && seek["localPreview"]["paused"] == true);
    let reference = engine.preview_frame().context("local seek frame")?.2;
    ensure!(first != reference);
    let mut selected = media.clone();
    selected["audioTrack"] = json!(1);
    selected["subtitle"] = json!({"kind":"external","path":sidecar});
    selected["subStyle"] = json!("large");
    engine.replace_tracks("other".into(),selected.clone()).await?;
    ensure!(engine.preview_frame().is_some_and(|(_,_,p)| p.as_ptr() == reference.as_ptr()));
    engine.replace_tracks("file".into(),selected.clone()).await?;
    let labelled = wait_for(&engine,"local subtitle",8,ready).await?;
    let subtitle = engine.preview_frame().context("private subtitle frame")?.2;
    let changed = |a:&[u8],b:&[u8]|a.iter().zip(b).filter(|(x,y)|x.abs_diff(**y)>55).count();
    ensure!(changed(&reference,&subtitle)>1000,"missing subtitle at private paused position");
    ensure!(labelled["localPreview"]["paused"] == true && labelled["localPreview"]["elapsed"] == 2.5);
    ensure!(engine.state.monitor.test_audio().await? < 0.001,"private audio track did not change");
    engine.replace_tracks("file".into(),media.clone()).await?;
    wait_for(&engine,"clear local subtitle",8,ready).await?;
    ensure!(engine.preview_frame().is_some_and(|(_,_,p)| p == reference));
    engine.play("live".into(), media.clone(),0.).await?;
    ensure!(engine.status()["localPreview"].is_null());
    ensure!(engine.local_open("file".into(), media.clone()).await.is_err());
    wait_for(&engine,"broadcast",10,|v| v["running"] == true && engine.preview_frame().is_some()
        && v["progress"]["elapsed"].as_f64().is_some_and(|s|s > 0.6)).await?;
    let pause_start=Instant::now();
    engine.pause().await?;
    let frozen = |v:&Value| v["playback"]["stillReady"] == true && engine.preview_frame().is_some();
    let paused = wait_for(&engine,"air paused",8,frozen).await?;
    let freeze_ms=pause_start.elapsed().as_millis();
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Frame(800,450,_)));
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Unchanged));
    ensure!(paused["performance"]["events"].as_array().is_some_and(|events|
        events.iter().all(|e| e["kind"] != "pause")), "Current GOP freeze failed");
    for position in [1.1,4.2,0.3,2.5] { engine.seek(position).await?; }
    wait_for(&engine,"air paused seek",8,frozen).await?;
    let picture = engine.preview_frame().context("missing frozen picture")?.2;
    ensure!(reference.len() == picture.len());
    let mae = reference.iter().zip(picture.iter()).map(|(a,b)|u64::from(a.abs_diff(*b))).sum::<u64>() as f64
        / picture.len() as f64;
    ensure!(mae < 8., "Wrong paused frame, BGRA MAE {mae:.3}");
    let phone = engine.preview().await?;
    wait_for(&engine,"one-shot phone decoder",4,|_|engine.state.preview.held_ready()).await?;
    ensure!(phone.starts_with(&[0xff,0xd8]) && engine.preview().await? == phone);
    sleep(Duration::from_millis(330)).await;
    ensure!(engine.preview_frame().is_some_and(|(_,_,frame)|frame.as_ptr() == picture.as_ptr()));
    let revision = engine.status()["playback"]["revision"].clone();
    engine.replace_tracks("file".into(),selected.clone()).await?;
    ensure!(engine.status()["playback"]["revision"] == revision);
    engine.replace_tracks("live".into(),selected.clone()).await?;
    let labelled = wait_for(&engine,"air subtitle",8,frozen).await?;
    ensure!(labelled["playback"]["paused"] == true && labelled["progress"]["elapsed"] == 2.5);
    let marked = engine.preview_frame().context("broadcast subtitle frame")?.2;
    ensure!(changed(&picture,&marked)>1000, "missing subtitle on air");
    ensure!(engine.preview().await? != phone,"stale phone frame after track replacement");
    wait_for(&engine,"replacement phone decoder stopped",4,|_|engine.state.preview.held_ready()).await?;
    engine.replace_tracks("live".into(),selected).await?;
    ensure!(engine.status()["playback"]["revision"] == labelled["playback"]["revision"]);
    engine.resume().await?;
    wait_for(&engine,"resume with tracks",8,|v| v["progress"]["elapsed"].as_f64().is_some_and(|s|s > 2.8)).await?;
    engine.replace_tracks("live".into(),media.clone()).await?;
    let playing = wait_for(&engine,"live track switch",8,|v|v["playback"]["busy"] == false).await?;
    ensure!(playing["playback"]["paused"] == false && playing["progress"]["elapsed"].as_f64().is_some_and(|s|s>2.8));
    let (network,server) = clip_server(&file,OriginBehavior::default()).await?;
    engine.play("remote".into(),network,0.).await?;
    engine.pause().await?;
    let held = wait_for(&engine,"immediate HTTP pause",10,frozen).await?;
    ensure!(held["currentId"] == "remote" && held["playback"]["paused"] == true);
    let remote = engine.preview_frame().context("missing remote initial frame")?.2;
    ensure!(changed(&first,&remote) < changed(&reference,&remote),"wrong opening frame on immediate pause");
    engine.seek(2.5).await?;
    let held = wait_for(&engine,"HTTP paused seek",10,frozen).await?;
    ensure!(held["progress"]["elapsed"] == 2.5 && held["playback"]["paused"] == true);
    let moved = engine.preview_frame().context("missing remote seek frame")?.2;
    ensure!(changed(&reference,&moved) < changed(&first,&moved),"remote paused seek kept a previous video frame");
    ensure!(held["performance"]["events"].as_array().is_some_and(|ev| ev.iter().all(|e|e["kind"]!="pause")));
    server.abort();
    let _ = server.await;
    engine.seek(4.0).await?;
    let rollback = wait_for(&engine,"paused seek rollback",12,|s|frozen(s)
        && s["performance"]["events"].as_array().is_some_and(|ev|ev.iter().any(|e|e["kind"]=="pause"))).await?;
    ensure!(rollback["progress"]["elapsed"]==2.5 && rollback["playback"]["paused"]==true);
    ensure!(engine.preview_frame().is_some_and(|(_,_,p)|p.as_ptr()==moved.as_ptr()));
    engine.preview_options(false,false);
    ensure!(engine.preview_frame().is_none());
    engine.stop().await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    let mut audio_only = media;
    audio_only["hasVideo"] = json!(false);
    engine.local_open("audio".into(),audio_only).await?;
    engine.preview_options(true,false);
    engine.local_control("play",0.).await?;
    wait_for(&engine,"muted audio clock",3,|v|v["localPreview"]["elapsed"].as_f64().is_some_and(|s|s>0.2)).await?;
    ensure!(engine.preview_frame().is_none());
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    engine.local_control("stop",0.).await?;
    ensure!(engine.status()["localPreview"].is_null());
    engine.shutdown().await?;
    println!("PREVIEW 800x450 BGRA, local and HTTP pause/seek, live/private track and subtitle switch, stereo peak={peak:.5}, frozen_frame_mae={mae:.3}, pause_to_preview_ms={freeze_ms}");
    Ok(())
}

#[tokio::test]
#[ignore = "CI VM with FFmpeg + libx264"]
async fn encoded_bitrate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data:dir.path().to_path_buf(),directory:dir.path().join("tools") };
    let capabilities = ffmpeg::Features::detect(&tools).await;
    ffmpeg::probe_encoder(&tools,profile::Encoder::Cpu).await?;
    for (height,fps,bitrate) in [(480,30,600),(720,30,1500),(1080,60,8000)] {
        let p=profile::Profile{height,fps,bitrate,encoder:profile::Encoder::Cpu,remote:true,light:false};
        let cached=producer::Still::build(&tools,p,capabilities,ffmpeg::STANDBY).await?;
        let mut cycle=cached.start(0);
        let mut bytes=0;
        let mut keys=0;
        let mut packets=0;
        while cycle.time()<producer::LOOP_TICKS {
            let frame=cycle.take();
            bytes+=frame.as_ref().len();
            keys+=usize::from(frame.key);
            packets+=usize::from(!frame.video);
        }
        let wire=(bytes*8).div_ceil(1600) as u32;
        let limited=profile::Profile{bitrate:600,..p};
        println!("STANDBY {height}p{fps} target_kbps={bitrate} transport_kbps={wire} keys={keys} aac={packets}");
        ensure!(packets==75 && keys==4 && wire<=bitrate+128);
        ensure!(cached.compatible(limited)==(bitrate<=600 || wire<=600));
    }
    let (mut previous,mut previous_score) = (0.,0.);
    for rate in [1500,2500,4500,8000] {
        let config = json!({"outputMode":"local","quality":"720p","fps":60,"encoderMode":"cpu","videoBitrate":rate});
        let profile = profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
        let mut args = ffmpeg::base();
        ffmpeg::push(&mut args,&["-f","lavfi","-i","testsrc2=size=1280x720:rate=60:duration=5",
            "-f","lavfi","-i","sine=frequency=617:sample_rate=48000:duration=5",
            "-map","0:v","-map","1:a","-t","5"]);
        ffmpeg::output(&mut args,profile,ffmpeg::Video::Motion,capabilities);
        let mut command = tools.ffmpeg();
        command.args(args);
        let output = ffmpeg::collect(command,None,35).await?;
        ensure!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
        let mut parser = transport::Parser::default();
        let mut frames = parser.read(&output.stdout)?;
        frames.extend(parser.end()?);
        let mut bytes = 0;
        let mut pictures = 0;
        let mut idr = 0;
        let mut costs = Vec::new();
        for frame in frames.iter().filter(|f| f.video) {
            let raw = transport::elementary(frame.as_ref()).context("incomplete H.264 frame")?;
            bytes += raw.as_ref().len();
            costs.push(raw.as_ref().len());
            pictures += 1;
            idr += usize::from(raw.key);
        }
        let kbps = bytes as f64 * 8. / 5000.;
        println!("RATE requested_kbps={rate} measured_h264_kbps={kbps:.1} frames={pictures} idr={idr}");
        ensure!(pictures == 300 && idr == 10,"unexpected cadence");
        ensure!((kbps - f64::from(rate)).abs() < f64::from(rate)*0.20,"rate outside encoder tolerance");
        ensure!(kbps > previous * 1.20,"real bitrate did not change");
        // Use the very same five-second motion source and timestamp grid
        // for every rate. Check all decoded pictures, not just file size.
        let mut decode=tools.ffmpeg();
        decode.current_dir(dir.path()).args(ffmpeg::base()).args([
            "-threads","2","-xerror","-f","mpegts","-i","pipe:0","-f","lavfi","-i",
            "testsrc2=size=1280x720:rate=60:duration=5","-filter_complex",
            "[0:v]settb=1/60,setpts=N[decoded];[1:v]settb=1/60,setpts=N[reference];[decoded][reference]psnr=stats_file=rate.txt:shortest=1[out]",
            "-map","[out]","-an","-f","null","-",
        ]);
        let scored=ffmpeg::collect(decode,Some(&output.stdout),25).await?;
        ensure!(scored.status.success(),"{}",String::from_utf8_lossy(&scored.stderr));
        let scores=std::fs::read_to_string(dir.path().join("rate.txt"))?;
        let values=scores.lines().filter_map(|line|line.split_ascii_whitespace()
            .find_map(|field|field.strip_prefix("psnr_avg:")?.parse::<f64>().ok())).collect::<Vec<_>>();
        ensure!(values.len()==pictures && values.iter().all(|v|v.is_finite()),"incomplete H.264 quality scores");
        let mean=values.iter().sum::<f64>()/pictures as f64;
        let peak=costs.windows(60).map(|w|w.iter().sum::<usize>()).max().unwrap()*8/1000;
        let tail=costs[60..].iter().sum::<usize>()*8/4000;
        println!("RATE_QUALITY target={rate} mean_psnr_db={mean:.2} peak_1s_kbps={peak} last_4s_kbps={tail} ts_kbps={}",
            output.stdout.len()*8/5000);
        ensure!(mean>previous_score,"more bitrate did not improve the decoded reference");
        previous_score=mean;
        previous = kbps;
    }
    Ok(())
}

async fn view_rtsp(tools: Tools, url: String) -> Result<(usize, usize)> {
    let mut command = ffmpeg::command(tools.path("ffprobe"));
    command.args(["-hide_banner", "-loglevel", "error", "-rtsp_transport", "tcp",
        "-read_intervals", "%+11", "-show_entries", "packet=stream_index,pts_time", "-of", "json", "-i", &url]);
    let output = ffmpeg::collect(command, None, 30).await?;
    ensure!(output.status.success(), "RTSP reader: {}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let packets = value["packets"].as_array().context("RTSP packet list")?;
    let mut counts = [0; 2];
    let mut edges = [0.; 2];
    for track in 0..2 {
        let times: Vec<_> = packets.iter().filter(|p| p["stream_index"] == track)
            .filter_map(|p| p["pts_time"].as_str()?.parse::<f64>().ok()).collect();
        ensure!(times.len() > 200, "Too few samples for RTSP track {track}: {}", times.len());
        let delta: Vec<_> = times.windows(2).map(|p| p[1] - p[0]).collect();
        let gap = delta.iter().copied().fold(0.0, f64::max);
        ensure!(delta.iter().all(|d| *d >= -0.00001), "RTSP clock reversal on track {track}");
        ensure!(gap < 0.250, "RTSP gap of {gap:.4}s on track {track}");
        counts[track] = times.len();
        edges[track] = times[times.len() - 1] - times[0];
        println!("RTSP track={track} samples={} span={:.3}s max_gap={gap:.4}s", times.len(), edges[track]);
    }
    ensure!((edges[0] - edges[1]).abs() < 0.5, "RTSP spans differ: {edges:?}");
    Ok((counts[0], counts[1]))
}

async fn check_hls(base: &str) -> Result<()> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
    let playlist = format!("{base}/live.m3u8");
    let headers = client.head(&playlist).send().await?.error_for_status()?;
    ensure!(headers.headers()["cache-control"].to_str()?.contains("no-store"));
    let body = client.get(&playlist).send().await?.error_for_status()?.text().await?;
    ensure!(body.starts_with("#EXTM3U") && body.contains("PROGRAM-DATE-TIME"));
    ensure!(!body.contains("DISCONTINUITY") && !body.contains("ENDLIST"));
    let mut count = 0;
    for name in body.lines().filter(|line| line.starts_with("segment-")) {
        let bytes = client.get(format!("{base}/{name}")).send().await?.error_for_status()?.bytes().await?;
        ensure!(bytes.len() % 188 == 0 && bytes.chunks_exact(188).all(|p| p[0] == 0x47));
        let mut parser = transport::Parser::default();
        let mut frames = parser.read(&bytes)?;
        frames.extend(parser.end()?);
        ensure!(frames.first().is_some_and(|f| f.key) && frames.iter().any(|f| !f.video),
            "Segment requires IDR and AAC");
        count += 1;
    }
    ensure!(count > 0 && count <= 4);
    ensure!(client.get(format!("{base}/config.json")).send().await?.status().as_u16() == 404);
    Ok(())
}

/// Run a second copy of this test harness with an isolated PATH. Do not
/// mutate global environment variables while other tests are running.
#[cfg(target_os="linux")]
async fn first_launch(tools:&Tools) -> Result<()> {
    let mut child=ffmpeg::command(std::env::current_exe()?);
    child.args(["--exact","engine::tests::first_launch_child","--ignored","--nocapture"])
        .env("VRCAST_TEST_FFMPEG",tools.path("ffmpeg"))
        .env("VRCAST_TEST_MEDIAMTX",tools.path("mediamtx"))
        .env("VRCAST_NO_GPU","1")
        .env_remove("VRCAST_PORT").env_remove("VRCAST_RTSP_PORT")
        .env("PATH",&tools.directory);
    let output=ffmpeg::collect(child,None,40).await?;
    let log=String::from_utf8_lossy(&output.stdout);
    ensure!(output.status.success() && log.contains("FIRST_LAUNCH ready"),
        "first-launch worker failed: {log} {}",String::from_utf8_lossy(&output.stderr));
    if let Some(line)=log.lines().find(|line|line.contains("FIRST_LAUNCH ready")) {
        println!("{line}");
    }
    Ok(())
}

#[cfg(target_os="linux")]
#[tokio::test(flavor="multi_thread",worker_threads=2)]
#[ignore = "Only via the isolated child of live_pipeline"]
async fn first_launch_child() -> Result<()> {
    use std::{fs,os::unix::fs::symlink};
    let Some(encoder)=std::env::var_os("VRCAST_TEST_FFMPEG") else { return Ok(()); };
    let server=std::env::var_os("VRCAST_TEST_MEDIAMTX").context("no test media server")?;
    let root=tempfile::tempdir()?;
    let tools=Tools{data:root.path().to_owned(),directory:root.path().join("tools")};
    fs::create_dir(&tools.directory)?;
    let encoder_path=tools.path("ffmpeg");
    let server_path=tools.path("mediamtx");
    ensure!(encoder_path==tools.directory.join("ffmpeg") && server_path==tools.directory.join("mediamtx")
        && !encoder_path.exists() && !server_path.exists(),"worker discovered unrelated tools");
    let listener=output::fixture_http_listener()?;
    let config=settings(listener.local_addr()?.port());
    let engine=Engine::new(tools.data,tools.directory,config.clone())?;
    engine.configure(config.clone()).await?;
    let state=engine.status();
    ensure!(state["stream"]["ready"]==false && state["rtsp"]["available"]==false);
    ensure!(engine.play("blocked".into(),json!({"combinedUrl":root.path().join("clip.mp4")}),0.).await.is_err());
    // Both paths exist, neither component can launch yet. A retry must
    // recover even though the configured filenames stay identical.
    fs::write(&encoder_path,[])?;
    fs::write(&server_path,[])?;
    engine.configure(config.clone()).await?;
    let failed=|v:&Value| v["rtsp"]["error"].as_str().is_some_and(|s|!s.is_empty());
    wait_for(&engine,"incomplete tools",6,|v| failed(v) && v["stream"]["state"]=="offline").await?;
    let start=Instant::now();
    let ready=root.path().join("verified");
    symlink(encoder,&ready)?;
    fs::rename(&ready,&encoder_path)?;
    engine.configure(config.clone()).await?;
    let hls=wait_for(&engine,"partial HLS recovery",10,|v| failed(v) && v["stream"]["ready"]==true).await?;
    ensure!(hls["stream"]["error"]=="" && hls["rtsp"]["live"]==false);
    let staged=start.elapsed();
    symlink(server,&ready)?;
    fs::rename(&ready,&server_path)?;
    engine.configure(config.clone()).await?;
    let restored=wait_for(&engine,"RTSP recovery",15,|v| v["rtsp"]["live"]==true
        && v["stream"]["ready"]==true && v["stream"]["latest"]!=hls["stream"]["latest"]).await?;
    ensure!(restored["stream"]["error"]=="" && restored["rtsp"]["error"]=="");
    engine.configure(config).await?;
    ensure!(engine.status()["rtsp"]["live"]==true,"repeat refresh restarted a healthy listener");
    engine.shutdown().await?;
    println!("FIRST_LAUNCH ready absent -> incomplete -> HLS -> HLS+RTSP, hls_ms={} total_ms={} restarts=0",
        staged.as_millis(),start.elapsed().as_millis());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "CI VM with FFmpeg + ffprobe + MediaMTX 1.20.1"]
async fn live_pipeline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tools = Tools { data: dir.path().to_path_buf(), directory: dir.path().join("tools") };
    for name in ["ffmpeg", "ffprobe", "mediamtx"] {
        ensure!(tools.path(name).is_file(), "{name} missing from VM tools");
    }
    #[cfg(target_os="linux")]
    first_launch(&tools).await?;
    let file = dir.path().join("кино sample.mp4");
    synthesize(&tools, &file).await?;
    let listener = output::fixture_http_listener()?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    let engine = Engine::new(tools.data.clone(), tools.directory.clone(), config.clone())?;
    let router = engine.routes();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let base = format!("http://127.0.0.1:{port}/stream");
    let output = wait_for(&engine, "idle HLS + RTSP", 20, |v| v["stream"]["ready"] == true && v["rtsp"]["live"] == true).await?;
    ensure!(engine.recover_video(output["playback"]["revision"].as_u64().unwrap()).await.is_err());
    ensure!(engine.preview().await?.starts_with(b"\x89PNG"));
    check_hls(&base).await?;
    let url = output["rtsp"]["url"].as_str().context("RTSP URL")?.to_owned();
    let viewer = tokio::spawn(view_rtsp(tools.clone(), url));
    let (levels,mut energy)=tokio::sync::watch::channel(0);
    let stream=engine.clone();
    let meter=tokio::spawn(async move{stream.monitor_energy(&levels).await;});
    let media = json!({"combinedUrl":file,"cached":true,"hasVideo":true,"hasAudio":true,"duration":6.0});
    engine.play("first".into(), media.clone(), 0.).await?;
    let playing = |v:&Value| v["activeKind"] == "queue" && v["playback"]["busy"] == false;
    wait_for(&engine, "play", 10, playing).await?;
    let level=*tokio::time::timeout(Duration::from_secs(2),energy.wait_for(|v|*v>25)).await??;
    eprintln!("WALLPAPER viewer_aac_level={level}");
    meter.abort();
    let _=meter.await;
    let frame = engine.preview().await?;
    ensure!(frame.starts_with(&[0xff, 0xd8]) && frame.ends_with(&[0xff, 0xd9]));
    sleep(Duration::from_millis(700)).await;
    engine.pause().await?;
    ensure!(engine.status()["playback"]["paused"] == true);
    engine.seek(1.25).await?;
    sleep(Duration::from_millis(800)).await;
    ensure!(engine.status()["progress"]["elapsed"] == 1.25, "Paused seek drifted");
    let revision=engine.status()["playback"]["revision"].as_u64().unwrap();
    engine.recover_video(revision).await?;
    let still=wait_for(&engine,"recovered paused picture",8,|v| v["playback"]["stillReady"]==true).await?;
    ensure!(still["playback"]["paused"]==true && still["progress"]["elapsed"]==1.25);
    ensure!(engine.recover_video(revision).await.is_err(),"stale restart accepted");
    engine.resume().await?;
    wait_for(&engine, "resume", 8, playing).await?;
    config["videoBitrate"] = json!(2500);
    engine.configure(config).await?;
    wait_for(&engine, "bitrate", 8, |v| playing(v) && v["performance"]["outputProfile"]["bitrateKbps"] == 2500).await?;
    let mut events = engine.subscribe();
    engine.queue_next("second".into(), media.clone()).await?;
    let before=engine.status();
    let revision=before["playback"]["revision"].as_u64().unwrap();
    engine.recover_video(revision).await?;
    let recovered=wait_for(&engine,"recovered playing picture",5,|v| playing(v)
        && v["performance"]["quality"]["manualRestarts"]==2).await?;
    ensure!(recovered["rtsp"]["url"]==output["rtsp"]["url"] && recovered["currentId"]=="first");
    ensure!(recovered["performance"]["outputProfile"]==before["performance"]["outputProfile"]);
    ensure!(recovered["progress"]["elapsed"].as_f64()>=before["progress"]["elapsed"].as_f64());
    let state = wait_for(&engine, "pre-roll", 11, |v| playing(v) && v["currentId"] == "second").await?;
    let mut advanced = false;
    while let Ok(event) = events.try_recv() {
        if matches!(event, Event::Advanced(id) if id == "second") { advanced = true; }
    }
    ensure!(advanced, "Missing automatic queue transition");
    ensure!(engine.recover_video(revision).await.is_err(),"late restart accepted after automatic transition");
    ensure!(state["performance"]["quality"]["freezes"] == 0);
    ensure!(state["performance"]["maxLiveLatencySec"].as_f64().unwrap_or_default() < 1.);
    check_hls(&base).await?;
    engine.queue_next("cancelled".into(), media).await?;
    engine.queue_next(String::new(), Value::Null).await?;
    let counts = viewer.await??;
    println!("Native HLS + RTSP viewer packets={counts:?}, max edge lag={}s", state["performance"]["maxLiveLatencySec"]);
    engine.stop().await?;
    ensure!(engine.status()["running"] == false);
    check_hls(&base).await?;
    engine.shutdown().await?;
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Loopback TCP and UDP port conflicts with real MediaMTX and FFmpeg on hosted CI"]
async fn rtsp_recovers_from_udp_bind_conflict_at_the_same_url() -> Result<()> {
    use std::net::{Ipv4Addr, UdpSocket};
    use tokio_util::task::AbortOnDropHandle;

    let dir = tempfile::tempdir()?;
    let tools = Tools { data: dir.path().to_owned(), directory: dir.path().join("tools") };
    for name in ["ffmpeg", "mediamtx"] {
        ensure!(tools.path(name).is_file(), "{name} missing from VM tools");
    }

    // An unrelated process bound to the TCP RTSP port must receive no SDP.
    {
        let http = output::fixture_http_listener()?;
        let port = http.local_addr()?.port();
        let rtsp = port + 1;
        let stranger = TcpListener::bind((Ipv4Addr::LOCALHOST, rtsp)).await?;
        let engine = Engine::new(tools.data.join("tcp"), tools.directory.clone(), settings(port))?;
        let state = wait_for(&engine, "RTSP TCP conflict with HLS still ready", 20, |v|
            v["stream"]["ready"] == true
                && v["rtsp"]["error"].as_str().is_some_and(|s| s.starts_with("TCP-порт RTSP занят."))
        ).await?;
        ensure!(state["rtsp"]["available"] == false && state["rtsp"]["url"] == "");
        ensure!(tokio::time::timeout(Duration::from_millis(300), stranger.accept()).await.is_err(),
            "The publisher connected to an unrelated TCP listener");
        engine.shutdown().await?;
        println!("RTSP_BIND tcp={rtsp} conflict_detected=true foreign_connections=0 hls_ready=true");
    }

    let http = output::fixture_http_listener()?;
    let port = http.local_addr()?.port();
    let rtsp = port + 1;
    let reserved_rtp = (rtsp + 2) & !1;
    let occupied = UdpSocket::bind((Ipv4Addr::LOCALHOST, reserved_rtp))?;
    let engine = Engine::new(tools.data.join("udp"), tools.directory.clone(), settings(port))?;
    let routes = engine.routes();
    let _http = AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(http, routes).await }));
    let ready = wait_for(&engine, "RTSP and HLS with default RTP held", 20, |v|
        v["stream"]["ready"] == true && v["rtsp"]["live"] == true
    ).await?;
    let url = format!("rtsp://127.0.0.1:{rtsp}/live");
    ensure!(ready["rtsp"]["url"].as_str() == Some(url.as_str()) && ready["rtsp"]["error"] == "");

    for transport in ["tcp", "udp"] {
        let mut reader = tools.ffmpeg();
        reader.args(["-hide_banner", "-loglevel", "error", "-xerror", "-rtsp_transport", transport,
            "-i", &url, "-t", "2", "-map", "0:v:0", "-map", "0:a:0", "-threads:v", "1",
            "-f", "framecrc", "pipe:1"]);
        let decoded = ffmpeg::collect(reader, None, 18).await?;
        ensure!(decoded.status.success() && decoded.stderr.is_empty(), "{transport} decode: {}",
            String::from_utf8_lossy(&decoded.stderr));
        let text = String::from_utf8(decoded.stdout)?;
        let pictures = text.lines().filter(|line| line.starts_with("0,")).count();
        let audio = text.lines().filter(|line| line.starts_with("1,")).count();
        ensure!(pictures > 30 && audio > 50, "{transport} decoded only {pictures} pictures and {audio} audio frames");
        ensure!(engine.status()["rtsp"]["url"].as_str() == Some(url.as_str()));
        println!("RTSP_BIND reserved_rtp={reserved_rtp} rtsp={rtsp} transport={transport} pictures={pictures} audio_frames={audio}");
    }
    engine.shutdown().await?;
    drop(occupied);
    Ok(())
}
