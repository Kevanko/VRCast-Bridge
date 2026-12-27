//! Use the actual browser entry point and the real hls.js bundle. All players
//! run on the same guest as the broadcaster, without a public URL.
use super::*;

const PLAIN_WATCH: &str = r#"<!doctype html>
<meta charset="utf-8">
<title>Watch memory trial</title>
<style>body{margin:0;overflow:hidden}iframe{display:block;border:0}</style>
<iframe src="/watch" width="960" height="760" allow="autoplay" title="Watch"></iframe>
<script>
const frame = document.querySelector('iframe');
const heights = new Set();
let lastFrames = 0, lastPicture = 0, longestFreeze = 0, maxHistory = 0;
async function report() {
  try {
    const v = frame.contentDocument?.getElementById('v');
    if (!v) return;
    const {totalVideoFrames, droppedVideoFrames} = v.getVideoPlaybackQuality();
    const frames = totalVideoFrames - droppedVideoFrames;
    const now = performance.now();
    if (frames > lastFrames) lastPicture = now;
    if (lastPicture) longestFreeze = Math.max(longestFreeze, now - lastPicture);
    lastFrames = frames;
    const b = v.buffered, at = v.currentTime;
    const history = b.length ? Math.max(0, at - b.start(0)) : 0;
    const ahead = b.length ? Math.max(0, b.end(b.length - 1) - at) : 0;
    maxHistory = Math.max(maxHistory, history);
    if (v.videoHeight) heights.add(v.videoHeight);
    await fetch('/watch-plain/metrics', {
      method:'POST', headers:{'Content-Type':'application/json'},
      body:JSON.stringify({ms:Math.round(now), at, frames, dropped:droppedVideoFrames,
        history, ahead, max_history:maxHistory, freeze_ms:Math.round(longestFreeze),
        heights:[...heights], viewport:[frame.contentWindow.innerWidth,frame.contentWindow.innerHeight],
        ready:!v.paused && v.readyState >= 2 && at > 0.1, error:v.error?.code || 0})
    });
  } finally {
    setTimeout(report, 1000);
  }
}
report();
</script>"#;

fn plain_watch_routes(routes: axum::Router) -> axum::Router {
    use axum::{Json, extract::DefaultBodyLimit, http::{StatusCode, header}, routing::get};
    use serde_json::Value;
    use std::sync::Mutex;

    let latest = Arc::new(Mutex::new(Value::Null));
    routes
        .route("/watch-plain", get(|| async {
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8"),
              (header::CACHE_CONTROL, "no-store"),
              (header::CONTENT_SECURITY_POLICY, "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-src 'self'; connect-src 'self'; frame-ancestors 'none'")], PLAIN_WATCH)
        }))
        .route("/watch-plain/metrics", get({
            let latest = Arc::clone(&latest);
            move || {
                let latest = Arc::clone(&latest);
                async move { Json(latest.lock().expect("plain watch metrics").clone()) }
            }
        }).post(move |Json(update): Json<Value>| {
            let latest = Arc::clone(&latest);
            async move {
                *latest.lock().expect("plain watch metrics") = update;
                StatusCode::NO_CONTENT
            }
        }).layer(DefaultBodyLimit::max(2048)))
}

// Constrain only this sandbox's file transcoders. The host, browser,
// publisher, network emulator and application options are unchanged.
fn limit_file_encoders(tools:&Tools)->Result<u32> {
    use std::os::unix::fs::{PermissionsExt,symlink};
    let status=std::fs::read_to_string("/proc/self/status")?;
    let core=status.lines().find_map(|line|line.strip_prefix("Cpus_allowed_list:"))
        .and_then(|list|list.trim().split(['-',',']).next()).context("no guest CPU")?.parse::<u32>()?;
    let program=tools.path("ffmpeg");
    ensure!(program.is_absolute() && program.is_file() && std::path::Path::new("/usr/bin/taskset").is_file());
    std::fs::create_dir_all(&tools.directory)?;
    symlink(program,tools.directory.join("original-ffmpeg"))?;
    let wrapper=tools.directory.join("ffmpeg");
    std::fs::write(&wrapper,format!(r#"#!/bin/sh
exe="$(dirname "$0")/original-ffmpeg"
for arg in "$@"; do
    case "$arg" in
        */resume-617.mp4|*/resume-883.mp4) exec /usr/bin/taskset --cpu-list {core} "$exe" "$@" ;;
    esac
done
exec "$exe" "$@"
"#))?;
    std::fs::set_permissions(&wrapper,std::fs::Permissions::from_mode(0o700))?;
    println!("WATCH restricted_file_encoders=1 logical_cpu={core}");
    Ok(core)
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
#[ignore="GitHub Linux guest with Chrome and Playwright"]
async fn browser_playout() -> Result<()> {
    for (name,value) in [("RUNNER_ENVIRONMENT","github-hosted"),("VRCAST_OFFLINE","1"),
        ("VRCAST_NO_TOOL_DOWNLOAD","1")] {
        ensure!(std::env::var(name).as_deref()==Ok(value));
    }
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    let a=fixture(&tools,false).await?;
    let b=fixture(&tools,true).await?;
    let idle=std::env::var("VRCAST_WATCH_IDLE").unwrap_or_else(|_|"0".into()).parse::<u64>()?;
    ensure!(matches!(idle,0|12|600|1200|1860|3600|5400));
    let titles=std::env::var("VRCAST_WATCH_TITLES").unwrap_or_else(|_|"2".into()).parse::<u64>()?;
    ensure!(matches!(titles,2|10|30|302));
    let edits=std::env::var("VRCAST_WATCH_SWITCH").as_deref()==Ok("1");
    ensure!(!edits || titles>=10);
    let restricted=std::env::var("VRCAST_WATCH_TIGHT").unwrap_or_default();
    let restricted_core=if matches!(restricted.as_str(),"1"|"2"|"3") {
        // Contention starts after standby. Exercise the same ten-title
        // sequence after the long idle interval without burning a core
        // or changing the memory baseline during the idle measurement.
        ensure!(edits && titles==10);
        Some(limit_file_encoders(&tools)?)
    }else{None};
    let mut sandbox=Sandbox::start(&tools,720,30).await?;
    let result=async {
        let direct=std::env::var("VRCAST_WATCH_PATH").as_deref()==Ok("direct");
        if !direct {
            sandbox.config["outputMode"]=json!("tunnel");
            sandbox.config["tunnelBudgetKbps"]=json!(4500);
            sandbox.config["tunnelStartOffset"]=json!(2.);
            sandbox.engine.configure(sandbox.config.clone()).await?;
        }
        // Mount the asset routes directly on this loopback edge. The phone
        // guard's frame-ancestors policy stays in place on the real server.
        let plain=std::env::var("VRCAST_WATCH_PLAIN").as_deref()==Ok("1");
        let routes=crate::phone::viewer_routes();
        let routes=if plain { plain_watch_routes(routes) } else { routes };
        let edge=tunnel::Edge::with_routes(&sandbox.base,6400,45,routes).await?;
        let playlist=edge.playlist();
        let origin=playlist.strip_suffix("/stream/live.m3u8").context("local origin")?;
        let mut chrome=ffmpeg::command("python");
        chrome.args(["-u","qa/viewer.py",origin,&idle.to_string()]).stdin(Stdio::piped()).stderr(Stdio::inherit());
        let mut child=chrome.spawn()?;
        let mut out=BufReader::new(child.stdout.take().context("missing browser pipe")?).lines();
        let startup=async {
            while let Some(line)=out.next_line().await?{
                println!("{line}");
                if line=="WATCH_READY"{return Ok::<_,anyhow::Error>(());}
            }
            bail!("Browser did not confirm playback");
        };
        let probes=std::env::var("VRCAST_WATCH_PROBE_DROP").as_deref()==Ok("1");
        let startup_secs=(if probes{100}else{52})+if plain{16}else{0};
        timeout(Duration::from_secs(startup_secs),startup).await??;
        let engine=&sandbox.engine;
        if idle>0 {
            engine.play("initial".into(),a.clone(),0.).await?;
            wait_for(engine,"watch initial",10,|s|s["progress"]["elapsed"].as_f64().unwrap_or_default()>6.).await?;
            engine.stop().await?;
            let started=Instant::now();
            let mut poll=tokio::time::interval(Duration::from_secs(1));
            poll.reset();
            let mut last=edge.requests();
            let mut next_log=30;
            loop {
                tokio::select! {
                    line=out.next_line()=>match line? {
                        Some(line)=>println!("{line}"),
                        None=>bail!("browser exited during standby"),
                    },
                    _=poll.tick()=>{
                        let elapsed=started.elapsed().as_secs();
                        let status=engine.status();
                        ensure!(status["rtsp"]["url"]==sandbox.rtsp && status["stream"]["ready"]==true
                            && status["rtsp"]["live"]==true,"link expired during browser standby");
                        if elapsed>=next_log {
                            let now=edge.requests();
                            println!("WATCH standby_s={elapsed} manifests={} segments={}",now[0],now[1]);
                            ensure!(now[1]>last[1],"no new segments requested");
                            last=now;
                            next_log=elapsed+30;
                        }
                        if elapsed>=idle { break; }
                    }
                }
            }
        }
        let pressure=Pressure::new();
        let extra=(restricted=="3").then(Pressure::new);
        for load in std::iter::once(&pressure).chain(extra.iter()) {
            let Some(core)=restricted_core.filter(|_|restricted!="1") else {break;};
            // Only our just-created CPU pressure thread, in this test
            // process. No changes to the CI host or to unrelated threads.
            let tid=load.tid.context("missing test pressure thread")?;
            ensure!(load.worker.as_ref().is_some_and(|thread|!thread.is_finished())
                && std::path::Path::new(&format!("/proc/self/task/{tid}")).is_dir());
            let pin=std::process::Command::new("/usr/bin/taskset")
                .args(["--cpu-list","--pid",&core.to_string(),&tid.to_string()]).output()?;
            ensure!(pin.status.success(),"failed to bind the test load");
            println!("WATCH contention logical_cpu={core} pressure_ms=12 rest_ms=18");
        }
        let hz=std::process::Command::new("getconf").arg("CLK_TCK").output().ok()
            .and_then(|o|String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok()).unwrap_or(100.);
        let play=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
        child.stdin.take().context("missing control pipe")?.write_all(format!("{play}\n").as_bytes()).await?;
        engine.play("first".into(),a.clone(),0.).await?;
        engine.queue_next("title-1".into(),b.clone()).await?;
        let before=wait_for(engine,"live browser recovery",7,|s|
            s["currentId"]=="first" && s["progress"]["elapsed"].as_f64().unwrap_or_default()>3.).await?;
        engine.recover_video(before["playback"]["revision"].as_u64().unwrap()).await?;
        wait_for(engine,"live browser resize",6,|s|
            s["progress"]["elapsed"].as_f64().unwrap_or_default()>6.).await?;
        for key in ["quality","mediaQuality"]{sandbox.config[key]=json!("480p");}
        engine.configure(sandbox.config.clone()).await?;
        timeout(Duration::from_secs(40+12*(titles-2)),async{
            let mut active=0;
            let mut poll=tokio::time::interval(Duration::from_millis(250));
            let mut profile=(480,30);
            // Edits land inside the clip rather than coinciding with the
            // queue boundary. Cover FPS-only, size-only, manual rate, back
            // to automatic and changing multiple values in one request.
            let changes=[
                (480,60,2200,2200),(720,60,3000,3000),(720,60,1800,1800),
                (720,60,0,4500),(1080,30,3600,3600),(1080,60,4200,4200),
                (480,30,1500,1500),(720,30,0,3200),
            ];
            let mut applied=0;
            let mut target_rate=None;
            let mut switching=Some(Instant::now());
            let mut last_update=0;
            let mut work=Cost{load_tid:pressure.tid,..Cost::default()};
            let mut other=Cost{load_tid:extra.as_ref().and_then(|p|p.tid),..Cost::default()};
            let mut pinned=0;
            let mut last_file=None;
            loop {
                tokio::select!{
                    line=out.next_line()=>if let Some(line)=line?{println!("{line}");}else{break;},
                    _=poll.tick(),if titles>2=>{
                        let state=engine.status();
                        // stream.ready tracks the *requested* profile. During a resize
                        // the ring must keep serving the previous complete rendition
                        // until an IDR for the replacement has been segmented.
                        let health=engine.state.hls.health();
                        if let Some(core)=restricted_core && (active==6 || active==7) && health.shape==(1080,60) {
                            let before=work.ticks.clone();
                            let start=work.elapsed;
                            work.sample();
                            if extra.is_some(){other.sample();}
                            let mut cpu=[0.;2];
                            let mut workers=[0;2];
                            for (id,ticks) in &work.ticks {
                                let status=std::fs::read_to_string(format!("/proc/{id}/status")).unwrap_or_default();
                                if status.lines().any(|l|l.starts_with("Name:") && l.ends_with("original-ffmpeg")){
                                    // Direct children of this test only. Identify the two
                                    // synthetic inputs without writing paths to the log.
                                    let args=std::fs::read(format!("/proc/{id}/cmdline")).unwrap_or_default();
                                    let Some(index)=[b"/resume-617.mp4",b"/resume-883.mp4"].iter().position(|name|
                                        args.split(|&v|v==0).any(|s|s.ends_with(*name))) else { continue; };
                                    // Title 7 changes resolution on the same input. The
                                    // replacement seeks, the on-air encoder started at 0.
                                    let index=if active==7 {
                                        usize::from(args.split(|&v|v==0).any(|s|s==b"-ss"))
                                    } else {index};
                                    let affinity=status.lines().find_map(|l|l.strip_prefix("Cpus_allowed_list:"))
                                        .unwrap_or_default().trim();
                                    ensure!(affinity==core.to_string(),"file encoder affinity lost");
                                    pinned+=1;
                                    workers[index]+=1;
                                    cpu[index]+=100.*ticks.saturating_sub(before.get(id).copied().unwrap_or_default()) as f64
                                        /(hz*(work.elapsed-start).max(0.01));
                                }
                            }
                            let elapsed=state["progress"]["elapsed"].as_f64().unwrap_or_default();
                            if work.elapsed>start && active==7 {
                                println!("WATCH downshift elapsed_ms={:.0} current={:.1} replacement={:.1} workers={workers:?} lag_ms={:.0}",
                                    elapsed*1000.,cpu[0],cpu[1],state["performance"]["edgeLagSec"].as_f64().unwrap_or_default()*1000.);
                            }else if work.elapsed>start && (elapsed>=8. || last_file!=Some(workers)) {
                                println!("WATCH overlap elapsed_ms={:.0} current={:.1} next={:.1} workers={workers:?} lag_ms={:.0}",
                                    elapsed*1000.,cpu[0],cpu[1],state["performance"]["edgeLagSec"].as_f64().unwrap_or_default()*1000.);
                            }
                            last_file=Some(workers);
                        }
                        if edits && active<10 && health.updated!=last_update {
                            let gap=if last_update==0{0}else{health.updated.saturating_sub(last_update)};
                            last_update=health.updated;
                            let perf=&state["performance"];
                            println!("WATCH publish={} title={active} gap={gap} ratio={:.3} t={} height={} fps={} lag_ms={:.0} retries={} slow={} cores={}",
                                health.latest,health.ratio,health.updated as i128-play as i128,
                                health.shape.0,health.shape.1,perf["edgeLagSec"].as_f64().unwrap_or_default()*1000.,
                                perf["quality"]["handoffRetries"],perf["quality"]["slowSpells"],std::thread::available_parallelism().map_or(0,usize::from));
                        }
                        ensure!(state["rtsp"]["url"]==sandbox.rtsp && state["rtsp"]["live"]==true
                            && health.ready(),"origin failed during title {active}, age={:?}, live={}",
                            health.age,state["rtsp"]["live"]);
                        if let Some(start)=switching {
                            ensure!(state["stream"]["serving"]==true,"withdrew the HLS link during a live profile change");
                            let perf=&state["performance"];
                            if state["stream"]["ready"]==true && health.shape==profile
                                && target_rate.is_none_or(|rate:i32| perf["outputProfile"]["bitrateKbps"]==rate
                                    && perf["pendingProfile"]==false) {
                                println!("WATCH resized={profile:?} after_ms={} kbps={} title={active} handoffs={}",
                                    start.elapsed().as_millis(),perf["outputProfile"]["bitrateKbps"],
                                    perf["quality"]["handoffApplied"]);
                                switching=None;
                            } else {
                                ensure!(start.elapsed()<Duration::from_secs(5),
                                    "profile switch stalled: {:?} -> {profile:?}",health.shape);
                            }
                        } else {
                            ensure!(state["stream"]["ready"]==true && health.shape==profile,
                                "profile lost during title {active}: {:?}",health.shape);
                        }
                        let next=active+1;
                        if state["currentId"]==format!("title-{next}"){
                            if active==6 && restricted_core.is_some() {
                                let first=100.*work.load_busy as f64/(hz*work.elapsed.max(0.01));
                                let second=100.*other.load_busy as f64/(hz*other.elapsed.max(0.01));
                                let tree=100.*work.busy as f64/(hz*work.elapsed.max(0.01));
                                println!("WATCH cost1080 pinned_samples={pinned} load_pct={first:.1}+{second:.1} broadcaster_core_pct={:.1} seconds={:.2}",
                                    tree-first-second,work.elapsed);
                                ensure!(pinned>=8,"missing pinned file encoder");
                            }
                            active=next;
                            if next+1<titles {
                                engine.queue_next(format!("title-{}",next+1),if next%2==1{a.clone()}else{b.clone()}).await?;
                            }
                            if next==1 && !edits {
                                ensure!(switching.is_none(),"480p output was never ready");
                                profile=(720,30);
                                switching=Some(Instant::now());
                                for key in ["quality","mediaQuality"]{sandbox.config[key]=json!("720p");}
                                engine.configure(sandbox.config.clone()).await?;
                            }
                        }
                        if edits && applied<changes.len() && active==applied as u64+1
                            && state["progress"]["elapsed"].as_f64().unwrap_or_default()>3. {
                            ensure!(switching.is_none(),"unsettled previous change on title {active}");
                            let (height,fps,requested,effective)=changes[applied];
                            profile=(height,fps);
                            target_rate=Some(effective);
                            switching=Some(Instant::now());
                            for key in ["quality","mediaQuality"]{sandbox.config[key]=json!(format!("{height}p"));}
                            for key in ["fps","mediaFps"]{sandbox.config[key]=json!(fps);}
                            sandbox.config["videoBitrate"]=json!(requested);
                            println!("WATCH edit={active} height={height} fps={fps} requested={requested}");
                            engine.configure(sandbox.config.clone()).await?;
                            applied+=1;
                        }
                    }
                }
            }
            ensure!(child.wait().await?.success(),"browser playback or recovery failed");
            if titles>2 {ensure!(active+1==titles && switching.is_none(),"short queue after {active} transitions");}
            ensure!(!edits || applied==changes.len(),"missed live quality changes");
            Ok::<_,anyhow::Error>(())
        }).await??;
        ensure!(engine.status()["performance"]["quality"]["manualRestarts"]==1);
        println!("WATCH idle_s={idle} direct={direct} simulated_link_kbps=6400 delay_ms=45..255 requests={:?}",edge.requests());
        Ok::<_,anyhow::Error>(())
    }.await;
    sandbox.close().await?;
    result
}
