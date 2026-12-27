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
    let mut sandbox=Sandbox::with_routes(&tools,720,30,crate::phone::viewer_routes()).await?;
    let result=async {
        let origin=sandbox.base.strip_suffix("/stream").context("local origin")?;
        let mut chrome=ffmpeg::command("python");
        chrome.args(["-u","qa/viewer.py",origin]).stderr(Stdio::inherit());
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
        Ok::<_,anyhow::Error>(())
    }.await;
    sandbox.close().await?;
    result
}
