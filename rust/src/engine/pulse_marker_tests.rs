//! Measure decoded A/V alignment and manual video recovery through Linux screen-to-HLS.

use super::*;
use tokio::{process::ChildStdin, sync::mpsc, time::timeout};
use x11rb::{
    protocol::xproto::{ChangeGCAux, ChangeWindowAttributesAux, CreateGCAux, Rectangle},
    rust_connection::RustConnection,
};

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
    let listener = output::fixture_http_listener()?;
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

const RECOVERY_TONE_CODE: usize = 2;
const RECOVERY_SECS: u64 = 17;
const PROFILE_SECS: u64 = 34;
const GRID_WIDTH: usize = 64;
const GRID_HEIGHT: usize = 36;
const FIDUCIALS: [(usize, usize, usize, usize); 2] = [(8, 6, 16, 10), (46, 24, 10, 6)];

// On the private 1280x720 Xvfb screen, the default pointer is inside the
// fixture. Measure its contribution before the encoder. Keep the synthetic
// pointer off the marker surface during the full (cursor-enabled) stream.
async fn recovery_cursor(window: &MarkerWindow) -> Result<()> {
    let c = &window.connection;
    let pointer = c.query_pointer(window.window)?.reply()?;
    window.paint(Some(GRAYS.len() - 1))?;
    let display = std::env::var("DISPLAY")?;
    let mut samples = Vec::new();
    for draw in ["0", "1"] {
        let mut cmd = ffmpeg::command("ffmpeg");
        cmd.args(["-nostdin", "-v", "error", "-f", "x11grab", "-draw_mouse", draw,
            "-framerate", "30", "-window_id", &window.window.to_string(), "-i", &display,
            "-frames:v", "1", "-vf", "scale=64:36:flags=area,format=rgb24", "-threads", "1",
            "-f", "rawvideo", "pipe:1"]);
        let frame = ffmpeg::collect(cmd, None, 5).await?;
        ensure!(frame.status.success() && frame.stdout.len() == GRID_WIDTH * GRID_HEIGHT * 3,
            "Could not read the initial X11 cursor reference");
        samples.push(frame.stdout);
    }
    let diff: Vec<_> = samples[0].chunks_exact(3).zip(samples[1].chunks_exact(3)).enumerate()
        .filter(|(_, (a, b))| a[0].abs_diff(b[0]) > 18)
        .map(|(i, (a, b))| (i % GRID_WIDTH, i / GRID_WIDTH, a[0], b[0])).collect();
    println!("PULSE_RECOVERY pointer=({}, {}) cursor_cells={} sample={:?}",
        pointer.win_x, pointer.win_y, diff.len(), &diff[..diff.len().min(8)]);
    // This test runs only on an isolated GitHub-hosted Xvfb display.
    c.warp_pointer(0u32, pointer.root, 0, 0, 0, 0, 10, 10)?.check()?;
    let moved = c.query_pointer(window.window)?.reply()?;
    ensure!(moved.win_x < 0 && moved.win_y < 0, "Xvfb cursor still covers the recovery fixture");
    Ok(())
}

async fn recovery_pattern(window: MarkerWindow, phase: tokio::sync::watch::Receiver<usize>) -> Result<()> {
    let c = &window.connection;
    let geometry = c.get_geometry(window.window)?.reply()?;
    let gc = c.generate_id()?;
    c.create_gc(gc, window.window, &CreateGCAux::new())?.check()?;
    let mut tiles = [0; GRAYS.len()];
    // Prepare the full images offscreen. Each displayed transition is one X11 copy.
    for (tile, color) in tiles.iter_mut().zip(window.colors) {
        *tile = c.generate_id()?;
        c.create_pixmap(geometry.depth, *tile, window.window, 640, 360)?.check()?;
        c.change_gc(gc, &ChangeGCAux::new().foreground(color))?.check()?;
        c.poly_fill_rectangle(*tile, gc, &[Rectangle { x: 0, y: 0, width: 640, height: 360 }])?.check()?;
        c.change_gc(gc, &ChangeGCAux::new().foreground(window.black))?.check()?;
        c.poly_fill_rectangle(*tile, gc, &FIDUCIALS.map(|(x, y, w, h)| Rectangle {
            x: (x * 10) as i16, y: (y * 10) as i16, width: (w * 10) as u16, height: (h * 10) as u16,
        }))?.check()?;
    }
    let mut ticks = tokio::time::interval(Duration::from_millis(180));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut variant = 0;
    loop {
        ticks.tick().await;
        let tile = tiles[*phase.borrow() + variant];
        c.copy_area(tile, window.window, gc, 0, 0, 0, 0, 640, 360)?.check()?;
        variant ^= 1;
    }
}

struct RecoverySegment {
    index: u64,
    epoch: u64,
    first_picture: i64,
    downloaded: Instant,
}

async fn recovery_monitor(mut record: tokio::process::ChildStdout, seconds: u64) -> Result<()> {
    let mut raw = [0; BLOCK * 2];
    let mut blocks = 0;
    let mut first = None;
    let mut missing = 0;
    let mut longest = 0;
    let mut count = 0;
    while count < seconds * 100 {
        timeout(Duration::from_secs(2), record.read_exact(&mut raw)).await
            .context("Pulse recovery reference stopped producing PCM")??;
        blocks += 1;
        if tone(&raw).is_some_and(|(code, _)| code == RECOVERY_TONE_CODE) {
            first.get_or_insert(blocks);
            missing = 0;
        } else if first.is_some() {
            missing += 1;
            longest = longest.max(missing);
        }
        ensure!(blocks < 200 || first.is_some(), "The private monitor never heard the recovery tone");
        if first.is_some() { count += 1; }
    }
    println!("PULSE_RECOVERY reference_blocks={count} reference_max_tone_gap_ms={}", longest * 10);
    ensure!(longest <= 3, "The Pulse fixture reference tone had a {} ms gap", longest * 10);
    Ok(())
}

async fn recovery_hls(client: reqwest::Client, url: String, profile_changes: bool) -> Result<(Vec<u8>, Vec<RecoverySegment>)> {
    let base = url.strip_suffix("/live.m3u8").context("Expected the broadcast HLS URL")?;
    let start = Instant::now();
    let mut ts = Vec::new();
    let mut seen: Vec<RecoverySegment> = Vec::new();
    let mut playlist_gap = None;
    let seconds = if profile_changes { PROFILE_SECS } else { RECOVERY_SECS };
    while start.elapsed() < Duration::from_secs(seconds) {
        let body = client.get(&url).send().await?.error_for_status()?.text().await?;
        ensure!(body.starts_with("#EXTM3U\n") && !body.contains("#EXT-X-ENDLIST"));
        let mut epoch = 0_u64;
        let mut available = Vec::new();
        for line in body.lines() {
            if let Some(value) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
                epoch = value.parse()?;
            } else if line == "#EXT-X-DISCONTINUITY" {
                epoch += 1;
            } else if let Some(index) = line.strip_prefix("segment-").and_then(|s| s.strip_suffix(".ts")) {
                available.push((index.parse::<u64>()?, epoch, line));
            }
        }
        ensure!(!available.is_empty(), "Previously live HLS manifest has no media");
        let skip = if seen.is_empty() { available.len() - 1 } else { 0 };
        for (index, epoch, path) in available.into_iter().skip(skip) {
            if let Some(previous) = seen.last() {
                if index <= previous.index { continue; }
                if index != previous.index + 1 {
                    playlist_gap = Some((previous.index, index));
                }
                ensure!(if profile_changes { (previous.epoch..=previous.epoch + 1).contains(&epoch) }
                    else { previous.epoch == epoch },
                    "Unexpected decoder epoch at segment {index}: {} -> {epoch}", previous.epoch);
            }
            let data = client.get(format!("{base}/{path}")).send().await?.error_for_status()?.bytes().await?;
            let downloaded = Instant::now();
            let mut parser = transport::Parser::default();
            let picture = parser.read(&data)?.into_iter().chain(parser.end()?).find(|frame| frame.video)
                .context("No picture in viewer segment")?;
            ensure!(picture.key, "Viewer segment {index} does not start with a keyframe");
            ensure!(ts.len() + data.len() < 32 * 1024 * 1024, "Pulse recovery capture exceeded 32 MiB");
            ts.extend_from_slice(&data);
            seen.push(RecoverySegment { index, epoch, first_picture: picture.pts, downloaded });
        }
        sleep(Duration::from_millis(120)).await;
    }
    ensure!(playlist_gap.is_none(), "Missed HLS segment at {playlist_gap:?}");
    ensure!(seen.len() >= 10, "Too few HLS segments for recovery analysis: {}", seen.len());
    Ok((ts, seen))
}

fn recovery_code(rgb: &[u8]) -> Result<usize, (usize, usize, [u8; 3], Option<u8>)> {
    let center = (8 * GRID_WIDTH + GRID_WIDTH / 2) * 3;
    let code = GRAYS.iter().position(|&gray| rgb[center].abs_diff(gray) <= 14)
        .ok_or((GRID_WIDTH / 2, 8, [rgb[center], rgb[center+1], rgb[center+2]], None))?;
    'pixels: for (index, pixel) in rgb.chunks_exact(3).enumerate() {
        let (x, y) = (index % GRID_WIDTH, index / GRID_WIDTH);
        if x < 2 || y < 2 || x >= GRID_WIDTH - 2 || y >= GRID_HEIGHT - 2 { continue; }
        let mut expected = GRAYS[code];
        for (left, top, width, height) in FIDUCIALS {
            if (left - 1..=left + width).contains(&x) && (top - 1..=top + height).contains(&y) {
                if !(left + 1..left + width - 1).contains(&x) || !(top + 1..top + height - 1).contains(&y) {
                    continue 'pixels; // Allow scaling and chroma interpolation at tile edges.
                }
                expected = 0;
            }
        }
        let chroma = pixel.iter().max().unwrap() - pixel.iter().min().unwrap();
        if chroma > 14 || pixel.iter().any(|&channel| channel.abs_diff(expected) > 18) {
            return Err((x, y, [pixel[0], pixel[1], pixel[2]], Some(expected)));
        }
    }
    Ok(code)
}

#[derive(Debug)]
struct PulseGap {
    from: i64,
    to: i64,
    kind: &'static str,
}

fn tone_gaps(pcm: &[u8], log: &str) -> Result<(i64, i64, Vec<PulseGap>)> {
    let mut first = None;
    let mut end = None;
    let mut span_start = 0;
    let mut span_offset = 0;
    let mut offset = 0;
    let mut gaps = Vec::new();
    let mut scan = |start: i64, span: &[u8]| {
        let mut quiet = None;
        for (i, block) in span.chunks_exact(BLOCK * 2).enumerate() {
            let at = start + (i * BLOCK) as i64;
            if tone(block).is_some_and(|(code, _)| code == RECOVERY_TONE_CODE) {
                if let Some(from) = quiet.take() { gaps.push(PulseGap { from, to: at, kind: "missing_tone" }); }
            } else {
                quiet.get_or_insert(at);
            }
        }
        if let Some(from) = quiet {
            let to = start + (span.len() / (BLOCK * 2) * BLOCK) as i64;
            gaps.push(PulseGap { from, to, kind: "missing_tone" });
        }
    };
    let mut timestamp_gaps = Vec::new();
    for line in log.lines().filter(|line| line.contains("Parsed_ashowinfo_") && line.contains(" pts:")) {
        let pts = field(line, " pts:")?.parse::<i64>()?;
        let size = field(line, " nb_samples:")?.parse::<usize>()?;
        if let Some(last) = end {
            ensure!(pts + 2 >= last, "Decoded AAC PTS overlap: last_end={last}, next={pts}");
            if pts > last + 2 {
                scan(span_start, &pcm[span_offset..offset]);
                timestamp_gaps.push(PulseGap { from: last, to: pts, kind: "missing_pts" });
                span_start = pts;
                span_offset = offset;
            }
        } else {
            first = Some(pts);
            span_start = pts;
        }
        offset += size * 2;
        ensure!(offset <= pcm.len(), "Missing timestamped decoded recovery PCM");
        end = Some(pts + size as i64);
    }
    ensure!(offset == pcm.len(), "Unaccounted recovery PCM bytes");
    scan(span_start, &pcm[span_offset..]);
    gaps.extend(timestamp_gaps);
    gaps.sort_by_key(|gap| gap.from);
    Ok((first.context("No audio frames")?, end.context("No audio frames")?, gaps))
}

fn verify_profile_segments(log: &str, pts: &[i64], segments: &[RecoverySegment]) -> Result<()> {
    let metadata = log.lines().filter(|line| line.contains("Parsed_showinfo_") && line.contains(" pts:"))
        .map(|line| Ok((field(line, " s:")?, field(line, " fmt:")?)))
        .collect::<Result<Vec<_>>>()?;
    let mut runs = Vec::new();
    let mut last_epoch = None;
    for (i, segment) in segments.iter().enumerate() {
        let start = pts.partition_point(|&at| at < segment.first_picture);
        let end = segments.get(i + 1).map_or(pts.len(), |next| {
            pts.partition_point(|&at| at < next.first_picture)
        });
        let frames = &metadata[start..end];
        let &(size, _) = frames.first().context("No decoded picture in a viewer segment")?;
        ensure!(frames.iter().all(|&(other, format)| other == size && format == "yuv420p"),
            "Mixed geometry or pixel format inside segment {}", segment.index);
        let intervals = pts[start..end].windows(2).map(|p| p[1] - p[0]);
        let at_30 = intervals.clone().filter(|&step| step == 3000).count();
        let at_60 = intervals.filter(|&step| step == 1500).count();
        if frames.len() < 8 { continue; }
        let (fps, steady_steps) = if at_30 > at_60 { (30, at_30) } else { (60, at_60) };
        println!("PULSE_PROFILE segment={} epoch={} size={size} fps={fps} steady_steps={steady_steps}/{}",
            segment.index, segment.epoch, frames.len() - 1);
        ensure!(steady_steps * 10 >= (frames.len() - 1) * 9,
            "Regressed capture cadence in segment {}", segment.index);
        if runs.last() != Some(&(size, fps)) {
            ensure!(last_epoch.is_none_or(|epoch| segment.epoch > epoch),
                "Missing decoder boundary at the profile change in segment {}", segment.index);
            runs.push((size, fps));
        }
        last_epoch = Some(segment.epoch);
    }
    ensure!(runs == [("854x480", 30), ("1280x720", 30), ("1280x720", 60), ("854x480", 30)],
        "HLS decoder did not observe the selected profile sequence: {runs:?}");
    Ok(())
}

async fn verify_recovery(
    tools: &Tools, ts: &[u8], segments: &[RecoverySegment], requested: Instant, handoff: Instant,
    profile_changes: bool,
) -> Result<()> {
    let rgb_path = tools.data.join("recovery.rgb");
    let mut cmd = tools.ffmpeg();
    let scale = format!("scale={GRID_WIDTH}:{GRID_HEIGHT}:flags=area,format=rgb24");
    let video_filter = if profile_changes { format!("settb=1/90000,showinfo=checksum=0,{scale}") }
        else { format!("{scale},settb=1/90000,showinfo") };
    cmd.args(["-nostdin", "-hide_banner", "-nostats", "-loglevel", "info", "-xerror", "-copyts",
        "-threads", "2", "-filter_threads", "1", "-f", "mpegts", "-i", "pipe:0",
        "-map", "0:v:0", "-vf", &video_filter, "-fps_mode", "passthrough", "-c:v", "rawvideo", "-threads:v", "1",
        "-f", "rawvideo"]).arg(&rgb_path).args(["-map", "0:a:0", "-af",
        "aformat=sample_fmts=s16:sample_rates=48000:channel_layouts=mono,asettb=1/48000,ashowinfo",
        "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"]);
    let decoded = ffmpeg::collect(cmd, Some(ts), 20).await?;
    let log = String::from_utf8_lossy(&decoded.stderr);
    ensure!(decoded.status.success(), "Recovery decode failed: {}", log.lines().rev().take(6).collect::<Vec<_>>().join("\n"));
    let rgb = tokio::fs::read(rgb_path).await?;
    let pts = log.lines().filter(|line| line.contains("Parsed_showinfo_") && line.contains(" pts:"))
        .map(|line| Ok(field(line, " pts:")?.parse::<i64>()?)).collect::<Result<Vec<_>>>()?;
    let first = *pts.first().context("No decoded picture")?;
    let last = *pts.last().context("No decoded picture")?;
    let image_bytes = GRID_WIDTH * GRID_HEIGHT * 3;
    ensure!(pts.len() * image_bytes == rgb.len(), "Decoded pictures have incomplete PTS metadata");
    ensure!(first == segments[0].first_picture, "Decoded picture clock differs from segment clock");
    let mut phases = [0; 3];
    let mut invalid = Vec::new();
    let mut post = None;
    let mut last_code = None;
    let mut change = first;
    let mut longest_hold = 0;
    for (&at, frame) in pts.iter().zip(rgb.chunks_exact(image_bytes)) {
        let code = recovery_code(frame);
        if let Ok(code) = code {
            phases[code / 2] += 1;
            if code >= 4 { post.get_or_insert(at); }
            if last_code != Some(code) {
                longest_hold = longest_hold.max(at - change);
                last_code = Some(code);
                change = at;
            }
        } else {
            invalid.push(((at - first) as f64 / 90., code.unwrap_err()));
        }
    }
    longest_hold = longest_hold.max(last - change);
    let (a0, a1, gaps) = tone_gaps(&decoded.stdout, &log)?;
    let sample_ms = |samples: i64| samples as f64 * 1000. / SAMPLE_RATE as f64;
    let relative_ms = |sample: i64| sample_ms(sample) - first as f64 / 90.;
    let edge_skew = [relative_ms(a0), sample_ms(a1) - last as f64 / 90.];
    let mut longest_audio_gap = 0;
    let mut joint_gap: Option<(i64, i64)> = None;
    for gap in &gaps {
        // A short unanalyzed tail may sit between silence and missing PTS.
        let from = joint_gap.filter(|&(_, end)| gap.from - end < BLOCK as i64)
            .map_or(gap.from, |(from, _)| from);
        joint_gap = Some((from, gap.to));
        longest_audio_gap = longest_audio_gap.max(gap.to - from);
    }
    let total_audio_gap: i64 = gaps.iter().map(|gap| gap.to - gap.from).sum();
    let gap_examples: Vec<_> = gaps.iter().take(12)
        .map(|gap| (gap.kind, relative_ms(gap.from), sample_ms(gap.to - gap.from))).collect();
    println!("PULSE_RECOVERY audio_gaps={} examples=(kind, position_ms, duration_ms){gap_examples:?} longest_ms={:.1} total_ms={:.1} av_edges_ms={edge_skew:?}",
        gaps.len(), sample_ms(longest_audio_gap), sample_ms(total_audio_gap));
    let worst_step = pts.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0) as f64 / 90.;
    println!("PULSE_RECOVERY picture_frames={phases:?} invalid={} first_invalid_ms={:?} max_step_ms={worst_step:.1} max_hold_ms={:.1}",
        invalid.len(), invalid.first(), longest_hold as f64 / 90.);
    let post = post.context("No fresh post-handoff picture in the same HLS stream")?;
    let segment = segments.iter().rev().find(|segment| segment.first_picture <= post)
        .context("Post-handoff picture has no source segment")?;
    let viewer_delay = segment.downloaded.checked_duration_since(requested).context("Post-handoff picture predates restart")?;
    let delivery_gap = segments.windows(2).map(|p| p[1].downloaded - p[0].downloaded).max().unwrap_or_default();
    println!("PULSE_RECOVERY handoff_ms={} viewer_download_ms={} first_post_picture_ms={:.1} max_segment_delivery_gap_ms={} segment={}",
        handoff.duration_since(requested).as_millis(), viewer_delay.as_millis(), (post - first) as f64 / 90.,
        delivery_gap.as_millis(), segment.index);
    ensure!(phases[0] >= 60 && phases[2] >= 90 && invalid.is_empty(), "Missing or corrupt decoded picture content");
    ensure!(pts.windows(2).all(|p| p[1] > p[0]) && worst_step <= 100. && longest_hold <= 67_500,
        "Recovered stream stalled or regressed on the decoded picture timeline");
    ensure!(viewer_delay <= Duration::from_secs(6), "Recovery was late at the HLS viewer");
    if profile_changes { verify_profile_segments(&log, &pts, segments)?; }
    ensure!(edge_skew.iter().all(|skew| skew.abs() <= 150.) && sample_ms(longest_audio_gap) <= 60.
        && sample_ms(total_audio_gap) <= 100., "The HLS viewer lost the continuous PulseAudio tone");
    Ok(())
}

fn pulse_live(s: &Value) -> bool {
    s["activeKind"] == "screen" && s["playback"]["busy"] == false
        && s["audio"]["phase"] == "capturing" && s["stream"]["ready"] == true
}

async fn change_profiles(engine: &Engine, mut config: Value, before: &Value,
    phase: &tokio::sync::watch::Sender<usize>,
) -> Result<(Instant, Instant)> {
    phase.send(2).context("X11 profile fixture ended")?;
    let steps = [("videoBitrate2500", "480p", 30, 2500), ("quality720p", "720p", 30, 2500),
        ("fps60", "720p", 60, 2500), ("eco", "480p", 30, 1500)];
    let mut last = (Instant::now(), Instant::now());
    for (action, height, fps, bitrate) in steps {
        let patch = crate::model::Quality::patch(action).context("Missing UI quality action")?;
        config.as_object_mut().context("Invalid test settings")?
            .extend(patch.as_object().context("Invalid UI settings patch")?.clone());
        let revision = engine.status()["playback"]["revision"].as_u64().context("Missing capture revision")?;
        let requested = Instant::now();
        engine.configure(config.clone()).await?;
        let after = wait_for(engine, action, 6, |s| {
            let p = &s["performance"]["outputProfile"];
            pulse_live(s) && s["playback"]["revision"] != revision && s["captureDirty"] == false
                && p["quality"] == height && p["fps"] == fps && p["bitrateKbps"] == bitrate
        }).await?;
        let applied = Instant::now();
        ensure!(["localPlaybackUrl", "playbackUrl", "activeKind", "currentId"].iter()
            .all(|&key| after[key] == before[key]) && after["rtsp"]["url"] == before["rtsp"]["url"],
            "Profile change replaced the source or viewer route");
        println!("PULSE_PROFILE action={action} height={height} fps={fps} target_kbps={bitrate} applied_ms={}",
            applied.duration_since(requested).as_millis());
        last = (requested, applied);
        if action != "eco" { sleep(Duration::from_secs(3)).await; }
    }
    phase.send(4).context("X11 profile fixture ended")?;
    Ok(last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Linux with a private PulseAudio server and Xvfb"]
async fn x11_pulse_hls_video_recovery() -> Result<()> {
    isolated_runner()?;
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() == Ok("0"));
    let profile_changes = std::env::var("VRCAST_PULSE_PROFILE").as_deref() == Ok("1");
    let seconds = if profile_changes { PROFILE_SECS } else { RECOVERY_SECS };
    let sinks = private_sinks().await?;
    let (tone_child, _feed) = play_tone(SECONDARY, FREQUENCIES[RECOVERY_TONE_CODE])?;
    let tone_pid = tone_child.id().context("Pulse recovery tone exited")?.to_string();
    let start = Instant::now();
    loop {
        if pulse_list("sink-inputs").await?.iter().any(|row|
            row["sink"].as_u64() == Some(sinks[1])
                && row["properties"]["application.process.id"].as_str() == Some(tone_pid.as_str())) { break; }
        ensure!(start.elapsed() < Duration::from_secs(5), "Pulse recovery tone never reached the private server");
        sleep(Duration::from_millis(100)).await;
    }
    let window = MarkerWindow::new()?;
    recovery_cursor(&window).await?;
    let dir = tempfile::tempdir()?;
    let listener = output::fixture_http_listener()?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(window.window.to_string());
    config["captureVolume"] = json!(1.);
    config["audioMode"] = json!("output");
    config["audioOutputId"] = json!(SECONDARY);
    let engine = Engine::new(dir.path().to_path_buf(), dir.path().join("tools"), config.clone())?;
    let router = engine.routes();
    let _server = AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(listener, router).await }));
    let (phase, phase_rx) = tokio::sync::watch::channel(0);
    let painter = AbortOnDropHandle::new(tokio::spawn(recovery_pattern(window, phase_rx)));
    let result = async {
        engine.screen().await?;
        wait_for(&engine, "live X11 picture and PulseAudio", 15, pulse_live).await?;
        // Let the viewer join a screen segment instead of the initial standby image.
        sleep(Duration::from_secs(3)).await;
        let before = engine.status();
        ensure!(pulse_live(&before));
        let url = before["localPlaybackUrl"].as_str().context("Missing HLS viewer URL")?;
        ensure!(url == format!("http://127.0.0.1:{port}/stream/live.m3u8"));
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
        let mut monitor = ffmpeg::command("parec").args(["--raw", "--format=s16le", "--rate=48000", "--channels=1",
            "--latency-msec=20", "--process-time-msec=10"]).arg(format!("--device={SECONDARY}.monitor"))
            .stderr(Stdio::null()).spawn().context("Open Pulse recovery reference monitor")?;
        let record = monitor.stdout.take().context("parec stdout")?;
        let reference = AbortOnDropHandle::new(tokio::spawn(async move {
            timeout(Duration::from_secs(seconds + 4), recovery_monitor(record, seconds)).await
                .context("Timeout measuring the private Pulse recovery reference")?
        }));
        let collector = AbortOnDropHandle::new(tokio::spawn(recovery_hls(client, url.to_owned(), profile_changes)));
        sleep(Duration::from_secs(5)).await;
        let before = engine.status();
        if profile_changes {
            let first_request = Instant::now();
            let changed = change_profiles(&engine, config, &before, &phase).await;
            let (ts, segments) = collector.await??;
            let (requested, applied) = changed?;
            ensure!(segments[0].downloaded < first_request, "The HLS viewer joined after the first profile change");
            let decoded = verify_recovery(&engine.state.tools, &ts, &segments, requested, applied, true).await;
            return decoded.and(reference.await?);
        }
        let revision = before["playback"]["revision"].as_u64().context("Missing screen capture revision")?;
        let quality = &before["performance"]["quality"];
        let restarts = quality["manualRestarts"].as_u64().context("Missing restart count")?;
        let requested = Instant::now();
        phase.send(2).context("X11 recovery fixture ended")?;
        engine.recover_video(revision).await?;
        // The live producer has no finite-source handoff counter. A changed
        // revision that has stopped buffering means its first IDR arrived.
        let after = wait_for(&engine, "replacement screen encoder", 5, |s| pulse_live(s)
            && s["playback"]["revision"] != revision
            && s["performance"]["quality"]["manualRestarts"] == restarts + 1).await?;
        let handoff = Instant::now();
        phase.send(4).context("X11 recovery fixture ended")?;
        for state in [&before, &after] {
            ensure!(state["localPlaybackUrl"] == url, "The HLS viewer URL changed");
        }
        ensure!(after["playbackUrl"] == before["playbackUrl"] && after["currentId"] == before["currentId"]
            && after["performance"]["outputProfile"] == before["performance"]["outputProfile"],
            "Manual video recovery changed the source, route, or output profile");
        let (ts, segments) = collector.await??;
        let decoded = verify_recovery(&engine.state.tools, &ts, &segments, requested, handoff, false).await;
        decoded.and(reference.await?)
    }.await;
    let shutdown = engine.shutdown().await;
    drop(painter);
    result.and(shutdown)
}
