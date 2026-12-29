//! Bounded encoder pipes. Opening a new producer is independent of the current
//! one. The actor commits a source switch only after the new IDR has arrived.

use std::{collections::VecDeque, path::Path, process::Stdio, sync::Arc, time::{Duration,Instant}};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde_json::Value;
use tokio::{io::{AsyncRead, AsyncReadExt,AsyncWriteExt}, sync::mpsc, task::JoinHandle,time::timeout};

use super::{
    control::Control,
    ffmpeg::{self, Features, Tools},
    profile::{Encoder, Profile, number},
    screen::{self, Audio, Visibility},
    transport::{AUDIO_TICKS, Frame, Mux, Parser},
};

#[derive(Clone)]
pub(super) enum Source {
    Queue { id: String, media: Value, position: f64 },
    Screen(Value),
}

impl Source {
    pub fn from_media(id: String, media: Value, position: f64) -> Result<Self> {
        ensure!(!id.is_empty(), "Не задан элемент очереди.");
        ensure!(ffmpeg::media_source(&media).is_some(), "Не задан источник видео.");
        ensure!(position.is_finite(), "Некорректная позиция.");
        let mut source = Self::Queue { id, media, position: 0.0 };
        source.seek(position);
        Ok(source)
    }

    pub fn id(&self) -> &str {
        match self { Self::Queue { id, .. } => id, Self::Screen(_) => "" }
    }

    pub fn kind(&self) -> &'static str {
        match self { Self::Queue { .. } => "queue", Self::Screen(_) => "screen" }
    }

    pub fn capture(&self) -> Option<&Value> {
        match self { Self::Screen(selected) => Some(selected), _ => None }
    }

    pub fn local_clip(&self) -> bool {
        let Self::Queue{media,..}=self else {return false;};
        if media["live"]==true {return false;}
        let mut found=false;
        for key in ["combinedUrl","videoUrl","audioUrl"] {
            if let Some(path)=media[key].as_str().filter(|v|!v.is_empty()) {
                if path.starts_with("//") || path.starts_with(r"\\")
                    || !std::path::Path::new(path).is_absolute() {return false;}
                found=true;
            }
        }
        found
    }

    pub fn replace_tracks(&mut self, target: &str, selection: &Value) -> bool {
        let Self::Queue { id,media,.. } = self else { return false; };
        if id.as_str() != target || ffmpeg::tracks(media) == *selection { return false; }
        for key in ["audioTrack","subtitle","subStyle"] {
            media[key] = selection[key].clone();
        }
        true
    }

    pub fn duration(&self) -> Option<f64> {
        match self {
            Self::Queue { media, .. } if media["live"] != true => {
                let value = number(&media["duration"], 0.);
                (value > 0.).then_some(value)
            }
            _ => None,
        }
    }

    pub fn position(&self) -> f64 {
        match self { Self::Queue { position, .. } => *position, Self::Screen(_) => 0. }
    }

    pub fn seek(&mut self, value: f64) {
        let limit = self.duration().map_or(f64::MAX, |v| (v - 0.05).max(0.));
        if let Self::Queue { position, media, .. } = self {
            *position = if media["live"] == true { 0. } else { value.clamp(0., limit) };
        }
    }
}

#[derive(Clone)]
pub(super) struct Setup {
    pub planned_cut:bool,
    pub pacing: ffmpeg::Pacing,
    pub library:Option<crate::library::Library>,
    pub tools: Tools,
    pub settings: Value,
    pub profile: Profile,
    pub features: Features,
    pub audio: Audio,
    pub concurrent_gpu: bool,
}

pub(super) enum Message {
    First(Frame, Option<Control>, Visibility, Encoder, Option<Box<Value>>, Instant),
    Unit {frame:Frame, due:i64},
    #[cfg(windows)]
    ReplaceCapture,
    #[cfg(windows)]
    WindowClock(Arc<screen::WindowClock>),
    End,
    Error(String, bool),
}

#[derive(Clone,Copy)]
pub(super) struct Handoff {
    pub target:i64,
    pub attempt:u8,
    #[cfg(test)]
    pub release:Option<Instant>,
}

pub(super) struct Producer {
    pub source: Source,
    pub profile: Profile,
    pub requested_encoder: Encoder,
    pub receiver: mpsc::Receiver<Message>,
    pub opened: Instant,
    pub poster_deadline: Option<Instant>,
    pub control: Option<Control>,
    pub visibility: Visibility,
    pub published: bool,
    pub handoff: Option<Handoff>,
    // A gain/mute change can leave pre-change samples in the bounded pipe.
    // Do not use any of them to complete a later video-only switch.
    pub audio_unchanged: bool,
    #[cfg(windows)]
    pub window_clock:Option<Arc<screen::WindowClock>>,
    #[cfg(windows)]
    pub first_input_pts:i64,
    pub tempo: f64,
    pub delta: i64,
    task: JoinHandle<()>,
}

impl Producer {
    pub fn open(setup: Setup, source: Source) -> Self {
        // Roughly 200 ms of audio + video. Full pipes naturally throttle local
        // files without a second realtime clock or an unbounded Vec of frames.
        let (sender, receiver) = mpsc::channel(20);
        let profile = setup.profile;
        let tempo = super::profile::speed(&setup.settings);
        let copy = source.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = process(setup, copy, &sender).await {
                let _ = sender.send(Message::Error(error.to_string(), false)).await;
            }
        });
        Self { source, profile, requested_encoder:profile.encoder, receiver, opened: Instant::now(), poster_deadline:None, control: None,
            visibility: Visibility::Visible, published: false, handoff: None, audio_unchanged:true,
            #[cfg(windows)]
            window_clock:None,
            #[cfg(windows)]
            first_input_pts:0,
            tempo, delta: 0, task }
    }
}

impl Drop for Producer {
    fn drop(&mut self) { self.task.abort(); }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Absent { Video, Audio }

impl Absent {
    fn field(self)->&'static str {
        match self { Self::Video=>"hasVideo",Self::Audio=>"hasAudio" }
    }

    fn retry_source(source:&Source)->bool {
        let Source::Queue{media,..}=source else{return false;};
        // A direct live manifest is deliberately not opened at queue time.
        // Never reinterpret a requested audio track or a failed split URL.
        media["live"]==true && media["combinedUrl"].is_string()
            && media["videoUrl"].is_null() && media["audioUrl"].is_null()
            && media["hasVideo"]==true && media["hasAudio"]==true
            && number(&media["audioTrack"],0.)==0. && media["subtitle"]["kind"].is_null()
    }
}

pub(super) const REJECTED:&str="Сервер отклонил ссылку на поток. Попробуйте открыть ролик заново.";
pub(super) const UNREACHABLE:&str="Сервер видео не ответил при подключении. Проверьте соединение.";
pub(super) const AUTH_REQUIRED:&str="Источник требует входа в аккаунт.";
pub(super) const RATE_LIMITED:&str="Источник временно ограничил число запросов.";

/// Drain all stderr but retain only diagnostic classes. File paths, auth
/// headers, usernames and expiring media URLs must not escape this boundary.
async fn classify(mut stderr: impl AsyncRead + Unpin) -> (String, bool, Option<Absent>,bool) {
    let mut gpu = false;
    let mut stale=false;
    let mut unreachable=false;
    let mut auth=false;
    let mut limited=false;
    let mut missing=None;
    let mut empty_map=false;
    let mut reason = "FFmpeg не смог открыть или обработать источник.";
    let mut buffer = [0; 4096];
    let mut kept=0;
    while let Ok(n) = stderr.read(&mut buffer[kept..]).await {
        if n == 0 { break; }
        let len=kept+n;
        let line = String::from_utf8_lossy(&buffer[..len]).to_ascii_lowercase();
        // A diagnostic may straddle two pipe reads. Keep only a bounded
        // suffix for the next match, even for an unterminated log line.
        kept=len.min(96);
        buffer.copy_within(len-kept..len,0);
        stale|=["403 forbidden","http error 403","server returned 403",
            "410 gone","http error 410","server returned 410"].iter().any(|key|line.contains(key));
        auth|=["401 unauthorized","http error 401","server returned 401"].iter().any(|key|line.contains(key));
        limited|=["429 too many requests","http error 429","server returned 429"].iter().any(|key|line.contains(key));
        // FFmpeg with Windows Schannel reports a read timeout as -138
        // (MinGW ETIMEDOUT). This is separate from signed URL expiry.
        unreachable|=["timed out","failed to read handshake response","error number -138 occurred",
            "connection reset by peer","connection refused"].iter().any(|key|line.contains(key));
        if line.contains("stream map '0:v:0' matches no streams.") {missing=Some(Absent::Video);}
        if line.contains("stream map '0:a:0' matches no streams.") {missing=Some(Absent::Audio);}
        // Recent FFmpeg prints the unconsumed suffix of the map (empty)
        // here, followed by the full argument in its option parser error.
        empty_map|=line.contains("stream map '' matches no streams.");
        if empty_map {
            if line.contains("failed to set value '0:v:0' for option 'map':") {missing=Some(Absent::Video);}
            if line.contains("failed to set value '0:a:0' for option 'map':") {missing=Some(Absent::Audio);}
        }
        if ["nvenc", "h264_amf", "h264_qsv", "cuda_error", "cannot load nvcuda", "device lost",
            "device creation failed", "failed to initialise vaapi", "no capable devices", "ddagrab",
            "desktop duplication", "d3d11va"].iter().any(|key| line.contains(key))
        {
            gpu = true;
            reason = "Видеокарта не запустила кодировщик.";
        } else if line.contains("no such file") {
            reason = "Не найден файл или компонент захвата.";
        } else if line.contains("matches no streams") {
            reason = "Выбранная дорожка недоступна.";
        } else if line.contains("no such filter") {
            reason = "В этой сборке FFmpeg отсутствует нужный фильтр.";
        }
    }
    if unreachable && !gpu {reason=UNREACHABLE;}
    if stale && !gpu {reason=REJECTED;}
    if limited {reason=RATE_LIMITED;}
    if auth {reason=AUTH_REQUIRED;}
    (reason.to_owned(),gpu,missing,(stale || unreachable) && !limited && !auth)
}

enum Run { Done, ParallelRejected, Missing(Absent), InputUnavailable(String) }

fn refreshed_media(previous:&Value,mut fresh:Value)->Value {
    for key in ["audioTrack","subtitle","subStyle"] {
        fresh[key]=previous[key].clone();
    }
    if fresh["duration"].is_null() {fresh["duration"]=previous["duration"].clone();}
    fresh
}

async fn process(mut setup: Setup, mut source: Source, sender: &mpsc::Sender<Message>) -> Result<()> {
    if let Source::Screen(selected)=&source {
        screen::apply_selection(&mut setup.settings,selected);
    }
    let mut changed=false;
    if setup.planned_cut && let Some(library)=&setup.library
        && let Source::Queue{id,media,..}=&mut source
        && let Some(new)=library.reselect_for_edit(id,media).await {
        *media=refreshed_media(media,new);
        changed=true;
    }
    let mut renewed=false;
    while !sender.is_closed() {
        match encode(&setup,&source,sender,renewed || changed).await? {
            Run::Done=>break,
            Run::ParallelRejected=>{
                // A working GPU may only have room for one encoder. Prepare
                // this replacement in software before the scheduled cut.
                setup.profile.encoder=Encoder::Cpu;
                setup.concurrent_gpu=false;
            }
            Run::Missing(track)=>{
                // Disable exactly one missing map for this open only. A
                // later restart can pick up a newly added live track.
                let Source::Queue{media,..}=&mut source else{unreachable!()};
                media[track.field()]=Value::Bool(false);
            }
            Run::InputUnavailable(reason)=>{
                // Refresh a temporary rendition once, inside this producer.
                // The old publisher stays on air. Replacing/stopping this
                // producer also cancels the lookup and any resulting FFmpeg.
                let Source::Queue{id,media,..}=&mut source else{anyhow::bail!(reason)};
                let Some(library)=&setup.library else{anyhow::bail!(reason)};
                let retry=library.retry_failed_resolution(id,media);
                ensure!(retry && !renewed && !sender.is_closed(),"{reason}");
                let next=timeout(Duration::from_secs(12),library.resolve(id)).await
                    .context("Не удалось вовремя обновить ссылку на ролик.")??;
                if ["combinedUrl","videoUrl","audioUrl","headers","audioHeaders"].iter().all(|key|next[*key]==media[*key]) {
                    library.invalidate_failed_resolution(id,&next);
                    anyhow::bail!(reason);
                }
                *media=refreshed_media(media,next);
                renewed=true;
            }
        }
    }
    Ok(())
}

async fn encode(setup:&Setup, source:&Source, sender:&mpsc::Sender<Message>,renewed:bool) -> Result<Run> {
    let profile=setup.profile;
    let features=setup.features;
    let tools=&setup.tools;
    let settings=&setup.settings;
    let (mut child, control, _guards, visibility, audio_overlap) = match source {
        Source::Screen(_) => {
            let (child, guards, visibility) = screen::spawn(tools, settings, profile, features, &setup.audio).await?;
            (child, None, Some(guards), visibility, false)
        }
        Source::Queue { media, position, .. } => {
            let control = if features.zmq { Control::allocate().await.ok() } else { None };
            let plan = ffmpeg::queue_plan(settings, media, profile, *position, features, control,setup.pacing)?;
            let child = tools.ffmpeg().args(plan.args).spawn().context("FFmpeg не запустился.")?;
            (child, control, None, Visibility::Visible, plan.audio_overlap)
        }
    };
    let stdout = child.stdout.take().context("FFmpeg не открыл выход.")?;
    #[cfg(windows)]
    let _guards={
        let mut guards=_guards;
        if let Some(g)=guards.as_mut(){g.watch_window(sender);}
        guards
    };
    let stderr = child.stderr.take().context("FFmpeg не открыл диагностику.")?;
    let diagnostic = tokio::spawn(classify(stderr));
    // Bound the attempt only if we can immediately switch to an independent
    // rendition or a known local file. Keep normal read timeouts after the
    // first keyframe. A Windows pipe reader may outlive this future, so the
    // deadline and first IDR must claim the same gate before either wins.
    let gate=match source {
        Source::Queue{media,..} if setup.library.is_some()
            && (media["combinedFallback"].is_object() || media["higherQuality"]==true)
            =>Some(Arc::new(AtomicBool::new(false))),
        _=>None,
    };
    let pipe=EncoderPipe { parser:Parser::default(),control,visibility,first:None,encoder:profile.encoder,
        startup_gate:gate.clone(),
        replacement:match source {
            Source::Queue{media,..} if renewed=>Some(Box::new(media.clone())),
            _=>None,
        },
        #[cfg(all(feature="qa",not(test)))]
        startup:(source.capture().is_some() && std::env::var("VRCAST_QA_LIVE_SOURCES").as_deref()==Ok("1"))
            .then_some((0,None,None)),
        audio_overlap,previous_audio:None };
    let mut pump=std::pin::pin!(pipe.pump(stdout,sender));
    let result=if let Some(gate)=gate {
        let budget=if setup.planned_cut {2}else{4};
        match timeout(Duration::from_secs(budget),&mut pump).await {
            Ok(result)=>result,
            Err(_) if !gate.swap(true,Ordering::AcqRel)=>{
                diagnostic.abort();
                // The kill-on-drop child cannot publish any more packets.
                return Ok(Run::InputUnavailable(UNREACHABLE.into()));
            }
            Err(_)=>pump.await,
        }
    }else{pump.await};
    let started=match result {
        Err(e) if e.is::<MissingHeaders>()=>{
            let _=sender.send(Message::Error(e.to_string(),profile.encoder!=Encoder::Cpu)).await;
            return Ok(Run::Done);
        }
        other=>other?,
    };
    let status = child.wait().await?;
    if status.success() && started {
        let _ = sender.send(Message::End).await;
    } else {
        let (reason, gpu, missing, retry) = diagnostic.await?;
        if !started && !gpu && retry && setup.library.is_some() && matches!(source,Source::Queue{..}) {
            return Ok(Run::InputUnavailable(reason));
        }
        if !started && !gpu && let Some(track)=missing && Absent::retry_source(source) {
            return Ok(Run::Missing(track));
        }
        if !started && gpu && profile.encoder!=Encoder::Cpu && setup.concurrent_gpu && !sender.is_closed() {
            return Ok(Run::ParallelRejected);
        }
        let _ = sender.send(Message::Error(reason, gpu && profile.encoder != Encoder::Cpu)).await;
    }
    Ok(Run::Done)
}

#[derive(Debug)]
struct MissingHeaders;

impl std::fmt::Display for MissingHeaders {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("Кодировщик не передал нужные заголовки H.264 перед ключевым кадром.")
    }
}
impl std::error::Error for MissingHeaders {}

pub(super) struct EncoderPipe {
    startup_gate: Option<Arc<AtomicBool>>,
    #[cfg(all(feature="qa",not(test)))]
    startup:Option<(usize,Option<i64>,Option<i64>)>,
    parser: Parser,
    control: Option<Control>,
    visibility: Visibility,
    encoder: Encoder,
    replacement:Option<Box<Value>>,
    first: Option<i64>,
    audio_overlap: bool,
    previous_audio: Option<Frame>,
}

impl EncoderPipe {
    fn message(&mut self, frame:Frame) -> Option<Message> {
        // The shifted encoder supplies one real unit before the first IDR.
        // Only retain one PES. Its original PTS is needed by Mux::emit to
        // rebase the in-band clock. Scheduling uses the *current* slot.
        let due=frame.pts;
        // Only the disposable GPUI pipeline inspects raw input ordering.
        // No frame data, source names or device identifiers are recorded.
        #[cfg(all(feature="qa",not(test)))]
        if let Some((count,start,last))=self.startup.as_mut() {
            if self.first.is_none() && !frame.video {
                *count+=1;
                start.get_or_insert(due);
                *last=Some(due);
            } else if let Some(idr)=self.first && !frame.video && due>=idr {
                println!("LIVE_ENCODER before_idr={} first={start:?} last={last:?} idr={idr} audio={due} gap_ms={:.1}",
                    *count,(due-idr) as f64/90.);
                self.startup=None;
            }
        }
        let frame=if self.audio_overlap && !frame.video {
            let previous=self.previous_audio.replace(frame)?;
            let step=due-previous.pts;
            #[cfg(test)]
            if step!=AUDIO_TICKS {
                println!("AAC_INTERVAL prev={} due={due} step={step}",previous.pts);
            }
            // FFmpeg can quantize a sample timestamp one tick either
            // side of the ideal 90 kHz slot. Keep adjacent audio on the
            // same nearest-slot rule as the continuous output clock.
            if step.abs_diff(AUDIO_TICKS)>=AUDIO_TICKS as u64/2 {return None;}
            previous
        }else{frame};
        if let Some(first)=self.first {
            return (due>=first).then_some(Message::Unit{frame,due});
        }
        if !frame.key { return None; }
        if self.startup_gate.as_ref().is_some_and(|gate|gate.swap(true,Ordering::AcqRel)) {return None;}
        self.first=Some(frame.pts);
        Some(Message::First(frame,self.control,self.visibility,self.encoder,self.replacement.take(),Instant::now()))
    }

    #[cfg(test)]
    pub(super) fn collect_audio(frames:Vec<Frame>,audio_overlap:bool)->Vec<(i64,Frame)> {
        let mut pipe=Self{parser:Parser::default(),control:None,visibility:Visibility::Visible,startup_gate:None,
            encoder:Encoder::Cpu,first:None,audio_overlap,previous_audio:None,replacement:None};
        frames.into_iter().filter_map(|unit|match pipe.message(unit)?{
            Message::Unit{frame,due} if !frame.video=>Some((due,frame)),_=>None,
        }).collect()
    }

    fn units(&mut self, data:&[u8]) -> Result<Vec<Frame>> {
        let mut units=if data.is_empty(){self.parser.end()?}else{self.parser.read(data)?};
        // A transport random-access bit alone does not make the picture
        // independently decodable. Reject it before committing a handoff.
        for unit in &mut units {
            if !unit.validate_key(){return Err(MissingHeaders.into());}
        }
        Ok(units)
    }

    #[cfg(not(windows))]
    async fn pump(mut self, mut stdout:tokio::process::ChildStdout, sender:&mpsc::Sender<Message>) -> Result<bool> {
        let mut data=vec![0;64*1024];
        loop {
            let n=stdout.read(&mut data).await?;
            for frame in self.units(&data[..n])? {
                if let Some(message)=self.message(frame) && sender.send(message).await.is_err() {
                    return Ok(false);
                }
            }
            if n==0 { return Ok(self.first.is_some()); }
        }
    }

    #[cfg(windows)]
    async fn pump(mut self, stdout:tokio::process::ChildStdout, sender:&mpsc::Sender<Message>) -> Result<bool> {
        use std::io::{ErrorKind,Read};
        use tokio::sync::mpsc::error::TrySendError;
        // Windows child stdio uses a synchronous anonymous pipe. One reader
        // for its lifetime avoids dispatching every small read through a
        // separate blocking job and copying it back to a runtime worker.
        // The parent owns the kill-on-drop child. Cancellation releases both
        // a blocked ReadFile (EOF) and a blocked send (receiver dropped).
        let mut input=std::fs::File::from(stdout.into_owned_handle()?);
        let sender=sender.clone();
        tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut data=vec![0;64*1024];
            loop {
                let n=match input.read(&mut data) {
                    Ok(n)=>n,
                    Err(error) if error.kind()==ErrorKind::Interrupted=>continue,
                    Err(error) if error.kind()==ErrorKind::BrokenPipe=>0,
                    Err(error)=>return Err(error.into()),
                };
                for frame in self.units(&data[..n])? {
                    let Some(message)=self.message(frame) else { continue; };
                    match sender.try_send(message) {
                        Ok(())=>{},
                        Err(TrySendError::Closed(_))=>return Ok(false),
                        Err(TrySendError::Full(message))=>{
                            if sender.blocking_send(message).is_err() { return Ok(false); }
                        }
                    }
                }
                if n==0 { return Ok(self.first.is_some()); }
            }
        }).await?
    }
}

pub(super) const LOOP_TICKS: i64 = 144_000;

#[derive(Clone)]
pub(super) struct Still {
    frames: Arc<Vec<(i64, Frame)>>,
    pub profile: Profile,
    transport_kbps: u32,
}

impl Still {
    pub async fn build(tools: &Tools, p: Profile, features: Features, image: &[u8]) -> Result<Self> {
        let mut args = ffmpeg::base();
        ffmpeg::push(&mut args, &["-framerate", &p.fps.to_string(), "-f", "image2pipe", "-i", "pipe:0"]);
        Self::encode(tools,p,features,args,("",None),Some(image),ffmpeg::Video::Standby,None).await
    }

    async fn encode(
        tools: &Tools, p: Profile, features: Features, args: Vec<String>, filter: (&str,Option<u64>), input: Option<&[u8]>,
        kind:ffmpeg::Video, mut early: Option<Box<dyn FnOnce(Frame)+Send>>,
    ) -> Result<Self> {
        let mut cmd = tools.ffmpeg();
        cmd.args(ffmpeg::still(args,p,features,filter.0,filter.1,kind)).stderr(Stdio::null());
        if input.is_some() { cmd.stdin(Stdio::piped()); }
        let mut child=cmd.spawn().context("Не удалось запустить FFmpeg.")?;
        let mut stdout=child.stdout.take().context("Нет видео для паузы.")?;
        let stdin=child.stdin.take();
        let send=async move {
            if let (Some(mut pipe),Some(data))=(stdin,input) { pipe.write_all(data).await?; }
            Ok::<_,anyhow::Error>(())
        };
        let receive=async move {
            let mut parser=Parser::default();
            let mut units=Vec::new();
            let mut buffer=vec![0;65536];
            let mut total=0;
            loop {
                let n=stdout.read(&mut buffer).await?;
                total+=n;
                ensure!(total<=8*1024*1024,"Слишком большой стоп-кадр.");
                let current=if n>0 { parser.read(&buffer[..n])? } else { parser.end()? };
                for mut frame in current {
                    if !frame.validate_key(){return Err(MissingHeaders.into());}
                    if frame.key && let Some(deliver)=early.take() { deliver(frame.clone()); }
                    units.push(frame);
                }
                if n==0 { break; }
            }
            ensure!(child.wait().await?.success(), "FFmpeg не подготовил заставку.");
            Ok::<_,anyhow::Error>(units)
        };
        let (_,units)=timeout(Duration::from_secs(8),async {tokio::try_join!(send,receive)})
            .await.context("Не удалось получить кадр за отведённое время.")??;
        // Reuse the same compressed bytes for all four independent GOPs.
        // The 1.6 second clock is still exactly 75 AAC units at 48 kHz.
        let silence = units.iter().rev().find(|f| !f.video).context("Нет звука в заставке.")?.clone();
        let gop_len = (LOOP_TICKS / 4 / p.frame_ticks()) as usize;
        let video: Vec<_> = units.into_iter().skip_while(|f|!f.key).filter(|f|f.video).take(gop_len).collect();
        ensure!(video.len() == gop_len && video[0].key, "Неполная заставка.");
        Self::from_gop(p, &video, silence)
    }

    fn from_gop(p: Profile, video: &[Frame], silence: Frame) -> Result<Self> {
        let gop_len = video.len();
        let mut frames = Vec::with_capacity(video.len()*4 + 75);
        for i in 0..gop_len*4 {
            frames.push((i as i64 * p.frame_ticks(),video[i % gop_len].clone()));
        }
        for i in 0..LOOP_TICKS / AUDIO_TICKS {
            frames.push((i*AUDIO_TICKS,silence.clone()));
        }
        frames.sort_by_key(|(pts, unit)| (*pts, !unit.video));
        ensure!(frames.first().is_some_and(|(_, f)| f.key), "Заставка без ключевого кадра.");
        let bytes = frames.iter().map(|(_,f)|f.as_ref().len() as u64).sum::<u64>();
        let transport_kbps = (bytes * 8).div_ceil(1600) as u32;
        Ok(Self { frames: Arc::new(frames), profile: p, transport_kbps })
    }

    pub fn compatible(&self, target: Profile) -> bool {
        self.profile.height == target.height && self.profile.fps == target.fps
            && (self.profile.bitrate <= target.bitrate || self.transport_kbps <= target.bitrate)
    }

    pub fn start(&self, target: i64) -> Loop {
        Loop { still: self.clone(), offset: target, index: 0 }
    }

    /// Already encoded stereo silence, available without starting FFmpeg.
    pub fn silence(&self) -> Option<Frame> {
        self.frames.iter().find(|(_, f)| !f.video).map(|(_, f)| f.clone())
    }
}

pub(super) struct Loop {
    still: Still,
    offset: i64,
    index: usize,
}

impl Loop {
    pub fn profile(&self) -> Profile { self.still.profile }

    pub fn time(&self) -> i64 {
        self.offset + self.still.frames[self.index].0
    }

    /// A live IDR can arrive between any two batches. Only spend its
    /// nearest AAC slot on silence if the same batch will also commit
    /// the corresponding poster pictures.
    pub fn take_due(&mut self, mux: &Mux, limit: i64, remaining: usize) -> Option<(i64, Frame)> {
        let time = self.time();
        if time > limit { return None; }
        if !self.still.frames[self.index].1.video
            && mux.silence_bundle(time, self.profile().frame_ticks())
                .is_some_and(|(through, count)| through > limit || count >= remaining) {
            return None;
        }
        Some((time, self.take()))
    }

    pub fn take(&mut self) -> Frame {
        let unit = self.still.frames[self.index].1.clone();
        self.index += 1;
        if self.index == self.still.frames.len() {
            self.index = 0;
            self.offset += LOOP_TICKS;
        }
        unit
    }
}

pub(super) async fn frozen(
    setup: Setup,
    source: Source,
    gop: Option<Bytes>,
    from_file: bool,
    early: impl FnOnce(Frame)+Send+'static,
) -> Result<Still> {
    let Source::Queue { media, position, .. } = source else { anyhow::bail!("Нет кадра очереди."); };
    let mut args = ffmpeg::base();
    ffmpeg::push(&mut args,&["-threads","1"]);
    let mut filter = String::new();
    let mut bitmap = None;
    let input = if media["hasVideo"] == false {
        ffmpeg::push(&mut args,&["-f","lavfi","-i","color=c=0x080611:s=32x18"]);
        None
    } else if from_file || gop.is_none() {
        let path = ffmpeg::source(&media,"videoUrl")
            .or_else(||ffmpeg::source(&media,"combinedUrl")).context("Нет видео для паузы.")?;
        if Path::new(&path).is_absolute() {
            ffmpeg::push(&mut args,&["-protocol_whitelist","file,pipe"]);
        }
        ffmpeg::input(&mut args,&media,&path,position,false)?;
        (filter,bitmap) = ffmpeg::preview_subtitles(&media,&path,position);
        None
    } else {
        let bytes = gop.context("Стоп-кадр ещё не получен.")?;
        let mut parser = Parser::default();
        let frames = parser.read(&bytes)?.into_iter().chain(parser.end()?).filter(|f| f.video).count();
        ensure!(frames > 0, "Нет кадра для паузы.");
        ffmpeg::push(&mut args,&["-f", "mpegts", "-i", "pipe:0"]);
        filter = format!("trim=start_frame={}:end_frame={frames},", frames - 1);
        Some(bytes)
    };
    Still::encode(&setup.tools,setup.profile,setup.features,args,(&filter,bitmap),input.as_deref(),ffmpeg::Video::Pause,Some(Box::new(early))).await
}

#[derive(Default)]
pub(super) struct Failures(VecDeque<Instant>);

impl Failures {
    pub fn capture_retry(&mut self) -> Option<Duration> {
        // A camera or window may recover immediately. Give the first
        // replacement a chance on the next health tick and back off if
        // it keeps failing. Same retry ceiling and total three-second wait.
        if !self.retry() { return None; }
        Some(Duration::from_millis([100,700,2200][self.0.len()-1]))
    }

    pub fn retry(&mut self) -> bool {
        while self.0.front().is_some_and(|t| t.elapsed().as_secs() >= 60) { self.0.pop_front(); }
        if self.0.len() >= 3 { return false; }
        self.0.push_back(Instant::now());
        true
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use super::*;

    #[test]
    fn every_standby_batch_leaves_room_for_real_audio_even_across_loop_wraps() {
        for fps in [30, 60] {
            let p = Profile { fps, height: 720, bitrate: 2500, encoder: Encoder::Cpu,
                remote: false, light: false };
            let period = p.frame_ticks();
            let silence = Frame::emitted_audio(0, Bytes::new());
            let mut video = vec![silence.clone(); (LOOP_TICKS / 4 / period) as usize];
            for frame in &mut video { frame.video = true; }
            video[0].key = true;
            let poster = Still::from_gop(p, &video, silence).unwrap();
            for phase in [-959, -1, 0, 1, 959, 960] {
                let mut mux = Mux::default();
                mux.audio = Some(phase - AUDIO_TICKS);
                let mut playback = poster.start(0);
                for wake in 0..120 {
                    let start = playback.time();
                    // Resolve normal wakeups and the eight-unit cap when late.
                    let limit = start + 3600 + if wake % 9 == 0 { 9000 } else { 0 };
                    for i in 0..8 {
                        let Some((at, unit)) = playback.take_due(&mux, limit, 8 - i) else { break; };
                        assert!(at <= limit);
                        let pts = if unit.video {
                            assert_eq!(at, mux.video.map_or(0, |v| v + period));
                            at
                        } else {
                            let slot = mux.audio_slot(at).unwrap();
                            assert_eq!(slot, mux.audio.unwrap() + AUDIO_TICKS);
                            slot
                        };
                        mux.emit(unit, pts);
                    }
                    assert!(playback.time() > start, "standby timer cannot spin");
                    let cut = mux.next(period);
                    let first = mux.audio_slot(cut).unwrap_or_else(|| {
                        panic!("standby consumed live onset at {cut}, audio={:?} fps={fps} phase={phase} wake={wake}", mux.audio)
                    });
                    assert!(first.abs_diff(cut) <= (AUDIO_TICKS / 2) as u64);
                }
                assert!(playback.time() > 2 * LOOP_TICKS);
            }
        }
    }

    #[tokio::test]
    async fn stale_rendition_errors_are_bounded_and_do_not_echo_the_signed_url() {
        let mut bytes=vec![b' ';4081];
        bytes.extend_from_slice(b"Server returned 403 Forbidden for https://example.invalid/?test=value");
        let (reason,gpu,missing,expired)=classify(bytes.as_slice()).await;
        assert!(expired && !gpu && missing.is_none() && !reason.contains("example.invalid"));
        assert!(classify(&b"HTTP error 410 Gone"[..]).await.3);
        for error in ["Failed to read handshake response","Error opening input: Error number -138 occurred",
            "Connection timed out","Connection reset by peer"] {
            let (reason,gpu,missing,retry)=classify(error.as_bytes()).await;
            assert!(retry && !gpu && missing.is_none() && reason.contains("не ответил"));
        }
        for error in ["401 Unauthorized","HTTP error 429","503 Service Unavailable","no such file",
            "Server returned 401\nConnection timed out","HTTP error 403\nHTTP error 429"] {
            assert!(!classify(error.as_bytes()).await.3);
        }
    }

    #[tokio::test]
    async fn absent_track_retry_requires_an_exact_unpublished_live_map() {
        let mut bytes=vec![b' ';4080];
        bytes.extend_from_slice(b"Stream map '0:V:0' matches no streams.\n");
        assert_eq!(classify(bytes.as_slice()).await.2,Some(Absent::Video));
        assert_eq!(classify(&b"Stream map '0:a:0' matches no streams.\n"[..]).await.2,Some(Absent::Audio));
        assert_eq!(classify(&b"Stream map '0:a:1' matches no streams.\n"[..]).await.2,None);
        assert_eq!(classify(&b"401 unauthorized\n"[..]).await.2,None);
        let empty="Stream map '' matches no streams.\nTo ignore this, add a trailing '?' to the map.\n";
        assert_eq!(classify(empty.as_bytes()).await.2,None);
        for (spec,track) in [("0:V:0",Some(Absent::Video)),("0:a:0",Some(Absent::Audio)),("0:a:1",None)] {
            let detail=format!("Failed to set value '{spec}' for option 'map': Invalid argument\n");
            assert_eq!(classify(detail.as_bytes()).await.2,None);
            assert_eq!(classify(format!("{empty}{detail}").as_bytes()).await.2,track);
        }
        let original=json!({"combinedUrl":"https://example.test/stream.m3u8","live":true,
            "hasAudio":true,"hasVideo":true});
        let check=|media|Absent::retry_source(&Source::from_media("hls".into(),media,0.).unwrap());
        assert!(check(original.clone()));
        for (field,change) in [("hasVideo",json!(false)),("hasAudio",json!(false)),("live",json!(false)),
            ("audioTrack",json!(1)),("audioUrl",json!("https://example.test/audio.aac"))] {
            let mut media=original.clone();
            media[field]=change;
            assert!(!check(media));
        }
    }

    #[test]
    fn adjacent_aac_keeps_its_payload_across_timestamp_rounding_but_not_real_gaps(){
        let mut pipe=EncoderPipe{parser:Parser::default(),control:None,visibility:Visibility::Visible,startup_gate:None,
            encoder:Encoder::Cpu,first:Some(AUDIO_TICKS),audio_overlap:true,previous_audio:None,replacement:None};
        let audio=|pts|Frame::emitted_audio(pts,Bytes::new());
        assert!(pipe.message(audio(0)).is_none());
        for (prev,now) in [(0,AUDIO_TICKS),(AUDIO_TICKS,AUDIO_TICKS*2+2),
            (AUDIO_TICKS*2+2,AUDIO_TICKS*3)] {
            let Some(Message::Unit{frame,due})=pipe.message(audio(now)) else{panic!("adjacent unit dropped");};
            assert_eq!((frame.pts,due),(prev,now));
        }
        assert!(pipe.message(audio(AUDIO_TICKS*5)).is_none());
        let Some(Message::Unit{frame,due})=pipe.message(audio(AUDIO_TICKS*6)) else{panic!("lost next packet");};
        assert_eq!((frame.pts,due),(AUDIO_TICKS*5,AUDIO_TICKS*6));
    }

    #[test]
    fn late_track_resolution_only_changes_matching_track_settings() {
        let media = json!({"combinedUrl":"original","duration":8,"audioTrack":1});
        let mut next = Source::from_media("id".into(),media,3.8).unwrap();
        let choice = ffmpeg::tracks(&json!({"combinedUrl":"other","duration":1,"subtitle":{"kind":"embedded","index":2}}));
        assert!(!next.replace_tracks("other",&choice));
        assert!(next.replace_tracks("id",&choice));
        assert!(!next.replace_tracks("id",&choice));
        let Source::Queue{media,position,..} = next else { panic!() };
        assert_eq!(media["combinedUrl"],"original");
        assert_eq!(media["duration"],8);
        assert_eq!(media["audioTrack"],0);
        assert_eq!(media["subtitle"]["index"],2);
        assert_eq!(position,3.8);
    }

    #[test]
    fn retries_are_bounded_and_live_sources_cannot_be_seeked() {
        let mut capture = Failures::default();
        for ms in [100,700,2200] {
            assert_eq!(capture.capture_retry(),Some(Duration::from_millis(ms)));
        }
        assert!(capture.capture_retry().is_none());
        let mut retries = Failures::default();
        for _ in 0..3 { assert!(retries.retry()); }
        assert!(!retries.retry());
        let mut live = Source::from_media("id".into(), json!({"live":true,"combinedUrl":"https://example.test/stream.m3u8"}), 30.).unwrap();
        live.seek(500.);
        assert_eq!(live.position(), 0.);
        assert!(live.duration().is_none());
        assert_eq!(LOOP_TICKS * 5, super::super::transport::TICKS * 8);
        assert_eq!(LOOP_TICKS % AUDIO_TICKS, 0);
    }
}
