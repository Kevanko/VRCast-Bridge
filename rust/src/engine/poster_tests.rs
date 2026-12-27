//! Measure the repeated cost of the real idle image, not just its one-time
//! encode. A smaller still must also be independently decodable, with the
//! active encoder's parameter sets and no change to the presentation clock.
use super::*;

async fn luminance(tools:&Tools,p:profile::Profile,ts:Option<&[u8]>)->Result<Vec<u8>> {
    let mut cmd=tools.ffmpeg();
    cmd.args(ffmpeg::base());
    let image=match ts {
        None=>{
            cmd.args(["-f","image2pipe","-i","pipe:0","-vf",&format!("{},format=yuv420p,extractplanes=y",p.scale())]);
            ffmpeg::STANDBY
        },
        Some(encoded)=>{
            cmd.args(["-f","mpegts","-i","pipe:0","-vf","extractplanes=y"]);
            encoded
        },
    };
    cmd.args(["-frames:v","1","-pix_fmt","gray","-f","rawvideo","pipe:1"]);
    let decoded=ffmpeg::collect(cmd,Some(image),10).await?;
    ensure!(decoded.status.success() && decoded.stdout.len()==(p.width()*p.height) as usize,
        "luma decode: {}",String::from_utf8_lossy(&decoded.stderr));
    Ok(decoded.stdout)
}

fn errors(reference:&[u8],pixels:&[u8])->(f64,usize,u8) {
    let mut squared=0.;
    let mut tail=0;
    let mut peak=0;
    for (&a,&b) in reference.iter().zip(pixels) {
        let d=a.abs_diff(b);
        squared+=f64::from(d).powi(2);
        tail+=usize::from(d>8);
        peak=peak.max(d);
    }
    (10.*(255.*255.*pixels.len() as f64/squared).log10(),tail,peak)
}

async fn compare(tools:&Tools,p:profile::Profile)->Result<()> {
    let active=decoder_headers(tools,p,"active").await?;
    let reference=luminance(tools,p,None).await?;
    for (name,fast,crf,cap) in [
        ("base",false,0,0), ("fast",true,0,0),
        ("cap",false,0,p.height), ("fast-cap",true,0,p.height),
        ("crf20",false,20,0), ("fast20",true,20,0),
        ("crf26",false,26,0), ("fast23",true,23,0), ("shipping",false,0,0),
    ] {
        let mut args=ffmpeg::base();
        ffmpeg::push(&mut args,&["-framerate",&p.fps.to_string(),"-f","image2pipe","-i","pipe:0"]);
        let rate=if cap==0{p.bitrate}else{p.bitrate.min(cap)};
        let kind=if name=="shipping"{ffmpeg::Video::Standby}else{ffmpeg::Video::Pause};
        let mut args=ffmpeg::still(args,profile::Profile{bitrate:rate,..p},ffmpeg::Features::default(),"",None,kind);
        if fast {
            for (key,value) in [("-preset","veryfast"),("-x264-params","cabac=1:weightp=1")] {
                let i=args.iter().position(|v|v==key).context("missing x264 option")?;
                args[i+1]=value.to_owned();
            }
        }
        if crf>0 {
            let at=args.iter().position(|v|v=="-b:v").context("missing rate")?;
            args[at]="-crf".into();
            args[at+1]=crf.to_string();
        }
        let mut cmd=tools.ffmpeg();
        cmd.args(args);
        let start=Instant::now();
        let data=ffmpeg::collect(cmd,Some(ffmpeg::STANDBY),15).await?;
        let setup=start.elapsed().as_millis();
        ensure!(data.status.success(),"{name}: {}",String::from_utf8_lossy(&data.stderr));
        let mut parser=transport::Parser::default();
        let mut units=parser.read(&data.stdout)?;
        units.extend(parser.end()?);
        let mut video=units.iter().filter(|u|u.video);
        let first=video.next().context("missing picture")?;
        ensure!(first.key && video.count()+1==(p.fps*2/5) as usize);
        let picture=transport::elementary(first.as_ref()).context("incomplete picture")?;
        let (sps,pps)=rtsp::parameter_sets(picture.as_ref()).context("not independent")?;
        let bytes=units.iter().filter(|u|u.video).map(|u|u.as_ref().len()).sum::<usize>()*4
            +units.iter().rev().find(|u|!u.video).context("missing silence")?.as_ref().len()*75;
        let (psnr,bad,peak)=errors(&reference,&luminance(tools,p,Some(&data.stdout)).await?);
        if name=="shipping" {
            ensure!(sps==active.0 && pps==active.1,"standby changed the active decoder configuration");
            ensure!(psnr>if p.bitrate>=1500{48.}else{40.},"standby degraded: {psnr}");
            ensure!((bytes*8).div_ceil(1600)<=500,"unexpected idle payload size");
        }
        println!("POSTER {}p{} limit={} {name} kbps={} setup_ms={setup} sps={} pps={} y_psnr={psnr:.2} err8={bad} peak={peak}",
            p.height,p.fps,p.bitrate,(bytes*8).div_ceil(1600),sps==active.0,pps==active.1);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Hosted FFmpeg comparison against the same source PNG"]
async fn poster_efficiency_pipeline()->Result<()> {
    let dir=tempfile::tempdir()?;
    let tools=Tools{data:dir.path().to_path_buf(),directory:dir.path().join("tools")};
    for (height,fps,bitrate) in [(480,30,1500),(720,60,5700),(1080,60,8000),(1080,60,600)] {
        compare(&tools,profile::Profile{height,fps,bitrate,encoder:profile::Encoder::Cpu,remote:true,light:false}).await?;
    }
    Ok(())
}
