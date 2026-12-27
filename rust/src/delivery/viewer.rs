//! Viewer-facing diagnostics and Quest compatibility hints.
use super::{Mode, Options, media, network, number, process, string};
use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use url::Url;

pub(super) fn quest(mode: Mode, hls: &str, verified: bool) -> Value {
    if mode == Mode::Tunnel && hls.starts_with("https://") {
        return json!({"available":true, "url":hls, "https":true, "verified":verified,
            "note":"Для Quest: HTTPS HLS (ExoPlayer не понимает rtspt://).", "reason":""});
    }
    let reason = match mode {
        Mode::Remote => "Свой сервер отдаёт rtspt:// — для Quest включите быструю ссылку (туннель).",
        Mode::Tunnel => "Публичная ссылка ещё поднимается.",
        Mode::Local => "Режим «только я» — публичной HTTPS-ссылки нет.",
    };
    json!({"available":false,"url":"","https":false,"verified":false,
        "note":"Для Quest нужна HTTPS HLS-ссылка.","reason":reason})
}

fn trusted(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    ["youtube.com", "youtu.be", "twitch.tv", "vimeo.com", "soundcloud.com", "vrcdn.live",
        "vrcdn.video", "vrcdn.cloud", "bilibili.com", "nicovideo.jp", "tiktok.com", "twitter.com", "x.com"]
        .iter().any(|name| host == *name || host.ends_with(&format!(".{name}")))
}

fn item(id: &str, ok: bool, message: impl Into<String>, fix: &str, warning: bool) -> Value {
    json!({"id":id, "ok":ok, "message":message.into(), "fix":if ok { "" } else { fix },
        "level":if warning { "warn" } else { "error" }})
}

fn codecs(result: &Value) -> Vec<Value> {
    let streams = result["streams"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = vec![];
    if let Some(video) = streams.iter().find(|s| s["codec_type"] == "video") {
        let profile = string(&video["profile"]);
        let codec = string(&video["codec_name"]);
        let ok = codec == "h264" && ["", "high", "main", "constrained baseline", "baseline"]
            .contains(&profile.to_ascii_lowercase().as_str());
        let message = if ok { format!("Видео: H.264 {profile}").trim().to_owned() }
            else { format!("Видео: {codec} {profile} — Quest такое может не играть.") };
        out.push(item("video-codec", ok, message, "Нужен H.264 профиля High или Main. В настройках кодировщика выберите H.264.", false));
        let pix = string(&video["pix_fmt"]);
        let bits = match number(&video["bits_per_raw_sample"]) {
            0 if pix.contains("10") => 10,
            0 if pix.contains("12") => 12,
            0 => 8, bits => bits,
        };
        let ok = pix == "yuv420p" && bits == 8;
        out.push(item("pix-fmt", ok, if ok { "Формат кадра yuv420p, 8 бит".into() }
            else { format!("Формат кадра {pix} ({bits} бит) — ExoPlayer на Quest его не потянет.") },
            "Нужен yuv420p, 8 бит (не 10-бит и не 4:4:4).", false));
    } else {
        out.push(item("video-codec", false, "В потоке нет видео.", "Нажмите «Показать в VRChat» и проверьте снова.", false));
    }
    if let Some(audio) = streams.iter().find(|s| s["codec_type"] == "audio") {
        let channels = match number(&audio["channels"]) { 0 => 2, n => n };
        let codec = string(&audio["codec_name"]);
        let ok = codec == "aac" && channels <= 6;
        out.push(item("audio", ok, if ok { format!("Звук: AAC, каналов {channels}") }
            else { format!("Звук: {codec}, каналов {channels} — нужен AAC не больше 5.1.") },
            "Перекодируйте звук в AAC, 2 канала (или не больше 5.1).", false));
    } else {
        out.push(item("audio", false, "В потоке нет звука.", "Включите источник звука в разделе «Что показывать».", true));
    }
    out
}

async fn probe(opts:&Options,args:&[&str],seconds:u64)->Result<Value> {
    let exe = opts.tools.ffprobe.as_deref().ok_or_else(|| anyhow!("FFprobe не найден"))?;
    let mut child = process(exe).args(["-v", "error", "-show_streams","-of","json"]).args(args)
        .stderr(Stdio::null()).spawn()?;
    let mut output = child.stdout.take().ok_or_else(|| anyhow!("Нет ответа FFprobe"))?.take(4 * 1024 * 1024);
    let mut bytes = vec![];
    let (_, status) = timeout(Duration::from_secs(seconds), async {
        tokio::try_join!(output.read_to_end(&mut bytes), child.wait())
    }).await??;
    ensure!(status.success(), "Не удалось разобрать поток");
    Ok(serde_json::from_slice(&bytes)?)
}

/// Inspect the local encoding after verifying a tunnel carried its real
/// playlist and video segment. Don't download the same segment twice.
async fn inspect(opts: &Options) -> Result<Value> {
    let address = format!("http://127.0.0.1:{}/stream/live.m3u8", opts.port);
    probe(opts,&["-rw_timeout","15000000","-protocol_whitelist","http,tcp",
        "-user_agent",super::PLAYER,&address],20).await
}

fn channel_target(playback:&str)->Result<(String,u16,String)> {
    let parsed=Url::parse(playback)?;
    let host=parsed.host_str().unwrap_or_default();
    let channel=parsed.path().strip_prefix('/').unwrap_or_default();
    let port=parsed.port().unwrap_or(0);
    ensure!(parsed.scheme()=="rtspt" && parsed.username().is_empty() && parsed.password().is_none()
        && parsed.query().is_none() && parsed.fragment().is_none() && port>0
        && network::valid_host(host) && network::valid_channel(channel)
        && playback==format!("rtspt://{host}:{port}/{channel}"),"Некорректная ссылка зрителя.");
    Ok((host.to_owned(),port,channel.to_owned()))
}

/// DESCRIBE can succeed even when a server sends no RTP or accepts only
/// publishers. Read the actual viewer path, without the publication key.
/// Run once per link check, never on a background status tick.
async fn remote_frames(opts:&Options,status:&Value,playback:&str)->Result<Value>{
    ensure!(!opts.offline && status["rtsp"]["remote"]["url"]==playback,"Нужен адрес сервера.");
    let (host,port,channel)=channel_target(playback)?;
    let bound=string(&status["network"]["bound"]);
    let bridge=if bound.is_empty(){None}else{
        Some(network::Bridge::open(host.clone(),port,bound.parse()?).await?)
    };
    let address=if let Some(listener)=&bridge {
        format!("rtsp://127.0.0.1:{}/{channel}",listener.port)
    }else{format!("rtsp://{host}:{port}/{channel}")};
    let result=probe(opts,&["-rtsp_transport","tcp","-threads","1","-timeout","6000000",
        "-analyzeduration","1500000","-probesize","2000000","-count_frames",
        "-read_intervals","%+1.25",&address],10).await?;
    let tracks=result["streams"].as_array().map(Vec::as_slice).unwrap_or_default();
    for kind in ["video","audio"] {
        let count=tracks.iter().filter(|s|s["codec_type"]==kind)
            .map(|s|number(&s["nb_read_frames"])).max().unwrap_or_default();
        ensure!(count>=2,"Сервер не передал видео со звуком.");
    }
    Ok(result)
}

pub(super) async fn check(opts: &Options, status: &Value) -> Result<Value> {
    let mut checks = vec![];
    let delivery = &status["delivery"];
    let remote = delivery["mode"] == "remote";
    let tunnel = delivery["mode"] == "tunnel";
    let public = string(&status["tunnel"]["url"]);
    let local = format!("http://127.0.0.1:{}/stream/live.m3u8", opts.port);
    let hls = if tunnel { public } else { &local };
    let quest = string(&delivery["quest"]["url"]);
    let playback = string(&status["playbackUrl"]);
    let inspect_local = if remote {
        let announced = status["rtsp"]["remote"]["live"] == true && status["linkReady"] == true;
        checks.push(item("reachable", announced,
            if announced { "Сервер подтвердил наличие эфира." } else { "Сервер не подтвердил наличие эфира." },
            "Проверьте адрес сервера и ключ публикации.",false));
        if announced {
            match remote_frames(opts,status,playback).await {
                Ok(streams)=>{
                    checks.push(item("external",true,"По ссылке зрителя получены кадры видео и звук.","",false));
                    checks.extend(codecs(&streams));
                }
                Err(_)=>checks.push(item("external",false,"Не удалось получить видео со звуком по ссылке зрителя.",
                    "Проверьте доступ на чтение RTSP по TCP с выбранного адаптера и наличие FFprobe.",false)),
            }
        }
        false
    } else if hls.is_empty() || (opts.offline && tunnel) {
        checks.push(item("reachable", false, "Нет ссылки на поток.",
            "Нажмите «Показать в VRChat» и дождитесь статуса «Готово».", false));
        false
    } else {
        let bind = if tunnel { string(&status["network"]["bound"]).parse().ok() } else { None };
        let viewer = opts.viewer(bind)?;
        match media::video(&viewer, hls, opts.latest_segment()).await {
            Ok(_) => {
                checks.push(item("reachable", true, "Плейлист и видеосегмент отдаются.", "", false));
                true
            }
            Err(error) => {
                checks.push(item("reachable", false, format!("Ссылка не открывается: {}", error.message),
                    "Проверьте, что программа запущена и показ идёт.", false));
                false
            }
        }
    };
    if inspect_local {
        match inspect(opts).await {
            Ok(streams) => checks.extend(codecs(&streams)),
            Err(_) => checks.push(item("video-codec", false, "Не удалось разобрать поток.",
                "Проверьте, что в плейлисте уже есть сегменты и установлен FFprobe.", false)),
        }
    }
    let https = quest.starts_with("https://");
    checks.push(item("https", https,
        if https { "Ссылка HTTPS — Quest её примет." } else { "Ссылка без HTTPS — Quest обычно не играет такое." },
        "Для Quest нужна публичная ссылка (быстрая ссылка или свой сервер с HTTPS).", true));
    let quest_ok = https && quest.ends_with(".m3u8");
    checks.push(item("quest-hls", quest_ok, if quest_ok { "Есть HTTPS HLS-ссылка для Quest." }
        else if playback.starts_with("rtsp") { "Основная ссылка RTSP — Quest (ExoPlayer) её не понимает, HLS-ссылки для Quest сейчас нет." }
        else { "Отдельной HLS-ссылки для Quest нет." }, "Включите быструю ссылку (туннель).", true));
    let link = Url::parse(if quest.is_empty() { playback } else { quest }).ok();
    let host = link.as_ref().and_then(Url::host_str).unwrap_or("—");
    let known = trusted(host);
    checks.push(item("allowlist", known, if known { format!("Домен {host} в списке доверенных VRChat.") }
        else { format!("Домен {host} не в списке доверенных ссылок VRChat.") },
        "В VRChat включите «Allow Untrusted URLs» (Настройки → Безопасность) — у зрителей тоже.", true));
    let ok = checks.iter().all(|c| c["ok"] == true || c["level"] != "error");
    Ok(json!({"ok":ok,"checks":checks,"url":if remote { playback } else { hls },
        "scope":if remote || tunnel { "public" } else { "local" },"checkedAt":super::now_ms()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_public_playback_target_can_be_checked(){
        assert!(channel_target("rtspt://server.invalid:8554/channel_1").is_ok());
        for invalid in ["rtsp://publisher@example.invalid:8554/live","rtspt://user:p@example.invalid:8554/live",
            "rtspt://example.invalid:8554/live?a=1","rtspt://example.invalid:8554/l%2Fve",
            "rtspt://example.invalid:8554/../../live","rtspt://example.invalid:8554/live#suffix"]{
            assert!(channel_target(invalid).is_err());
        }
    }

    #[test]
    fn quest_requires_https_and_a_compatible_encoding() {
        let mut sample = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","profile":"Main","pix_fmt":"yuv420p"},
            {"codec_type":"audio","codec_name":"aac","channels":2}
        ]});
        assert!(codecs(&sample).iter().all(|i| i["ok"] == true));
        sample["streams"][0]["pix_fmt"] = "yuv420p10le".into();
        assert_eq!(codecs(&sample)[1]["ok"], false);
        sample["streams"][1]["channels"] = 8.into();
        assert_eq!(codecs(&sample)[2]["ok"], false);
        assert!(trusted("sub.vrcdn.live"));
        assert!(!trusted("notvrcdn.live"));
        assert_eq!(quest(Mode::Remote, "https://example.invalid/live.m3u8", true)["available"], false);
        assert_eq!(quest(Mode::Tunnel, "https://example.invalid/live.m3u8", false)["verified"], false);
    }
}
