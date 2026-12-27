//! Decode the real X11 broadcast with a private PulseAudio server and null sinks.

use super::*;
use std::{f64::consts::TAU, os::unix::fs::FileTypeExt, process::Stdio};
use tokio::{io::{AsyncReadExt,AsyncWriteExt}, process::Child};
use tokio_util::task::AbortOnDropHandle;
use x11rb::{
    COPY_FROM_PARENT, connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass},
    wrapper::ConnectionExt as _,
};

const DEFAULT: &str = "vrcast_ci_default";
const SECONDARY: &str = "vrcast_ci_secondary";
const SAMPLE_RATE: usize = 48_000;
const TONES: [u32; 3] = [410, 730, 1130];

async fn pactl(args: &[&str]) -> Result<String> {
    let mut command = ffmpeg::command("pactl");
    command.args(args);
    let output = ffmpeg::collect(command, None, 4).await?;
    ensure!(output.status.success(), "pactl {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    Ok(String::from_utf8(output.stdout)?)
}

async fn pulse_list(kind: &str) -> Result<Vec<Value>> {
    Ok(serde_json::from_str(&pactl(&["--format=json", "list", kind]).await?)?)
}

async fn private_sinks() -> Result<[u64; 2]> {
    ensure!(std::env::var("VRCAST_PULSE_FIXTURE").as_deref() == Ok("1"));
    let server = std::env::var("PULSE_SERVER")?;
    let socket = Path::new(server.strip_prefix("unix:").context("Expected a private PulseAudio socket")?);
    ensure!(socket.is_absolute() && socket.symlink_metadata()?.file_type().is_socket());
    let sinks = pulse_list("sinks").await?;
    ensure!(sinks.len() == 2, "Expected exactly two private PulseAudio sinks");
    let mut indices = [0; 2];
    for (name, index) in [DEFAULT, SECONDARY].into_iter().zip(&mut indices) {
        let sink = sinks.iter().find(|row| row["name"] == name).context("Private sink missing")?;
        ensure!(sink["driver"] == "module-null-sink.c", "{name} is not a null sink");
        *index = sink["index"].as_u64().context("Private sink index")?;
    }
    let sources = pulse_list("sources").await?;
    ensure!(sources.len() == 2 && [DEFAULT, SECONDARY].into_iter().all(|sink|
        sources.iter().any(|source| source["name"] == format!("{sink}.monitor"))));
    ensure!(pactl(&["get-default-sink"]).await?.trim() == DEFAULT);
    ensure!(pactl(&["get-default-source"]).await?.trim() == format!("{DEFAULT}.monitor"));
    Ok(indices)
}

fn play_tone(sink: &str, frequency: u32) -> Result<(Child, AbortOnDropHandle<()>)> {
    let mut command = ffmpeg::command("pacat");
    let mut child = command.args(["--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=2"])
        .arg(format!("--device={sink}")).arg(format!("--stream-name=vrcast-ci-{frequency}"))
        .stdin(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let mut input = child.stdin.take().context("pacat stdin")?;
    let pcm: Vec<_> = (0..SAMPLE_RATE).flat_map(|i| {
        let phase = TAU * f64::from(frequency) * i as f64 / SAMPLE_RATE as f64;
        let [lo, hi] = ((4800. * phase.sin()).round() as i16).to_le_bytes();
        [lo, hi, lo, hi]
    }).collect();
    let feed = tokio::spawn(async move {
        while input.write_all(&pcm).await.is_ok() {}
    });
    Ok((child, AbortOnDropHandle::new(feed)))
}

async fn wait_for_inputs(pids: &[u32; 3], sinks: [u64; 2]) -> Result<()> {
    let start = Instant::now();
    loop {
        let inputs = pulse_list("sink-inputs").await?;
        let ready = pids.iter().zip([sinks[0], sinks[1], sinks[1]]).all(|(pid, sink)| {
            inputs.iter().any(|row| row["sink"] == sink
                && row["properties"]["application.process.id"].as_str().and_then(|id| id.parse().ok()) == Some(*pid))
        });
        if ready { return Ok(()); }
        ensure!(start.elapsed() < Duration::from_secs(8), "Fixture inputs missing: expected PIDs {pids:?} on sinks {sinks:?}");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn segments(client: &reqwest::Client, base: &str) -> Result<Vec<u64>> {
    let response = client.get(format!("{base}/live.m3u8")).send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND { return Ok(Vec::new()); }
    let playlist = response.error_for_status()?.text().await?;
    ensure!(playlist.starts_with("#EXTM3U"));
    Ok(playlist.lines().filter_map(|line| line.strip_prefix("segment-")?.strip_suffix(".ts")?.parse().ok()).collect())
}

async fn decode_audio(engine: &Engine, client: &reqwest::Client, base: &str, mode: &str) -> Result<Vec<i16>> {
    let first = segments(client, base).await?.last().copied();
    let start = Instant::now();
    let current = loop {
        let current = segments(client, base).await?;
        if current.len() >= 3 && first.is_none_or(|before| current[current.len() - 3] > before) {
            break current;
        }
        ensure!(start.elapsed() < Duration::from_secs(12), "{mode}: no fresh HLS segments, {}", engine.status());
        sleep(Duration::from_millis(120)).await;
    };
    let mut ts = Vec::new();
    for index in &current[current.len() - 2..] {
        let bytes = client.get(format!("{base}/segment-{index}.ts")).send().await?.error_for_status()?.bytes().await?;
        ts.extend_from_slice(&bytes);
    }
    let mut command = engine.state.tools.ffmpeg();
    command.args(["-v", "error", "-f", "mpegts", "-i", "pipe:0", "-map", "0:a:0",
        "-ac", "1", "-ar", "48000", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"]);
    let output = ffmpeg::collect(command, Some(&ts), 8).await?;
    ensure!(output.status.success(), "{mode}: HLS audio decode: {}", String::from_utf8_lossy(&output.stderr));
    Ok(output.stdout.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]])).collect())
}

fn check_tones(mode: &str, samples: &[i16], expected: [bool; 3]) -> Result<()> {
    let block_size = SAMPLE_RATE / 10;
    // Measure phase-independent amplitudes in complete 100 ms blocks, away
    // from AAC priming and the final incomplete audio packet.
    ensure!(samples.len() >= block_size * 7, "{mode}: too few samples ({})", samples.len());
    let blocks = samples[block_size..samples.len() - block_size].chunks_exact(block_size);
    let rms:Vec<_>=samples[block_size..samples.len()-block_size].chunks_exact(SAMPLE_RATE/100)
        .map(|w|(w.iter().map(|&v|f64::from(v).powi(2)).sum::<f64>()/w.len() as f64).sqrt() as u32).collect();
    let silent:Vec<_>=rms.iter().enumerate().filter(|(_,r)|**r<300).map(|(i,_)|i).collect();
    println!("PULSE_PCM {mode} rms_min={:?} silent_10ms={silent:?}",rms.iter().min());
    let levels = TONES.map(|frequency| {
        let scale = TAU * f64::from(frequency) / SAMPLE_RATE as f64;
        let mut envelope=Vec::new();
        let limits=blocks.clone().map(|block| {
            let (mut i, mut q) = (0., 0.);
            for (position, &sample) in block.iter().enumerate() {
                let (sine, cosine) = (position as f64 * scale).sin_cos();
                i += f64::from(sample) * cosine;
                q += f64::from(sample) * sine;
            }
            let amplitude=2. * i.hypot(q) / (32768. * block_size as f64);
            envelope.push((1000.*amplitude).round() as u16);
            amplitude
        }).fold((f64::INFINITY, 0_f64), |(min, max), level| (min.min(level), max.max(level)));
        if limits.1>0.015 {println!("PULSE_LEVEL {mode} hz={frequency} per_mille_100ms={envelope:?}");}
        limits
    });
    println!("PULSE_HLS mode={mode} samples={} tone_hz={TONES:?} amplitude_min_max={levels:?}", samples.len());
    ensure!(silent.is_empty(),"{mode}: silent 10 ms blocks {silent:?}");
    for ((frequency, present), (min, max)) in TONES.into_iter().zip(expected).zip(levels) {
        ensure!(if present { min > 0.045 } else { max < 0.015 },
            "{mode}: {frequency} Hz expected present={present}, decoded amplitude {min:.4}..{max:.4}");
    }
    Ok(())
}

// Inspect the original FFmpeg output before the session clock and recovery.
async fn encoder_trace(tools:&Tools, config:&Value, mode:&str, clock:&str) -> Result<()> {
    let mut settings=config.clone();
    settings["audioMode"]=json!(mode);
    settings["fixturePulseClock"]=json!(clock);
    let profile=profile::Profile::from_settings(&settings,profile::Encoder::Cpu,Default::default());
    let features=ffmpeg::Features::detect(tools).await;
    let start=Instant::now();
    let (mut child,_guards,_) = screen::spawn(tools,&settings,profile,features,&screen::Audio::default()).await?;
    let mut output=child.stdout.take().context("missing encoder output")?;
    let mut diagnostic=child.stderr.take().context("missing encoder status")?;
    let trace=tokio::spawn(async move {
        let mut bytes=Vec::new();
        diagnostic.read_to_end(&mut bytes).await?;
        Ok::<_,std::io::Error>(bytes)
    });
    let mut raw=Vec::new();
    let mut parser=transport::Parser::default();
    let mut data=vec![0;64*1024];
    let mut first=[None;2];
    let mut last:[Option<i64>;2]=[None;2];
    let mut steps=[0_i64;2];
    let mut count=[0;2];
    let mut lead=[0_i64;2];
    let mut first_pts=[None;2];
    loop {
        let n=output.read(&mut data).await?;
        ensure!(n>0,"{mode}: early capture EOF");
        raw.extend_from_slice(&data[..n]);
        for frame in parser.read(&data[..n])? {
            let i=usize::from(!frame.video);
            first[i].get_or_insert(start.elapsed().as_millis());
            first_pts[i].get_or_insert(frame.pts);
            if let Some(t)=last[i] {steps[i]=steps[i].max(frame.pts-t);}
            if let Some(t)=last[1-i] {lead[i]=lead[i].max(frame.pts-t);}
            count[i]+=1;
            last[i]=Some(frame.pts);
        }
        if last[0].zip(first_pts[0]).is_some_and(|(at,base)|at-base>=2*transport::TICKS) {break;}
    }
    let _=child.kill().await;
    println!("PULSE_ENCODER mode={mode} clock={clock} first_ms={first:?} first_pts={first_pts:?} count={count:?} max_step_ticks={steps:?} lead_ms={:?} elapsed_ms={}",
        lead.map(|t|t/90),start.elapsed().as_millis());
    for line in String::from_utf8_lossy(&trace.await??).lines().filter(|s|s.contains("SWR") || s.contains("silence") || s.contains("discarding")).take(10){
        println!("PULSE_ADJUST {mode} {clock} {line}");
    }
    let mut cmd=tools.ffmpeg();
    cmd.args(["-v","error","-f","mpegts","-i","pipe:0","-map","0:a:0","-ac","1","-ar","48000","-f","s16le","pipe:1"]);
    let decoded=ffmpeg::collect(cmd,Some(&raw),3).await?;
    ensure!(decoded.status.success(),"raw tone failed");
    let samples:Vec<_>=decoded.stdout.chunks_exact(2).map(|p|i16::from_le_bytes([p[0],p[1]])).collect();
    let expect=[mode=="system",mode!="system",mode=="output"];
    if let Err(e)=check_tones(&format!("raw-{mode}-{clock}"),&samples,expect){println!("PULSE_RAW {e}");}
    ensure!(steps==[profile.frame_ticks(),transport::AUDIO_TICKS]
        && lead.into_iter().all(|t|t<transport::TICKS*2/5) && count[1]>=80,
        "{mode}: invalid initial capture timing");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Linux with a private PulseAudio server and Xvfb"]
async fn x11_pulse_audio_pipeline() -> Result<()> {
    isolated_runner()?;
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() == Ok("0"));
    let sinks = private_sinks().await?;
    let fixtures = [play_tone(DEFAULT, TONES[0])?, play_tone(SECONDARY, TONES[1])?, play_tone(SECONDARY, TONES[2])?];
    let pids = fixtures.each_ref().map(|(child, _)| child.id().expect("new pacat child"));
    wait_for_inputs(&pids, sinks).await?;
    println!("PULSE_FIXTURE default_name={DEFAULT} secondary_name={SECONDARY} sink_indices={sinks:?} tone_pids={pids:?}");

    let (connection, screen_id) = x11rb::connect(None)?;
    let display = &connection.setup().roots[screen_id];
    let window = connection.generate_id()?;
    connection.create_window(COPY_FROM_PARENT as u8, window, display.root, 50, 50, 640, 360, 0,
        WindowClass::INPUT_OUTPUT, COPY_FROM_PARENT, &CreateWindowAux::new().background_pixel(display.white_pixel))?.check()?;
    connection.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING,
        b"VRCast PulseAudio fixture")?.check()?;
    let wm_pid = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
    // The test window represents the selected fixture audio process in the source picker.
    connection.change_property32(PropMode::REPLACE, window, wm_pid, AtomEnum::CARDINAL, &[pids[1]])?.check()?;
    connection.map_window(window)?.check()?;
    connection.flush()?;

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(window.to_string());
    config["captureVolume"] = json!(1.);
    config["audioProcessId"] = json!(pids[1].to_string());
    config["audioOutputId"] = json!(SECONDARY);
    let engine = Engine::new(dir.path().to_path_buf(), dir.path().join("tools"), config.clone())?;
    let windows = engine.windows().await?;
    ensure!(windows.as_array().is_some_and(|rows| rows.iter().any(|row|
        row["handle"] == config["captureWindowHandle"] && row["pid"] == pids[1])),
        "The X11 window picker did not resolve the fixture PID");
    let router = engine.routes();
    let _server = AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(listener, router).await }));
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
    let base = format!("http://127.0.0.1:{port}/stream");
    let result = async {
        let mut errors=Vec::new();
        if std::env::var("VRCAST_TRACE_PULSE").as_deref()==Ok("1") {
            for (mode,clock) in [("system","default"),("output","default"),("output","samples"),
                ("output","samples"),("output","default"),("system","samples"),("process","default")] {
                if let Err(e)=tokio::time::timeout(Duration::from_secs(12),
                    encoder_trace(&engine.state.tools,&config,mode,clock)).await? {
                    errors.push(e.to_string());
                }
            }
        }
        for (mode, expected) in [
            ("system", [true, false, false]),
            ("output", [false, true, true]),
            ("process", [false, true, false]),
        ] {
            let revision = engine.status()["playback"]["revision"].clone();
            let start=Instant::now();
            config["audioMode"] = json!(mode);
            engine.configure(config.clone()).await?;
            engine.screen().await?;
            wait_for(&engine, mode, 20, |status| status["activeKind"] == "screen"
                && status["playback"]["revision"] != revision && status["playback"]["busy"] == false
                && status["audio"]["phase"] == "capturing").await?;
            let setup=start.elapsed().as_millis();
            let samples = decode_audio(&engine, &client, &base, mode).await?;
            let state=engine.status();
            println!("PULSE_PATH {mode} setup_ms={setup} elapsed_ms={} delivery={}",start.elapsed().as_millis(),
                state["performance"]["quality"]);
            if let Err(e)=check_tones(mode,&samples,expected){errors.push(e.to_string());}
            if state["performance"]["quality"]["videoGaps"]!=0 {
                errors.push(format!("{mode}: healthy capture triggered a recovery"));
            }
        }
        ensure!(errors.is_empty(),"{}",errors.join(" | "));
        Ok(())
    }.await;
    let shutdown = engine.shutdown().await;
    result.and(shutdown)
}
