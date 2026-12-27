//! Decode the AAC elementary stream separately from HLS or RTSP. Each
//! sample at a queue join can be assigned to an exact 1024-sample packet.
use super::*;

async fn pcm(tools:&Tools,encoded:&[u8])->Result<Vec<i16>> {
    let mut cmd=tools.ffmpeg();
    cmd.args(["-hide_banner","-loglevel","error","-f","aac","-i","pipe:0","-ar","48000",
        "-ac","1","-f","s16le","pipe:1"]);
    let out=ffmpeg::collect(cmd,Some(encoded),10).await?;
    ensure!(out.status.success(),"AAC decode: {}",String::from_utf8_lossy(&out.stderr));
    Ok(out.stdout.chunks_exact(2).map(|p|i16::from_le_bytes([p[0],p[1]])).collect())
}

fn describe(label:&str,tail:&[i16]) {
    let energy:Vec<_>=tail.chunks_exact(96).map(|block|{
        let mean=block.iter().map(|&s|f64::from(s).powi(2)).sum::<f64>()/block.len() as f64;
        mean.sqrt() as u32
    }).collect();
    let mut longest=0;
    let mut run=0;
    let mut start=0;
    let mut crossings=0;
    let mut last=0;
    for (i,&sample) in tail.iter().enumerate() {
        if i32::from(sample).abs()<100 {run+=1;} else {run=0;}
        if run>longest {longest=run;start=i+1-run;}
        if last<0 && sample>=0{crossings+=1;}
        last=sample;
    }
    println!("AUDIO_EDGE {label} quiet_samples={longest} start_sample={} rising={crossings} rms_2ms={energy:?}",
        start as i32-tail.len() as i32/2);
}

#[tokio::test]
#[ignore="Synthetic Linux AAC joins on a disposable runner"]
async fn packet_boundaries()->Result<()> {
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    let media=timed_clip(&tools,false,6).await?;
    let mut raw=tools.ffmpeg();
    raw.args(ffmpeg::base()).args(["-i",media["combinedUrl"].as_str().unwrap(),"-vn",
        "-ac","1","-ar","48000","-f","s16le","pipe:1"]);
    let source=ffmpeg::collect(raw,None,10).await?;
    ensure!(source.status.success());
    let samples:Vec<_>=source.stdout.chunks_exact(2).map(|p|i16::from_le_bytes([p[0],p[1]])).collect();
    describe("source",&samples[..1920]);
    println!("AUDIO_SOURCE length={}",samples.len());
    describe("source_end",&samples[samples.len()-1920..]);
    let detected=ffmpeg::Features::detect(&tools).await;
    println!("AUDIO_FEATURES priming={} aloop={} controls={}",detected.priming,detected.aloop,detected.zmq);
    let config=settings(4717);
    let profile=profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
    for (name,warm,tempo,limiter) in [
        ("cold",false,false,true),("warm",true,false,true),("hot_controls",false,true,true),
        ("hot_trim",false,true,true),("hot_skip",false,true,true),("long",false,false,true),
        ("short",false,false,true),("unlimited",false,false,false)
    ] {
        let options=ffmpeg::Features{aloop:warm,..detected};
        let mut args=ffmpeg::queue(&config,&media,profile,0.,options,None)?;
        for arg in &mut args {
            *arg=arg.replace(",realtime=limit=8","").replace(",arealtime=limit=8","");
            if tempo {*arg=arg.replace(",volume@media_volume=",",atempo@media_tempo=1,volume@media_volume=");}
            if !limiter {*arg=arg.replace(",alimiter=limit=0.97:level=disabled:latency=1","");}
            if name=="hot_trim" {*arg=arg.replace("atempo@media_tempo=1","atempo@media_tempo=1,atrim=start_sample=480");}
            if name=="hot_skip" {*arg=arg.replace("atempo@media_tempo=1,","");}
            if name=="short" {*arg=arg.replace("asetpts=N/SR/TB","atrim=start_sample=480,asetpts=N/SR/TB");}
            if name=="long" {*arg=arg.replace("asetpts=N/SR/TB","adelay=1024S:all=1,asetpts=N/SR/TB");}
        }
        let mut cmd=tools.ffmpeg();
        cmd.args(args);
        let encoded=ffmpeg::collect(cmd,None,20).await?;
        ensure!(encoded.status.success(),"AAC encode: {}",String::from_utf8_lossy(&encoded.stderr));
        let mut parser=transport::Parser::default();
        let mut frames=parser.read(&encoded.stdout)?;
        frames.extend(parser.end()?);
        let first=frames.iter().position(|f|f.key).context("first picture")?;
        let pts=frames[first].pts;
        let sound=frames[first..].iter().filter(|f|!f.video && f.pts>=pts)
            .map(|frame|transport::elementary(frame.as_ref()).context("audio PES")).collect::<Result<Vec<_>>>()?;
        let count=sound.len();
        ensure!(count>270);
        println!("AUDIO_PACKETS {name} total={count} first_pts={} last_pts={}",sound[0].pts-pts,sound[count-1].pts-pts);
        let pairs:&[(usize,usize)]=if name=="cold"||name=="hot_controls"{
            &[(0,0),(0,1),(0,2),(1,0),(1,1),(1,2),(2,0),(2,1)]
        }else{&[(0,0)]};
        for &(end_skip,start_skip) in pairs {
            let mut data=Vec::new();
            let last=count-end_skip;
            for frame in &sound[last-12..last] {data.extend_from_slice(frame.as_ref());}
            let boundary=12*1024;
            for frame in &sound[start_skip..start_skip+12] {data.extend_from_slice(frame.as_ref());}
            let samples=pcm(&tools,&data).await?;
            ensure!(samples.len()==boundary+12*1024,"unexpected AAC frame size");
            describe(&format!("{name} skipped={end_skip}/{start_skip}"),&samples[boundary-960..boundary+960]);
        }
    }
    Ok(())
}
