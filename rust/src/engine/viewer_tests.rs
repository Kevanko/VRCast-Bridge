//! Use the actual browser entry point and the real hls.js bundle. The two
//! players run on the same guest as the broadcaster, without a public URL.
use super::*;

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
    ensure!(matches!(idle,0|12|600|1200|1860|3600));
    let titles=std::env::var("VRCAST_WATCH_TITLES").unwrap_or_else(|_|"2".into()).parse::<u64>()?;
    ensure!(matches!(titles,2|10|30|302));
    let mut sandbox=Sandbox::start(&tools,720,30).await?;
    let result=async {
        let direct=std::env::var("VRCAST_WATCH_PATH").as_deref()==Ok("direct");
        if !direct {
            sandbox.config["outputMode"]=json!("tunnel");
            sandbox.config["tunnelBudgetKbps"]=json!(4500);
            sandbox.config["tunnelStartOffset"]=json!(2.);
            sandbox.engine.configure(sandbox.config.clone()).await?;
        }
        // The script and all media have the same browser origin. Both media
        // clients must cross the paced link, including the first probe.
        let edge=tunnel::Edge::with_routes(&sandbox.base,6400,45,crate::phone::viewer_routes()).await?;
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
        timeout(Duration::from_secs(if probes{100}else{52}),startup).await??;
        let engine=&sandbox.engine;
        if idle>0 {
            engine.play("initial".into(),a.clone(),0.).await?;
            wait_for(engine,"watch initial",10,|s|s["progress"]["elapsed"].as_f64().unwrap_or_default()>6.).await?;
            engine.stop().await?;
            let started=Instant::now();
            let mut last=edge.requests();
            while started.elapsed().as_secs()<idle {
                sleep(Duration::from_secs(1)).await;
                let status=engine.status();
                ensure!(status["rtsp"]["url"]==sandbox.rtsp && status["stream"]["ready"]==true
                    && status["rtsp"]["live"]==true,"link expired during browser standby");
                if child.try_wait()?.is_some() {
                    while let Some(line)=out.next_line().await?{println!("{line}");}
                    bail!("browser exited during standby");
                }
                if started.elapsed().as_secs()%30==0 {
                    let now=edge.requests();
                    println!("WATCH standby_s={} manifests={} segments={}",started.elapsed().as_secs(),now[0],now[1]);
                    ensure!(now[1]>last[1],"no new segments requested");
                    last=now;
                }
            }
        }
        let _pressure=Pressure::new();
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
            let mut switching=Some(Instant::now());
            loop {
                tokio::select!{
                    line=out.next_line()=>if let Some(line)=line?{println!("{line}");}else{break;},
                    _=poll.tick(),if titles>2=>{
                        let state=engine.status();
                        // stream.ready tracks the *requested* profile. During a resize
                        // the ring must keep serving the previous complete rendition
                        // until an IDR for the replacement has been segmented.
                        let health=engine.state.hls.health();
                        ensure!(state["rtsp"]["url"]==sandbox.rtsp && state["rtsp"]["live"]==true
                            && health.ready(),"origin failed during title {active}, age={:?}, live={}",
                            health.age,state["rtsp"]["live"]);
                        if let Some(start)=switching {
                            if state["stream"]["ready"]==true && health.shape==profile {
                                println!("WATCH resized={profile:?} after_ms={}",start.elapsed().as_millis());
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
                            active=next;
                            if next+1<titles {
                                engine.queue_next(format!("title-{}",next+1),if next%2==1{a.clone()}else{b.clone()}).await?;
                            }
                            if next==1 {
                                ensure!(switching.is_none(),"480p output was never ready");
                                profile=(720,30);
                                switching=Some(Instant::now());
                                for key in ["quality","mediaQuality"]{sandbox.config[key]=json!("720p");}
                                engine.configure(sandbox.config.clone()).await?;
                            }
                        }
                    }
                }
            }
            ensure!(child.wait().await?.success(),"browser playback or recovery failed");
            if titles>2 {ensure!(active+1==titles && switching.is_none(),"short queue after {active} transitions");}
            Ok::<_,anyhow::Error>(())
        }).await??;
        ensure!(engine.status()["performance"]["quality"]["manualRestarts"]==1);
        println!("WATCH idle_s={idle} direct={direct} simulated_link_kbps=6400 delay_ms=45..255 requests={:?}",edge.requests());
        Ok::<_,anyhow::Error>(())
    }.await;
    sandbox.close().await?;
    result
}
