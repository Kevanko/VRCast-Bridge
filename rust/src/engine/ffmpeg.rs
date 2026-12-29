//! FFmpeg process boundaries. Untrusted paths and headers stay separate argv
//! entries, and child stderr (which may contain signed URLs) stays private.

use std::{
    env, ffi::OsStr, path::{Path, PathBuf}, process::{Output, Stdio}, time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value,json};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use super::{
    control::Control,
    profile::{Encoder, Profile, level, number, speed},
};

pub(super) const STANDBY: &[u8] = include_bytes!("../../../public/standby.png");
pub(super) const SILENCE: &str = "anullsrc=channel_layout=stereo:sample_rate=48000";
// Exact ticks for 24/25/30/50/60, 24000/1001, 30000/1001 and 60000/1001.
// AVTB alternates which side of a half-frame boundary it lands on when
// converting 60 to 30 fps. This makes motion uneven despite perfect CFR PTS.
pub(super) const MEDIA_TICKS:i64=3_600_000;

#[derive(Clone)]
pub(super) struct Tools {
    pub data: PathBuf,
    pub directory: PathBuf,
}

impl Tools {
    pub fn path(&self, name: &str) -> PathBuf {
        let file = format!("{name}{}", env::consts::EXE_SUFFIX);
        let bundled = self.directory.join(&file);
        let helper = matches!(name, "VRCast.AudioCapture" | "VRCast.WindowCapture");
        if !helper && bundled.is_file() { return bundled; }
        let exe = env::current_exe().ok();
        let base = exe.as_deref().and_then(Path::parent);
        if helper && let Some(base) = base && base.join(".payload").is_file() {
            return base.join("tools").join(&file);
        }
        if helper && bundled.is_file() { return bundled; }
        let installed = self.data.join("tools").join(&file);
        if installed.is_file() { return installed; }
        if let Some(base) = base {
            for path in [base.join(&file),base.join("tools").join(&file)] {
                if path.is_file() { return path; }
            }
        }
        if let Some(path) = env::var_os("PATH")
            && let Some(found) = env::split_paths(&path).filter(|p|p.is_absolute())
                .map(|dir|dir.join(&file)).find(|path|path.is_file())
        {
            return found;
        }
        bundled
    }

    pub fn ffmpeg(&self) -> Command {
        command(self.path("ffmpeg"))
    }
}

pub(super) fn command(name: impl AsRef<OsStr>) -> Command {
    let mut child = Command::new(name);
    child.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    child.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    child
}

/// For short, bounded operations only. Live producers are streamed, never
/// accumulated with wait_with_output.
pub(super) async fn collect(mut cmd: Command, input: Option<&[u8]>, seconds: u64) -> Result<Output> {
    timeout(Duration::from_secs(seconds), async move {
        if input.is_some() { cmd.stdin(Stdio::piped()); }
        let mut child = cmd.spawn().context("Не удалось запустить компонент эфира.")?;
        let stdin = child.stdin.take();
        let write = async move {
            if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                pipe.write_all(bytes).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let (output, _) = tokio::try_join!(child.wait_with_output(), write)?;
        Ok::<_, anyhow::Error>(output)
    }).await.context("Компонент эфира не ответил вовремя.")?
}

#[derive(Clone, Copy, Default)]
pub(super) struct Features {
    pub zmq: bool,
    pub priming: bool,
    pub audio_overlap: bool,
}

impl Features {
    pub async fn detect(tools: &Tools) -> Self {
        let mut filters = tools.ffmpeg();
        filters.args(["-hide_banner", "-filters"]);
        let mut noise = tools.ffmpeg();
        noise.args(["-hide_banner", "-h", "bsf=noise"]);
        let (filters, noise) = tokio::join!(collect(filters, None, 4), collect(noise, None, 4));
        let filters = filters.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        Self {
            zmq: filters.split_whitespace().any(|w| w == "azmq")
                && filters.split_whitespace().any(|w| w == "zmq"),
            priming: noise.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("-drop ")),
            audio_overlap: ["adelay","asettb"].iter().all(|name|filters.split_whitespace().any(|w|w==*name)),
        }
    }
}

pub(super) async fn detect_encoder(tools: &Tools) -> Encoder {
    for encoder in [Encoder::Nvenc, Encoder::Amf { idr: true }, Encoder::Amf { idr: false }, Encoder::Qsv] {
        if probe_encoder(tools,encoder).await.is_ok() { return encoder; }
    }
    Encoder::Cpu
}

/// A successful single frame does not guarantee that the installed driver
/// accepts our low-latency options or emits usable parameter sets at the
/// next GOP. Validate the very same TS contract that a late viewer receives.
pub(super) async fn probe_encoder(tools: &Tools, encoder: Encoder) -> Result<()> {
    let profile = Profile { height:480,fps:30,bitrate:1500,encoder,remote:true,light:false };
    let mut args = base();
    push(&mut args,&["-f","lavfi","-i","color=size=854x480:rate=30:duration=0.6",
        "-f","lavfi","-i",SILENCE,"-map","0:v:0","-map","1:a:0","-t","0.6"]);
    output(&mut args,profile,Video::Motion,Features::default());
    let mut cmd = tools.ffmpeg();
    cmd.args(args);
    let result = collect(cmd,None,8).await?;
    ensure!(result.status.success(),"Не удалось открыть выбранный кодировщик.");
    let mut parser = super::transport::Parser::default();
    let mut units = parser.read(&result.stdout)?;
    units.extend(parser.end()?);
    let mut keys = 0;
    let mut last = None;
    for frame in units.iter().filter(|f| f.video) {
        if let Some(previous) = last {
            ensure!(frame.pts-previous == profile.frame_ticks(), "Неравномерные метки видео.");
        }
        last = Some(frame.pts);
        if frame.key {
            let picture = super::transport::elementary(frame.as_ref()).context("Неполный кадр.")?;
            ensure!(super::rtsp::independent(picture.as_ref()), "Нет заголовков H.264.");
            keys += 1;
        }
    }
    ensure!(keys >= 2 && units.iter().any(|f| !f.video), "Нет повторного ключевого кадра или звука.");
    Ok(())
}

pub(super) fn push(args: &mut Vec<String>, values: &[&str]) {
    args.extend(values.iter().map(|s| (*s).to_string()));
}

pub(super) fn base() -> Vec<String> {
    ["-hide_banner", "-loglevel", "error", "-nostdin", "-filter_threads", "1", "-filter_complex_threads", "1"]
        .map(String::from).into()
}

#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) enum Video { Motion, WindowNv12, Pause, Standby }

fn encode(args: &mut Vec<String>, p: Profile, kind:Video) {
    let still=matches!(kind,Video::Pause | Video::Standby);
    let poster=kind==Video::Standby;
    // The cached still lasts 1.6 seconds: 75 complete AAC frames and either
    // 48 or 96 video frames. Four 0.4 second GOPs divide it exactly.
    let gop = if still { p.fps * 2 / 5 } else { p.fps / 2 }.to_string();
    let rate = format!("{}k", p.bitrate);
    let mut max = rate.clone();
    // A frozen GOP is replayed every 400 ms. A one-second VBV would
    // repeatedly spend its initial burst on the same I-frame.
    let mut buffer = if still { format!("{}k",p.bitrate*3/10) } else { rate.clone() };
    let encoder = if still { Encoder::Cpu } else { p.encoder };
    push(args, &["-c:v", encoder.codec()]);
    match encoder {
        Encoder::Nvenc => {
            push(args, &["-preset", "p3", "-tune", "ll", "-rc-lookahead", "0", "-rc",
                if p.remote { "cbr" } else { "vbr" }, "-forced-idr", "1"]);
            if !p.remote {
                max = format!("{}k", (p.bitrate * 3).div_ceil(2));
                buffer = format!("{}k", p.bitrate * 2);
            }
        }
        Encoder::Amf { idr } => {
            push(args, &["-usage", "lowlatency", "-quality", "speed", "-rc", "cbr"]);
            if idr { push(args, &["-forced_idr", "1", "-header_spacing", &gop]); }
        }
        Encoder::Qsv => push(args, &["-preset", "veryfast", "-async_depth", "1"]),
        Encoder::Cpu => {
            let threads = std::thread::available_parallelism().map_or(2, |v| v.get() / 2).clamp(2, 8);
            push(args, &["-preset", if !poster && (p.light || still) { "ultrafast" } else { "veryfast" },
                "-tune", "zerolatency", "-threads", &if still { 2 } else { threads }.to_string(),
                "-sc_threshold", "0"]);
            // -profile:v main only limits the features x264 may use. Ultrafast
            // otherwise emits Constrained Baseline, changing SPS and PPS on
            // the same viewer URL at every standby or load-shedding transition.
            if kind==Video::Pause {
                push(args, &["-x264-params", "subme=0:me=dia:analyse=none:cabac=1:weightp=1"]);
            } else if p.light || poster {
                push(args, &["-x264-params", "cabac=1:weightp=1"]);
            }
        }
    }
    // The title image is encoded once and replayed every 400 ms. x264
    // CRF 26 keeps the live ABR picture-init QP in the PPS while limiting
    // the repeated cost of the same IDR. Paused content stays independent.
    if poster {push(args,&["-crf","26"]);} else {push(args,&["-b:v",&rate]);}
    // The WGC helper already emits packed NV12 at the final size. On HD
    // x264, keep those planes instead of separating and interleaving UV
    // again. No gain was measured at 480p. Hardware paths stay unchanged.
    let nv12 = encoder == Encoder::Qsv
        || (kind == Video::WindowNv12 && encoder == Encoder::Cpu && p.height >= 720);
    push(args, &["-profile:v", "main", "-level:v", if p.height > 720 && p.fps > 30 { "4.2" } else { "4.1" },
        "-maxrate", &max, "-bufsize", &buffer, "-g", &gop, "-keyint_min", &gop, "-bf", "0",
        "-pix_fmt", if nv12 { "nv12" } else { "yuv420p" }]);
}

pub(super) fn output(args: &mut Vec<String>, p: Profile, kind: Video, features: Features) {
    push(args, &["-sn", "-dn", "-map_chapters", "-1", "-map_metadata", "-1",
        "-r", &p.fps.to_string(), "-fps_mode", "cfr"]);
    encode(args, p, kind);
    push(args, &["-c:a", "aac", "-b:a", "128k", "-ar", "48000", "-ac", "2"]);
    if features.priming {
        push(args, &["-bsf:a", "noise=drop='eq(n,0)'"]);
    }
    push(args, &["-max_muxing_queue_size", "4096", "-max_interleave_delta", "150000",
        "-mpegts_start_pid", "256", "-mpegts_pmt_start_pid", "4096",
        "-mpegts_flags", "+resend_headers", "-pes_payload_size", "0", "-omit_video_pes_length", "0",
        "-muxdelay", "0", "-muxpreload", "0", "-flush_packets", "1", "-f", "mpegts", "pipe:1"]);
}

pub(super) fn map_preview(args: &mut Vec<String>, filter: &str, bitmap: Option<u64>) {
    if let Some(sub) = bitmap {
        let graph = format!("[0:V:0][0:s:{sub}]overlay=0:0:eof_action=pass:repeatlast=1:format=auto,{filter}[vout]");
        push(args,&["-filter_complex",&graph,"-map","[vout]"]);
    } else {
        push(args,&["-map","0:V:0","-vf",filter]);
    }
}

pub(super) fn still(mut args: Vec<String>, p: Profile, features: Features, filter: &str, bitmap: Option<u64>, kind:Video) -> Vec<String> {
    let fps = p.fps.to_string();
    // Encode exactly one complete, self-contained GOP. Decoder, scaler and
    // encoder share a graph, including when freezing a picture from MPEG-TS.
    let vf = format!("{filter}{},format=yuv420p,loop=loop=-1:size=1:start=0,settb=expr=1/{fps},setpts=N", p.scale());
    push(&mut args, &["-f", "lavfi", "-i", SILENCE]);
    map_preview(&mut args,&vf,bitmap);
    push(&mut args, &["-map", "1:a:0", "-t", "0.400"]);
    output(&mut args, p, kind, features);
    args
}

fn escaped(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        let c = if c == '\\' { '/' } else { c };
        if c == '\'' || c == ':' { out.push_str("\\\\"); }
        if matches!(c, '\'' | ',' | ';' | '[' | ']') { out.push('\\'); }
        out.push(c);
    }
    out
}

/// A library refresh can return a different URL and headers. An in-place
/// track change is intentionally limited to the validated track settings.
pub(super) fn tracks(media: &Value) -> Value {
    json!({
        "audioTrack":media["audioTrack"].as_u64().unwrap_or_default().min(63),
        "subtitle":media["subtitle"],
        "subStyle":media["subStyle"].as_str().unwrap_or("normal")
    })
}

pub(super) fn preview_subtitles(media: &Value, source: &str, position: f64) -> (String,Option<u64>) {
    let sub = &media["subtitle"];
    if sub["kind"] == "embedded" && sub["bitmap"] == true {
        return (String::new(),Some(sub["index"].as_u64().unwrap_or_default()));
    }
    let text = subtitles(media,source)
        .map_or_else(String::new,|f|format!("setpts=PTS+{position:.6}/TB,{f},setpts=PTS-STARTPTS,"));
    (text,None)
}

fn subtitles(media: &Value, source: &str) -> Option<String> {
    let subtitle = &media["subtitle"];
    let mut selection = String::new();
    let path = match subtitle["kind"].as_str()? {
        "external" => subtitle["path"].as_str()?,
        "embedded" if !source.contains("://") => {
            selection = format!(":si={}", subtitle["index"].as_u64().unwrap_or_default());
            source
        }
        _ => return None,
    };
    if path.is_empty() || path.contains("://") { return None; }
    let size = match media["subStyle"].as_str() {
        Some("small") => 14,
        Some("large") => 24,
        _ => 18,
    };
    let (font, dir) = if cfg!(windows) {
        // The Windows build of libass uses DirectWrite for system fonts.
        // fontsdir is for additional files: enumerating the entire system
        // folder here eagerly loads hundreds of fonts per decoder/encoder.
        ("Arial", None)
    } else {
        ("DejaVu Sans", ["/usr/share/fonts/truetype/dejavu", "/usr/share/fonts/dejavu", "/usr/share/fonts/TTF"]
            .iter().find(|dir| Path::new(dir).join("DejaVuSans.ttf").is_file()).map(|s| s.to_string()))
    };
    let fonts = dir.map_or_else(String::new, |dir| format!(":fontsdir={}", escaped(&dir)));
    let style = format!("FontName={font},FontSize={size},PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,BorderStyle=1,Outline=2,Shadow=0,MarginV=14");
    Some(format!("subtitles=filename={}{selection}{fonts}:force_style={}", escaped(path), escaped(&style)))
}

fn headers(media: &Value, path:&str) -> String {
    let mut out = String::new();
    let selected=if media["audioUrl"]==path {
        media.get("audioHeaders").unwrap_or(&media["headers"])
    }else{&media["headers"]};
    if let Some(fields) = selected.as_object() {
        for (name, value) in fields {
            if matches!(name.to_ascii_lowercase().as_str(), "referer" | "user-agent" | "origin" | "cookie")
                && let Some(text) = value.as_str()
                && text.len() <= 8192
                && !text.chars().any(|c| c.is_control())
            {
                out.push_str(&format!("{name}: {text}\r\n"));
            }
        }
    }
    out
}

pub(super) fn source(media: &Value, key: &str) -> Option<String> {
    media[key].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(super) fn media_source(media: &Value) -> Option<String> {
    ["combinedUrl", "videoUrl", "audioUrl"].iter().find_map(|key| source(media, key))
}

pub(super) fn input(args: &mut Vec<String>, media: &Value, path: &str, position: f64, hw: bool) -> Result<()> {
    ensure!(!path.is_empty() && !path.contains('\0'), "Пустой или недопустимый источник.");
    let remote = path.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || path.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !remote && (!Path::new(path).is_absolute() || path.contains("://")) {
        bail!("Неподдерживаемый тип источника.");
    }
    if position > 0.0 && media["live"] != true {
        // A 30/60-fps boundary rarely lands on an exact millisecond. Seeking
        // even slightly past it can discard the first video frame of a cut.
        push(args, &["-ss", &format!("{position:.6}")]);
    }
    if remote {
        let fields = headers(media,path);
        if !fields.is_empty() { push(args, &["-headers", &fields]); }
        push(args, &["-protocol_whitelist", "http,https,tcp,tls,crypto,data,httpproxy",
            "-probesize", "2000000", "-analyzeduration", "1200000",
            "-rw_timeout", "15000000", "-reconnect", "1", "-reconnect_streamed", "1",
            "-reconnect_delay_max", "3"]);
        if media["live"] == true && path.to_ascii_lowercase().contains(".m3u8") {
            push(args, &["-live_start_index", "-1"]);
        }
    }
    if hw { push(args, &["-hwaccel", "auto"]); }
    push(args, &["-i", path]);
    Ok(())
}

pub(super) fn pts_expression(speed: f64, fps:u32) -> String {
    if speed==1. {
        // A live tempo change leaves an arbitrary offset between the input
        // and output clocks. At 60 -> 30 fps it can select 1,3,...,719
        // forever, then cut to frame 0 instead of 718 -> 0. Keep the
        // nearest whole output-frame offset that still advances the clock.
        // The offset is constant after the first frame back at 1x.
        let step=MEDIA_TICKS/i64::from(fps);
        let half=step/2;
        return format!("if(isnan(PREV_OUTPTS),PTS,PTS+ceil((PREV_OUTPTS-PREV_INPTS-min({half},max(0,PTS-PREV_INPTS-1)))/{step})*{step})");
    }
    format!("if(isnan(PREV_OUTPTS),PTS/{speed},PREV_OUTPTS+(PTS-PREV_INPTS)/{speed})")
}

#[cfg(test)]
pub(super) fn queue(
    settings:&Value, media:&Value, p:Profile, position:f64, features:Features, control:Option<Control>,
)->Result<Vec<String>> {
    Ok(queue_plan(settings,media,p,position,features,control,Pacing::Normal)?.args)
}

pub(super) struct QueuePlan {
    pub args:Vec<String>,
    pub audio_overlap:bool,
}

#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) enum Pacing { Normal, CatchUp, Preload }

fn pace_finite(chain:&mut String, media:&str, pacing:Pacing) {
    // Nothing from the old desktop may be sent during a file open. Its
    // replacement takes the very next PTS, so an independent realtime
    // gate starting at the first decoded frame would keep that cold-open
    // delay forever. Give only the sleep filter 20% headroom for 1.8 s.
    // N is frames for video and samples for audio. Truncate in whole
    // input ticks, restore the exact original PTS before the encoder.
    // The Rust mux is always paced by the original presentation clock.
    let advance=match pacing {
        Pacing::Normal=>None,
        Pacing::CatchUp=>Some("trunc(min(N/6,0.300/TB))"),
        // The inverse for an early local preload. Spread the first
        // 150 ms of work over 1.35 s so a second x264 cannot starve the
        // outgoing clip. This path has at least 1.5 s of advance notice.
        Pacing::Preload=>Some("(-trunc(min(8*N,1.200/TB)))"),
    };
    if let Some(shift)=advance { chain.push_str(&format!(",{media}setpts='PTS-{shift}'")); }
    chain.push_str(&format!(",{media}realtime=limit=8"));
    if let Some(shift)=advance { chain.push_str(&format!(",{media}setpts='PTS+{shift}'")); }
}

pub(super) fn queue_plan(
    settings: &Value,
    media: &Value,
    p: Profile,
    position: f64,
    features: Features,
    control: Option<Control>,
    pacing: Pacing,
) -> Result<QueuePlan> {
    let mut args = base();
    push(&mut args, &["-fflags", "+genpts"]);
    let video = source(media, "videoUrl");
    let audio = source(media, "audioUrl");
    let split = video.is_some() && audio.is_some() && video != audio;
    let real_video = split || media["hasVideo"].as_bool().unwrap_or(video.is_some() || audio.is_none());
    let real_audio = split || media["hasAudio"].as_bool().unwrap_or(audio.is_some() || video.is_none());
    ensure!(real_video || real_audio, "Нет звуковой или видеодорожки.");
    let hw = p.encoder != Encoder::Cpu && real_video;
    let path = media_source(media).context("Не задан источник видео.")?;
    let source_fps=number(&media["fps"],0.);
    // Frame-threaded AVC holds additional decoded pictures per worker.
    // Restrict only the known software video input. Never apply this to
    // a separate audio input, a synthetic source, or the output encoder.
    if real_video && !hw && media["videoCodec"]=="h264" && source_fps>0. && source_fps<=60.
        && matches!(media["width"].as_u64(),Some(1..=1920))
        && matches!(media["height"].as_u64(),Some(1..=1080))
    {
        push(&mut args,&["-threads:v","2"]);
    }
    if let (Some(v), Some(a), true) = (video, audio, split) {
        input(&mut args, media, &v, position, hw)?;
        input(&mut args, media, &a, position, false)?;
    } else {
        input(&mut args, media, &path, position, hw)?;
    }
    let v = usize::from(!real_video);
    let a = usize::from(split || !real_audio);
    if !real_video {
        push(&mut args, &["-f", "lavfi", "-i",
            &format!("color=c=0x080611:s={}x{}:r={}", p.width(), p.height, p.fps)]);
    }
    if !real_audio { push(&mut args, &["-f", "lavfi", "-i", SILENCE]); }
    let tempo = speed(settings);
    let volume = level(settings);
    let mut vf = p.scale();
    // Rescale before changing tempo. Some containers use one tick per
    // source frame, which cannot represent fractional playback speeds.
    // Quantise once in the filter graph rather than relying on the output
    // muxer's late-frame duplication heuristic.
    let mut tail = format!("settb=expr=1/{MEDIA_TICKS},setpts@media_pts='{}',fps=fps={}:round=near",
        pts_expression(tempo,p.fps),p.fps);
    // Drop surplus input pictures before resizing. For slower inputs,
    // resize once before duplication. Captions need original file time.
    if real_video && (split || media["subtitle"]["kind"].is_null())
        && source_fps*tempo>f64::from(p.fps)
    {
        std::mem::swap(&mut vf,&mut tail);
    }
    // At nominal speed WSOLA can still shorten leading silence and offset
    // the first cue. Keep it only for non-unit speed or hot tempo commands.
    let mut af = String::from("aresample=48000:async=1000:first_pts=0");
    if tempo!=1. || control.is_some() {
        af.push_str(&format!(",atempo@media_tempo={tempo}"));
    }
    af.push_str(&format!(",volume@media_volume={volume:.3},alimiter=limit=0.97:level=disabled:latency=1"));
    // At -shortest the AAC encoder flushes with an empty overlap window.
    // Reserve half a window for the next clip, and ask for one extra unit
    // of lookahead. EncoderPipe emits the previous PES at each real slot,
    // so the terminal flush packet never reaches the continuous decoder.
    let audio_overlap=features.priming && features.audio_overlap && real_video && real_audio && media["live"]!=true;
    // Keep sample numbers integral. (N-1024)/SR/TB can truncate one
    // sample after a seek, which produces adjacent 1918/1922 PES steps.
    af.push_str(if audio_overlap {",adelay=512S:all=1,asettb=1/48000,asetpts=N-1024"}else{",asetpts=N/SR/TB"});
    if media["live"] != true {
        // The picture sets the boundary of a finite video. WSOLA can end a
        // packet early, and a file may simply have trailing silent video.
        // Let -shortest stop the padding when video ends. Never pad an
        // audio-only source whose replacement picture is itself infinite.
        if real_video && real_audio { af.push_str(",apad=packet_size=1024"); }
        // Pace both tracks before encoding. A full OS pipe is still a
        // hard bound, but should not be the normal way to throttle workers.
        // The limit is the stall recovery window, not additional buffering.
        pace_finite(&mut tail,"",pacing);
        pace_finite(&mut af,"a",pacing);
        #[cfg(test)]
        if (position==0. && media["fixtureSlowPlayout"]==true)
            || (p.fps==60 && position<6. && media["fixtureSlowFps"]==true) {
            // Delay both tracks without changing PTS, as a saturated
            // encoder would. In the FPS trial keep the debt rising on the
            // light encoder too, then remove contention before retry.
            tail=tail.replace("realtime=limit=8","realtime=limit=8:speed=0.65");
            af=af.replace("realtime=limit=8","realtime=limit=8:speed=0.65");
        }
    }
    if let Some(control) = control {
        tail.push_str(&control.video_filter());
        af.push_str(&control.audio_filter());
    }
    let sub = &media["subtitle"];
    let use_sub = !split && real_video;
    if use_sub && sub["kind"] == "embedded" && sub["bitmap"] == true {
        let index = sub["index"].as_u64().unwrap_or(0);
        let canvas = vf.replace(",pad=", ",format=yuva420p,pad=").replace(",setsar=1", ":color=black@0,setsar=1");
        let graph = format!("[{v}:V:0]{vf}[v0];[{v}:s:{index}]{canvas}[s0];[v0][s0]overlay=0:0:eof_action=pass:repeatlast=1:format=auto,{tail}[vout]");
        push(&mut args, &["-filter_complex", &graph, "-map", "[vout]"]);
    } else {
        if use_sub && let Some(filter) = subtitles(media, &path) {
            if position > 0.0 {
                // Render at file time, then restore the incoming timeline.
                // STARTPTS would erase a legitimate late video track.
                let offset=(position*MEDIA_TICKS as f64).round() as i64;
                vf.push_str(&format!(",settb=expr=1/{MEDIA_TICKS},setpts=PTS+{offset},{filter},setpts=PTS-{offset}"));
            } else {
                vf.push_str(&format!(",{filter}"));
            }
        }
        push(&mut args, &["-map", &format!("{v}:V:0"), "-vf", &format!("{vf},{tail}")]);
    }
    let track = if !split && real_audio { number(&media["audioTrack"], 0.0) as u32 } else { 0 };
    push(&mut args, &["-map", &format!("{a}:a:{track}"), "-shortest", "-af", &af]);
    // Drop encoded pictures while leaving the AAC remuxer live. A reopen
    // at a later playhead gets an intact stream from the same file.
    #[cfg(test)]
    if position==0. && media["fixturePictureLoss"]==true {
        push(&mut args,&["-bsf:v","noise=drop='gte(n,60)'"]);
    }
    // Test only: a real second H.264 configuration with the same geometry
    // and rate. No assumption about which headers a GPU will negotiate.
    #[cfg(test)]
    if media["fixtureAlternateHeaders"]==true {
        push(&mut args,&["-x264-params","cabac=0:weightp=0"]);
    }
    // Test a rejected second encoder without requiring a GPU or opening
    // any real hardware device on hosted CI runners.
    #[cfg(test)]
    let reject=media["fixtureNoSecondEncoder"]==true && p.encoder!=Encoder::Cpu;
    #[cfg(test)]
    let p=if reject{Profile{encoder:Encoder::Cpu,..p}}else{p};
    output(&mut args, p, Video::Motion, features);
    #[cfg(test)]
    if reject {
        let codec=args.iter_mut().find(|arg|arg.as_str()==p.encoder.codec()).expect("video encoder");
        *codec="h264_nvenc_fixture_unavailable".into();
    }
    Ok(QueuePlan {args,audio_overlap})
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::profile::Limits;

    #[cfg(windows)]
    #[tokio::test]
    #[ignore="Real FFmpeg on the isolated Windows guest"]
    async fn windows_subtitle_preview() -> Result<()> {
        compare_subtitle_fonts().await
    }

    #[cfg(target_os="linux")]
    #[tokio::test]
    #[ignore="Real FFmpeg on the isolated Linux guest"]
    async fn linux_subtitle_preview() -> Result<()> {
        compare_subtitle_fonts().await
    }

    #[cfg(any(windows,target_os="linux"))]
    async fn compare_subtitle_fonts() -> Result<()> {
        ensure!(env::var("RUNNER_ENVIRONMENT").as_deref()==Ok("github-hosted"));
        let temp=tempfile::tempdir()?;
        let sub=temp.path().join("clip.ru.srt");
        std::fs::write(&sub,"1\n00:00:00,000 --> 00:00:03,000\nCI subtitles — первый кадр\n\n")?;
        let case=json!({"subtitle":{"kind":"external","path":sub}});
        let (configured,_)=preview_subtitles(&case,"",0.);
        #[cfg(windows)]
        let fonts=format!("{}/Fonts",env::var("WINDIR")?);
        #[cfg(target_os="linux")]
        let fonts=String::from("/usr/share/fonts/truetype/dejavu");
        ensure!(Path::new(&fonts).is_dir(),"missing guest font directory");
        let system=configured.replace(&format!(":fontsdir={}",escaped(&fonts)), "");
        ensure!(system.contains(":force_style=") && !system.contains(":fontsdir="));
        let original=system.replacen(":force_style=",&format!(":fontsdir={}:force_style=",escaped(&fonts)),1);
        let mut baseline:Option<Vec<u8>>=None;
        for (i,filter) in [&system,&original,&original,&system].into_iter().enumerate(){
            let mut cmd=command("ffmpeg");
            let vf=format!("{filter}scale=800:450:flags=fast_bilinear,format=bgra");
            cmd.args(["-hide_banner","-nostdin","-nostats","-benchmark","-loglevel","info",
                "-filter_threads","1","-threads","1","-f","lavfi","-i","color=black:s=320x180:r=30",
                "-vf",&vf,"-an","-threads","1","-frames:v","1","-pix_fmt","bgra","-f","rawvideo","pipe:1"]);
            let start=std::time::Instant::now();
            let out=collect(cmd,None,35).await?;
            let ms=start.elapsed().as_millis();
            let log=String::from_utf8_lossy(&out.stderr);
            let font_files=log.matches("Loading font file").count();
            let directwrite=log.to_lowercase().contains("directwrite");
            let bench:Vec<_>=log.lines().filter(|l|l.starts_with("bench:")).collect();
            let lit=out.stdout.chunks_exact(4).filter(|p|p[0]>128).count();
            let changed=baseline.as_ref().map_or(0,|b|b.iter().zip(&out.stdout).filter(|(l,r)|l!=r).count());
            println!("PREVIEW_FONTS trial={i} directory={} elapsed_ms={ms} directwrite={directwrite} files={font_files} white={lit} changed_bytes={changed} {bench:?}",filter==&original);
            ensure!(out.status.success() && out.stdout.len()==800*450*4 && lit>100,"missing text in trial {i}");
            ensure!(changed==0,"subtitle pixels changed in trial {i}");
            if filter==&system {
                ensure!(font_files==0,"unexpected font directory scan");
                if cfg!(windows) {ensure!(directwrite,"unexpected font provider");}
                if cfg!(target_os="linux") {ensure!(log.to_lowercase().contains("fontconfig"),"missing Fontconfig");}
            }
            baseline.get_or_insert(out.stdout);
        }
        Ok(())
    }

    fn make(media: Value, mut profile: Profile) -> Vec<String> {
        profile.remote = true;
        queue(&json!({"playbackSpeed":1.25, "mediaVolume":0}), &media,
            profile, 2.5, Features { zmq:false, priming:true, audio_overlap:true }, None).unwrap()
    }

    fn option<'a>(args: &'a [String], key: &str) -> &'a str {
        &args[args.iter().position(|v| v == key).unwrap() + 1]
    }

    #[tokio::test]
    async fn seek_precision_and_neutral_tempo_preserve_the_clock() {
        let p=Profile::from_settings(&Value::Null, Encoder::Cpu, Limits::default());
        let media=json!({"combinedUrl":"https://example.test/clip.mp4"});
        let build=|speed,control|queue(&json!({"playbackSpeed":speed}),&media,p,53./30.,
            Features::default(),control).unwrap();
        let plain=build(1.,None);
        assert_eq!(option(&plain,"-ss"),"1.766667");
        assert!(!option(&plain,"-af").contains("atempo"));
        assert!(option(&build(0.5,None),"-af").contains("atempo@media_tempo=0.5"));
        let hot=build(1.,Some(Control::allocate().await.unwrap()));
        assert!(option(&hot,"-af").contains("atempo@media_tempo=1,"));
    }

    #[test]
    fn pacing_offsets_surround_only_the_sleep_filter_of_a_finite_cut() {
        let p=Profile::from_settings(&Value::Null,Encoder::Cpu,Limits::default());
        for (live,pacing) in [(true,Pacing::CatchUp),(false,Pacing::CatchUp),(false,Pacing::Normal),
            (true,Pacing::Preload),(false,Pacing::Preload)] {
            let media=json!({"combinedUrl":"https://example.test/clip.mp4","live":live});
            let args=queue_plan(&Value::Null,&media,p,0.,Features::default(),None,pacing).unwrap().args;
            for (option_name,kind) in [("-vf",""),("-af","a")] {
                let filter=option(&args,option_name);
                assert_eq!(filter.contains("realtime=limit=8"),!live);
                let advance=if pacing==Pacing::Preload{"(-trunc(min(8*N,1.200/TB)))"}else{"trunc(min(N/6,0.300/TB))"};
                let gate=format!("{kind}setpts='PTS-{advance}',{kind}realtime=limit=8,{kind}setpts='PTS+{advance}'");
                assert_eq!(filter.contains(&gate),pacing!=Pacing::Normal && !live);
            }
        }
    }

    #[test]
    fn split_requests_keep_distinct_video_and_audio_headers() {
        let profile=Profile::from_settings(&Value::Null,Encoder::Cpu,Limits::default());
        let mut media=json!({"videoUrl":"https://v.example.test/v","audioUrl":"https://a.example.test/a",
            "headers":{"Origin":"https://video.invalid"},"audioHeaders":{"Origin":"https://audio.invalid"}});
        let args=make(media.clone(),profile);
        let inputs=args.iter().enumerate().filter(|(_,v)|v.as_str()=="-i").map(|(i,_)|i).collect::<Vec<_>>();
        assert_eq!(option(&args[..inputs[0]],"-headers"),"Origin: https://video.invalid\r\n");
        assert_eq!(option(&args[inputs[0]+2..inputs[1]],"-headers"),"Origin: https://audio.invalid\r\n");
        media["audioHeaders"]=Value::Null;
        assert_eq!(make(media,profile).iter().filter(|s|s.as_str()=="-headers").count(),1);
    }

    #[test]
    fn decoder_limit_is_scoped_to_known_software_avc_input() {
        let p=Profile::from_settings(&Value::Null,Encoder::Cpu,Limits::default());
        let media=json!({"videoUrl":"https://example.test/clip.mp4","audioUrl":"https://example.test/a.aac",
            "videoCodec":"h264","width":1920,"height":1080,"fps":59.94});
        let args=make(media.clone(),p);
        let input=args.iter().position(|v|v=="-i").unwrap();
        assert_eq!(option(&args[..input],"-threads:v"),"2");
        assert!(!args[input..].iter().any(|v|v=="-threads:v"));
        assert!(args[input..].iter().any(|v|v=="-threads"));
        for (key,value) in [("fps",json!(120)),("fps",Value::Null),("height",json!(2160)),
            ("width",json!(3840)),("width",Value::Null),("videoCodec",json!("av1"))] {
            let mut other=media.clone();
            other[key]=value;
            assert!(!make(other,p).iter().any(|v|v=="-threads:v"));
        }
        assert!(!make(media.clone(),Profile{encoder:Encoder::Nvenc,..p}).iter().any(|v|v=="-threads:v"));
        let mut audio=media;
        audio["videoUrl"]=Value::Null;
        audio["hasVideo"]=json!(false);
        assert!(!make(audio,p).iter().any(|v|v=="-threads:v"));
    }

    #[test]
    fn only_resize_frames_that_will_reach_the_encoder() {
        let config=json!({"quality":"720p","fps":30,"mediaFps":30});
        let p=Profile::from_settings(&config,Encoder::Cpu,Limits::default());
        let early=|fps,speed,subtitle| {
            let media=json!({"combinedUrl":"https://example.test/clip.mp4","fps":fps,"subtitle":subtitle});
            let args=queue(&json!({"playbackSpeed":speed}),&media,p,0.,Features::default(),None).unwrap();
            let vf=option(&args,"-vf");
            let scale=vf.find("scale=").unwrap();
            let sample=vf.find("fps=fps=").unwrap();
            assert!(vf.find("realtime=limit").unwrap()>scale.max(sample));
            sample<scale
        };
        assert!(early(60,1.,Value::Null));
        assert!(early(30,2.,Value::Null));
        assert!(!early(60,0.5,Value::Null));
        assert!(!early(24,1.,Value::Null));
        assert!(!early(60,1.,json!({"kind":"external","path":"captions.srt"})));
    }

    #[test]
    fn only_a_real_finite_video_can_drive_audio_padding() {
        let p=Profile::from_settings(&Value::Null, Encoder::Cpu, Limits::default());
        for (video,audio,live,pad) in [
            (true,true,false,true), (false,true,false,false), (true,false,false,false),
            (true,true,true,false), (false,true,true,false)
        ] {
            let args=make(json!({"combinedUrl":"https://example.test/clip.mp4",
                "hasAudio":audio,"hasVideo":video,"live":live}),p);
            assert!(args.iter().any(|a|a=="-shortest"));
            assert_eq!(option(&args,"-af").contains(",apad=packet_size=1024,arealtime"),pad);
            assert_eq!(option(&args,"-af").contains("adelay=512S:all=1,asettb=1/48000,asetpts=N-1024"),pad);
            assert_eq!(option(&args,"-bsf:a"),"noise=drop='eq(n,0)'");
        }
    }

    #[test]
    fn hd_nv12_window_input_changes_only_the_cpu_pixel_format() {
        for encoder in [Encoder::Cpu, Encoder::Nvenc, Encoder::Qsv, Encoder::Amf{idr:true}] {
            for height in [480,720,1080] {
                let mut p=Profile::from_settings(&Value::Null,encoder,Limits::default());
                p.encoder=encoder;
                p.height=height;
                let mut ordinary=Vec::new();
                let mut window=Vec::new();
                encode(&mut ordinary,p,Video::Motion);
                encode(&mut window,p,Video::WindowNv12);
                if encoder==Encoder::Cpu && height>=720 {
                    let pos=ordinary.iter().position(|v|v=="-pix_fmt").unwrap()+1;
                    assert_eq!(ordinary[pos],"yuv420p");
                    ordinary[pos]="nv12".to_owned();
                }
                assert_eq!(ordinary,window);
            }
        }
    }

    #[test]
    fn route_only_edits_match_the_real_motion_encoder_arguments() {
        for encoder in [Encoder::Cpu, Encoder::Nvenc, Encoder::Qsv, Encoder::Amf{idr:true}, Encoder::Amf{idr:false}] {
            let local=Profile{height:720,fps:60,bitrate:4500,encoder,remote:false,light:false};
            for other in [Profile{remote:true,..local},Profile{fps:30,..local},
                Profile{height:1080,..local},Profile{bitrate:2500,..local}] {
                for kind in [Video::Motion, Video::WindowNv12] {
                    let mut a=Vec::new();
                    let mut b=Vec::new();
                    encode(&mut a,local,kind);
                    encode(&mut b,other,kind);
                    assert_eq!(local.same_encoding(other),a==b && local.height==other.height);
                    assert_eq!(other.same_encoding(local),local.same_encoding(other));
                }
            }
        }
    }

    #[test]
    fn encoders_honor_real_output_profile_and_manual_bitrate() {
        let mut p = Profile::from_settings(&json!({"quality":"1080p","videoBitrate":2500}), Encoder::Cpu, Limits::default());
        for encoder in [Encoder::Nvenc, Encoder::Amf { idr: true }, Encoder::Qsv, Encoder::Cpu] {
            p.encoder = encoder;
            let args = make(json!({"combinedUrl":"https://example.test/clip.mp4"}), p);
            assert_eq!(option(&args, "-c:v"), encoder.codec());
            assert_eq!(option(&args, "-b:v"), "2500k");
            assert_eq!(option(&args, "-maxrate"), "2500k");
            assert_eq!(option(&args, "-level:v"), "4.2");
            assert_eq!(option(&args, "-g"), "30");
            assert_eq!(option(&args, "-bf"), "0");
            assert_eq!(option(&args, "-bsf:a"), "noise=drop='eq(n,0)'");
            assert_eq!(option(&args, "-pix_fmt"), if encoder == Encoder::Qsv { "nv12" } else { "yuv420p" });
            assert!(option(&args, "-af").contains("volume@media_volume=0.000"));
        }
    }

    #[test]
    fn split_stream_inputs_seek_together_and_headers_cannot_inject_lines() {
        let p = Profile::from_settings(&Value::Null, Encoder::Cpu, Limits::default());
        let args = make(json!({"videoUrl":"https://example.test/v","audioUrl":"https://example.test/a",
            "audioTrack":9,"headers":{"Origin":"https://example.test","X-Unknown":"hidden","Cookie":"one\r\nBad: header"}}), p);
        assert!(args.contains(&"1:a:0".to_owned()));
        assert_eq!(args.iter().filter(|v| *v == "-ss").count(), 2);
        assert_eq!(args.iter().filter(|v| *v == "-headers").count(), 2);
        assert_eq!(option(&args, "-headers"), "Origin: https://example.test\r\n");
        assert!(!args.join(" ").contains("Bad: header"));
    }

    #[test]
    fn text_and_bitmap_subtitles_follow_seek_and_platform_escaping() {
        let p = Profile::from_settings(&Value::Null, Encoder::Cpu, Limits::default());
        let args = make(json!({"combinedUrl":"https://example.test/a", "audioTrack":2,
            "subtitle":{"kind":"external","path":"C:\\Tom's [v1], file.srt"}}), p);
        assert!(args.contains(&"0:a:2".to_owned()));
        let filter = option(&args, "-vf");
        if cfg!(windows){assert!(!filter.contains(":fontsdir="));}
        assert!(filter.contains("settb=expr=1/3600000,setpts@media_pts"));
        assert!(filter.contains("fps=fps=60:round=near,realtime=limit=8"));
        assert!(option(&args,"-af").ends_with(",arealtime=limit=8"));
        assert!(filter.contains(r"C\\:/Tom\\\'s \[v1\]\, file.srt"));
        assert!(filter.contains("setpts=PTS+9000000,"));
        assert!(filter.contains("setpts=PTS-9000000,"));
        let args = make(json!({"combinedUrl":"https://example.test/a","subtitle":{"kind":"embedded","index":1,"bitmap":true}}), p);
        assert!(option(&args, "-filter_complex").contains("[0:s:1]"));
        let args = make(json!({"audioUrl":"https://example.test/a","hasVideo":false}), p);
        assert!(args.contains(&"1:V:0".to_string()));
        assert!(args.contains(&"0:a:0".to_string()));
        let args = make(json!({"videoUrl":"https://example.test/v","hasAudio":false}), p);
        assert!(args.contains(&"1:a:0".to_string()));
        let args = make(json!({"combinedUrl":"https://example.test/live","live":true}), p);
        assert!(!args.join(" ").contains("realtime=limit"));
    }
}
