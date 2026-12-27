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
        timeout(Duration::from_secs(52),startup).await??;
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
        engine.play("first".into(),a,0.).await?;
        engine.queue_next("next".into(),b).await?;
        let before=wait_for(engine,"live browser recovery",7,|s|
            s["currentId"]=="first" && s["progress"]["elapsed"].as_f64().unwrap_or_default()>3.).await?;
        engine.recover_video(before["playback"]["revision"].as_u64().unwrap()).await?;
        wait_for(engine,"live browser resize",6,|s|
            s["progress"]["elapsed"].as_f64().unwrap_or_default()>6.).await?;
        for key in ["quality","mediaQuality"]{sandbox.config[key]=json!("480p");}
        engine.configure(sandbox.config.clone()).await?;
        timeout(Duration::from_secs(40),async{
            while let Some(line)=out.next_line().await?{println!("{line}");}
            ensure!(child.wait().await?.success(),"browser playback or recovery failed");
            Ok::<_,anyhow::Error>(())
        }).await??;
        ensure!(engine.status()["performance"]["quality"]["manualRestarts"]==1);
        println!("WATCH idle_s={idle} direct={direct} simulated_link_kbps=6400 delay_ms=45..255 requests={:?}",edge.requests());
        Ok::<_,anyhow::Error>(())
    }.await;
    sandbox.close().await?;
    result
}
