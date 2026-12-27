//! Measure decoded A/V alignment through the screen-to-HLS path on Linux CI.

use super::*;
use tokio::{process::ChildStdin, sync::mpsc, time::timeout};
use x11rb::{protocol::xproto::ChangeWindowAttributesAux, rust_connection::RustConnection};

const FREQUENCIES: [u32; 6] = [500, 700, 900, 1100, 1300, 1500];
const GRAYS: [u8; 6] = [50, 85, 120, 155, 190, 225];
const BLOCK: usize = SAMPLE_RATE / 100;
const TAP_LIMIT_MS: f64 = 150.;

struct MarkerWindow {
    connection: RustConnection,
    window: u32,
    black: u32,
    colors: [u32; GRAYS.len()],
}

impl MarkerWindow {
    fn new() -> Result<Self> {
        let (connection, screen_id) = x11rb::connect(None)?;
        let display = &connection.setup().roots[screen_id];
        let black = display.black_pixel;
        let window = connection.generate_id()?;
        connection.create_window(COPY_FROM_PARENT as u8, window, display.root, 50, 50, 640, 360,
            0, WindowClass::INPUT_OUTPUT, COPY_FROM_PARENT,
            &CreateWindowAux::new().background_pixel(black))?.check()?;
        connection.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING,
            b"VRCast PulseAudio sync fixture")?.check()?;
        let mut colors = [0; GRAYS.len()];
        for (shade, pixel) in GRAYS.into_iter().zip(&mut colors) {
            let color = u16::from(shade) * 257;
            *pixel = connection.alloc_color(display.default_colormap, color, color, color)?.reply()?.pixel;
        }
        connection.map_window(window)?.check()?;
        Ok(Self { connection, window, black, colors })
    }

    fn paint(&self, code: Option<usize>) -> Result<()> {
        let pixel = code.map_or(self.black, |code| self.colors[code]);
        self.connection.change_window_attributes(self.window,
            &ChangeWindowAttributesAux::new().background_pixel(pixel))?.check()?;
        self.connection.clear_area(false, self.window, 0, 0, 0, 0)?.check()?;
        Ok(())
    }
}

// Measure frequencies by crossings with hysteresis. Requiring two full
// periods rejects isolated codec transients and still locates an onset within
// the first PCM packet containing an appreciable portion of the tone.
fn tone(samples: &[u8]) -> Option<(usize, usize)> {
    let mut armed = false;
    let mut first = None;
    let mut last = 0;
    let mut crossings = 0;
    for (index, pair) in samples.chunks_exact(2).enumerate() {
        let value = i16::from_le_bytes([pair[0], pair[1]]);
        if value < -1000 { armed = true; }
        if value > 1000 && armed {
            first.get_or_insert(index);
            last = index;
            crossings += 1;
            armed = false;
        }
    }
    let first = first?;
    if crossings < 3 { return None; }
    let rate = SAMPLE_RATE as f64 * f64::from(crossings - 1) / (last - first) as f64;
    let code = FREQUENCIES.iter().position(|&frequency| (f64::from(frequency) - rate).abs() < 65.)?;
    Some((code, first))
}

fn schedule(seconds: u64) -> Vec<(usize, usize)> {
    let gaps = [83, 171, 289, 119, 331, 227, 151];
    let mut events = Vec::new();
    let mut block = 45;
    while block < seconds as usize * 100 - 160 {
        let index = events.len();
        events.push((block, index % FREQUENCIES.len()));
        block += gaps[index % gaps.len()];
    }
    events
}

async fn play_markers(mut input: ChildStdin, events: &[(usize, usize)], seconds: u64,
    started: mpsc::UnboundedSender<(usize, Instant)>) -> Result<()> {
    let silence = [0_u8; BLOCK * 2];
    let waves = FREQUENCIES.map(|frequency| (0..BLOCK).flat_map(|i| {
        let phase = TAU * f64::from(frequency) * i as f64 / SAMPLE_RATE as f64;
        ((9000. * phase.sin()).round() as i16).to_le_bytes()
    }).collect::<Vec<_>>());
    let mut ticks = tokio::time::interval(Duration::from_millis(10));
    let mut next = 0;
    for block in 0..seconds as usize * 100 {
        ticks.tick().await;
        if let Some(&(onset, code)) = events.get(next)
            && block == onset {
            started.send((code, Instant::now())).context("Pulse monitor ended before PCM feed")?;
            next += 1;
        }
        let wave = if next > 0 && block - events[next - 1].0 < 34 {
            waves[events[next - 1].1].as_slice()
        } else {
            &silence
        };
        input.write_all(wave).await?;
    }
    Ok(())
}

async fn mirror_monitor(window: &MarkerWindow, mut record: tokio::process::ChildStdout,
    mut started: mpsc::UnboundedReceiver<(usize, Instant)>, count: usize) -> Result<Vec<(usize, f64)>> {
    let mut bounds = Vec::with_capacity(count);
    let mut raw = [0; BLOCK * 2];
    let mut active = None;
    loop {
        record.read_exact(&mut raw).await.context("Private monitor PCM ended")?;
        let observed = tone(&raw).map(|(code, _)| code);
        if observed == active { continue; }
        window.paint(observed)?;
        active = observed;
        if let Some(code) = observed {
            let (expected, sent) = started.try_recv().context("Pulse monitor heard an unscheduled marker")?;
            ensure!(code == expected, "Pulse monitor marker {code}, expected {expected}");
            // The audible onset reached this monitor before paint completed.
            // Its crossing cannot predate the first write of this marker.
            bounds.push((code, sent.elapsed().as_secs_f64() * 1000.));
        } else if bounds.len() == count {
            return Ok(bounds);
        }
    }
}

async fn capture_hls(client: reqwest::Client, base: String, seconds: u64) -> Result<Vec<u8>> {
    let start = Instant::now();
    let mut last = None;
    let mut data = Vec::new();
    while start.elapsed() < Duration::from_secs(seconds) {
        for segment in segments(&client, &base).await? {
            if let Some(previous) = last {
                if segment <= previous { continue; }
                ensure!(segment == previous + 1, "Missed HLS segment {previous} -> {segment}");
            }
            let bytes = client.get(format!("{base}/segment-{segment}.ts")).send().await?
                .error_for_status()?.bytes().await?;
            ensure!(data.len() + bytes.len() < 32 * 1024 * 1024, "Pulse HLS capture exceeded 32 MiB");
            data.extend_from_slice(&bytes);
            last = Some(segment);
        }
        sleep(Duration::from_millis(180)).await;
    }
    ensure!(!data.is_empty(), "No HLS media from live screen capture");
    Ok(data)
}

fn field<'a>(line: &'a str, label: &str) -> Result<&'a str> {
    line.split_once(label).and_then(|(_, tail)| tail.split_whitespace().next())
        .with_context(|| format!("Missing {label} in {line}"))
}

#[derive(Default)]
struct DecodedMarkers {
    video: Vec<(usize, f64)>,
    audio: Vec<(usize, f64)>,
}

async fn decode_markers(tools: &Tools, ts: &[u8]) -> Result<DecodedMarkers> {
    let mut command = tools.ffmpeg();
    // Both output tracks retain the same demuxed PTS origin. PCM frame sizes
    // are joined to their ashowinfo PTS, so silence holes are never closed by
    // concatenating samples or deriving audio time from the pipe length.
    command.args(["-nostdin", "-hide_banner", "-nostats", "-loglevel", "info", "-xerror", "-copyts",
        "-threads", "2", "-filter_threads", "1", "-f", "mpegts", "-i", "pipe:0",
        "-map", "0:v:0", "-vf", "crop=80:80,scale=4:4:flags=area:out_range=pc,format=gray,settb=1/90000,showinfo",
        "-fps_mode", "passthrough", "-f", "null", "/dev/null", "-map", "0:a:0", "-af",
        "aformat=sample_fmts=s16:sample_rates=48000:channel_layouts=mono,asettb=1/48000,ashowinfo",
        "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"]);
    let decoded = ffmpeg::collect(command, Some(ts), 20).await?;
    let log = String::from_utf8_lossy(&decoded.stderr);
    ensure!(decoded.status.success(), "Marker decode failed: {}", log.lines().rev().take(6).collect::<Vec<_>>().join("\n"));
    let mut seen = DecodedMarkers::default();
    let mut video_active = None;
    let mut audio_active = None;
    let mut video_black = false;
    let mut pcm = decoded.stdout.as_slice();
    for line in log.lines().filter(|line| line.contains(" pts:")) {
        if line.contains("Parsed_showinfo_") {
            let pts: i64 = field(line, " pts:")?.parse()?;
            let mean: u8 = field(line, " mean:[")?.trim_end_matches(']').parse()?;
            let deviation: f64 = field(line, " stdev:[")?.trim_end_matches(']').parse()?;
            video_black |= mean <= 8 && deviation <= 4.;
            let code = GRAYS.iter().position(|&shade| mean.abs_diff(shade) <= 14)
                .filter(|_| video_black && deviation <= 5.);
            if code != video_active {
                if let Some(code) = code { seen.video.push((code, pts as f64 / 90.)); }
                video_active = code;
            }
        } else if line.contains("Parsed_ashowinfo_") {
            let pts: i64 = field(line, " pts:")?.parse()?;
            let size: usize = field(line, " nb_samples:")?.parse()?;
            let (frame, remaining) = pcm.split_at_checked(size * 2).context("Missing decoded PCM frame")?;
            pcm = remaining;
            let sample = tone(frame);
            let code = sample.map(|(code, _)| code);
            if code != audio_active {
                if let Some((code, offset)) = sample {
                    seen.audio.push((code, (pts as f64 + offset as f64) * 1000. / SAMPLE_RATE as f64));
                }
                audio_active = code;
            }
        }
    }
    ensure!(pcm.is_empty(), "Decoder emitted {} PCM bytes without timestamp metadata", pcm.len());
    Ok(seen)
}

fn verify_markers(tap: &[(usize, f64)], seen: &DecodedMarkers) -> Result<()> {
    println!("PULSE_SYNC markers={} video={:?} audio={:?}", tap.len(), seen.video, seen.audio);
    let codes = |events: &[(usize, f64)]| events.iter().map(|&(code, _)| code).collect::<Vec<_>>();
    let expected = codes(tap);
    ensure!(tap.len() >= 9 && codes(&seen.video) == expected && codes(&seen.audio) == expected,
        "Incomplete or mislabeled decoded marker sequence, expected {expected:?}");
    let mut skew = Vec::new();
    let mut max_bound: f64 = 0.;
    let mut peak: f64 = 0.;
    for (index, ((&(_, reference), &(_, audio)), &(_, video))) in tap.iter()
        .zip(&seen.audio).zip(&seen.video).enumerate() {
        let difference = video - audio;
        let low = difference - reference;
        println!("PULSE_SYNC edge={index} late_video_ms={difference:.1} reference_max_ms={reference:.1} adjusted_ms=[{low:.1},{difference:.1}]");
        skew.push(difference);
        max_bound = max_bound.max(reference);
        peak = peak.max(low.abs()).max(difference.abs());
    }
    let median = |values: &[f64]| {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        sorted[sorted.len() / 2]
    };
    let early = median(&skew[..3]);
    let steady = median(&skew[3..]);
    let late = median(&skew[skew.len() - 3..]);
    println!("PULSE_SYNC first_ms={:.1} early_ms={early:.1} steady_ms={steady:.1} late_ms={late:.1} growth_ms={:.1} adjusted_peak_ms={peak:.1}", skew[0], late - early);
    ensure!(max_bound <= TAP_LIMIT_MS, "Pulse reference uncertainty {max_bound:.1} ms is too large");
    ensure!(peak <= 250. && (late - early).abs() <= 120., "Excessive decoded A/V offset or drift");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Linux with a private PulseAudio server and Xvfb"]
async fn x11_pulse_decoded_sync() -> Result<()> {
    isolated_runner()?;
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() == Ok("0"));
    private_sinks().await?;
    let seconds = match std::env::var("VRCAST_PULSE_MARKER_SECONDS") {
        Ok(value) => value.parse::<u64>()?,
        Err(std::env::VarError::NotPresent) => 27,
        Err(error) => return Err(error.into()),
    };
    ensure!((25..=90).contains(&seconds), "VRCAST_PULSE_MARKER_SECONDS must be between 25 and 90");
    let window = MarkerWindow::new()?;
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(window.window.to_string());
    config["captureVolume"] = json!(1.);
    config["audioMode"] = json!("output");
    config["audioOutputId"] = json!(SECONDARY);
    let engine = Engine::new(dir.path().to_path_buf(), dir.path().join("tools"), config)?;
    let router = engine.routes();
    let _server = AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(listener, router).await }));

    let result = async {
        let start = Instant::now();
        engine.screen().await?;
        wait_for(&engine, "Pulse marker capture", 15, |state| state["activeKind"] == "screen"
            && state["playback"]["busy"] == false && state["audio"]["phase"] == "capturing").await?;
        println!("PULSE_SYNC capture_ready_ms={}", start.elapsed().as_millis());
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
        let collector = AbortOnDropHandle::new(tokio::spawn(capture_hls(client,
            format!("http://127.0.0.1:{port}/stream"), seconds + 3)));
        let args = ["--raw", "--format=s16le", "--rate=48000", "--channels=1",
            "--latency-msec=20", "--process-time-msec=10"];
        let mut monitor = ffmpeg::command("parec").args(args).arg(format!("--device={SECONDARY}.monitor"))
            .stderr(Stdio::null()).spawn().context("Open private Pulse monitor tap")?;
        let mut playback = ffmpeg::command("pacat").args(args).arg("--playback").arg(format!("--device={SECONDARY}"))
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().context("Open private Pulse fixture output")?;
        let record = monitor.stdout.take().context("parec stdout")?;
        let input = playback.stdin.take().context("pacat stdin")?;
        let events = schedule(seconds);
        let (send, receive) = mpsc::unbounded_channel();
        let (_, tap) = timeout(Duration::from_secs(seconds + 3), async {
            tokio::try_join!(play_markers(input, &events, seconds, send),
                mirror_monitor(&window, record, receive, events.len()))
        }).await.context("Timeout feeding or monitoring Pulse markers")??;
        let ts = collector.await??;
        let decoded = decode_markers(&engine.state.tools, &ts).await?;
        verify_markers(&tap, &decoded)
    }.await;
    let shutdown = engine.shutdown().await;
    result.and(shutdown)
}
