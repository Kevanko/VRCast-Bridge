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

fn describe(label:&str,tail:&[i16])->usize {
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
    longest
}

#[tokio::test(flavor="multi_thread",worker_threads=3)]
#[ignore="Synthetic on-air switches on a disposable Linux runner"]
async fn manual_queue_seams()->Result<()> {
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    let clips=[timed_clip(&tools,false,5).await?,timed_clip(&tools,true,5).await?];
    let sandbox=Sandbox::start(&tools,480,30).await?;
    let engine=&sandbox.engine;
    let mut packets=engine.subscribe_transport();
    let mut data=Vec::new();
    let mut pts=Vec::new();
    let mut starts=Vec::new();
    let mut frames=0;
    let mut waiting=true;
    const CUTS:usize=16;
    engine.play("first".into(),clips[0].clone(),0.).await?;
    timeout(Duration::from_secs(42),async{
        loop {
            let bytes=packets.recv().await?;
            let unit=transport::elementary(&bytes).context("invalid TS at a queue choice")?;
            if unit.video {
                if waiting && unit.key && engine.status()["playback"]["busy"]==false {
                    starts.push(unit.pts);
                    frames=0;
                    waiting=false;
                }
                frames+=1;
                if !waiting && frames>=22+starts.len()%11 {
                    if starts.len()>CUTS {break;}
                    let index=starts.len()%2;
                    engine.play(["first","second"][index].into(),clips[index].clone(),0.).await?;
                    waiting=true;
                }
            }else if !starts.is_empty(){
                pts.push(unit.pts);
                data.extend_from_slice(unit.as_ref());
            }
        }
        Ok::<(),anyhow::Error>(())
    }).await??;
    sandbox.close().await?;
    let pcm=pcm(&tools,&data).await?;
    ensure!(pcm.len()==pts.len()*1024 && starts.len()==CUTS+1);
    let steps=pts.windows(2).filter(|pair|pair[1]-pair[0]!=transport::AUDIO_TICKS).count();
    let mut gaps=Vec::new();
    for (index,cut) in starts[1..].iter().enumerate() {
        let boundary=pts.partition_point(|p|*p<*cut)*1024;
        let block=&pcm[boundary-4096..boundary+4096];
        let mut run=0;
        let mut peak=0;
        for &sample in block{
            if sample.unsigned_abs()<100 {run+=1;} else {run=0;}
            peak=peak.max(run);
        }
        let crossings=|slice:&[i16]|slice.windows(2).filter(|w|w[0]<0 && w[1]>=0).count();
        let (before,after)=(crossings(&block[..2400]),crossings(&block[5792..]));
        ensure!(if index%2==0{before<37 && after>37}else{before>37 && after<37},
            "expected tone change at {index}, got {before} -> {after}");
        gaps.push(peak);
    }
    println!("MANUAL_AUDIO cuts={CUTS} packets={} irregular={steps} quiet_samples={gaps:?}",pts.len());
    ensure!(steps==0 && gaps.iter().all(|n|*n<240),"manual queue audio discontinuity");
    Ok(())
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
    println!("AUDIO_FEATURES priming={} overlap={} controls={}",detected.priming,detected.audio_overlap,detected.zmq);
    ensure!(detected.priming && detected.audio_overlap);
    let config=settings(4717);
    let profile=profile::Profile::from_settings(&config,profile::Encoder::Cpu,profile::Limits::default());
    let mut worst=0;
    let mut phases=[false;32];
    // At 60 fps a picture is 800 samples long. The 32 offsets cover
    // every possible position on the 1024-sample AAC grid (gcd = 32).
    let mut unexpected_steps=0;
    let scenarios=[("control",false,false,0),("live_controls",true,true,0),("plain",true,false,0),("fractional",true,true,184)]
        .into_iter().chain((168..200).map(|start|("phase",true,true,start)));
    for (name,overlap,tempo,start) in scenarios {
        let profile=if start>0 {profile::Profile{fps:60,..profile}}else{profile};
        let options=ffmpeg::Features{audio_overlap:overlap,..detected};
        let position=f64::from(start)/60.;
        let control=if tempo && options.zmq {Some(control::Control::allocate().await?)}else{None};
        let plan=ffmpeg::queue_plan(&config,&media,profile,position,options,control,ffmpeg::Pacing::Normal)?;
        ensure!(plan.audio_overlap==overlap);
        let mut args=plan.args;
        for arg in &mut args {
            *arg=arg.replace(",realtime=limit=8","").replace(",arealtime=limit=8","");
            if tempo && control.is_none() {*arg=arg.replace(",volume@media_volume=",",atempo@media_tempo=1,volume@media_volume=");}
            if name=="fractional" {
                *arg=arg.replace("asettb=1/48000,asetpts=N-1024","asetpts=(N-1024)/SR/TB");
            }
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
        let mut last=None;
        for unit in frames.iter().filter(|unit|!unit.video) {
            if let Some(prev)=last.replace(unit.pts) && unit.pts-prev!=transport::AUDIO_TICKS {
                println!("AUDIO_STEP {name} start={start} relative={} step={}",unit.pts-pts,unit.pts-prev);
                if name=="phase" {unexpected_steps+=1;}
            }
        }
        if name=="phase" {
            let pictures=frames[first..].iter().filter(|f|f.video).count();
            ensure!(pictures==360-start as usize,"seek at {start} left {pictures} frames");
            phases[(pictures*800%1024)/32]=true;
        }
        let sound=producer::EncoderPipe::collect_audio(frames,overlap);
        let count=sound.len();
        let want=(360-start as usize)*800;
        ensure!(count>24 && (count*1024).abs_diff(want)<=1024,
            "expected {want} samples after seek at {start}, received {} AAC units",count);
        println!("AUDIO_PACKETS {name} start={start} total={count} first_pts={} last_pts={} lookahead={}",
            sound[0].0-pts,sound[count-1].0-pts,sound[0].0-sound[0].1.pts);
        let mut mux=transport::Mux::default();
        let sound=sound.into_iter().enumerate().map(|(i,(due,frame))| {
            let slot=mux.audio_slot(due).context("duplicate AAC slot")?;
            let unit=transport::elementary(&mux.emit(frame,slot)).context("audio PES")?;
            let expected=pts+i as i64*transport::AUDIO_TICKS;
            ensure!(slot==expected && unit.pts==expected,
                "AAC start={start}, index={i}, expected={expected} due={due} slot={slot} pes={}",unit.pts);
            Ok(unit)
        }).collect::<Result<Vec<_>>>()?;
        // A natural EOF and a scheduled restart inside a title.
        for last in [count,count/2] {
            let mut data=Vec::new();
            for frame in &sound[last-12..last] {data.extend_from_slice(frame.as_ref());}
            let boundary=12*1024;
            for frame in &sound[..12] {data.extend_from_slice(frame.as_ref());}
            let samples=pcm(&tools,&data).await?;
            ensure!(samples.len()==boundary+12*1024,"unexpected AAC frame size");
            let silence=describe(&format!("{name} start={start} last={last}"),&samples[boundary-960..boundary+960]);
            if overlap {worst=worst.max(silence);}
            if start>0 {break;}
        }
    }
    ensure!(phases.into_iter().all(|v|v),"not all AAC offsets were exercised");
    println!("AUDIO_PHASES count=32 quiet_max_samples={worst} unexpected_steps={unexpected_steps}");
    ensure!(unexpected_steps==0,"irregular AAC source clock");
    ensure!(worst<96,"silent AAC window at join: {worst} samples");
    Ok(())
}
