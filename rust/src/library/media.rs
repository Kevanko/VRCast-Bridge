//! Bounded, cancellable media inspection and thumbnail extraction.

use super::config::{number, truncate};
use super::cache::{FileStamp, State};
use super::Shared;
use super::queue::{media_file, safe_id, valid_style, web_url};
use super::storage::{Layout, id};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

pub(super) async fn output(
    command: &mut Command,
    seconds: u64,
    max_bytes: u64,
    failure: &'static str,
) -> Result<Vec<u8>> {
    bounded_output(command, seconds, max_bytes, failure, false).await
}

pub(super) async fn extractor_output(
    command: &mut Command, seconds: u64, max_bytes: u64, failure: &'static str,
) -> Result<Vec<u8>> {
    bounded_output(command, seconds, max_bytes, failure, true).await
}

async fn bounded_output(
    command: &mut Command, seconds: u64, max_bytes: u64, failure: &'static str, extractor: bool,
) -> Result<Vec<u8>> {
    let stderr = if extractor { Stdio::piped() } else { Stdio::null() };
    let mut child = command.stdout(Stdio::piped()).stderr(stderr).spawn().context(failure)?;
    timeout(Duration::from_secs(seconds), async move {
        let mut stdout = child.stdout.take().context(failure)?.take(max_bytes + 1);
        let read = async move {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= max_bytes, "Ответ компонента слишком велик.");
            Ok(bytes)
        };
        let (bytes, issue) = if let Some(stderr) = child.stderr.take() {
            tokio::try_join!(read, extractor_issue(stderr))?
        } else {
            (read.await?, None)
        };
        if !child.wait().await?.success() {
            if let Some(issue) = issue { return Err(issue.into()); }
            bail!("{failure}");
        }
        Ok(bytes)
    }).await.context("Истекло время ожидания компонента.")?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ExtractorIssue {
    FormatUnavailable,
    JavaScriptChallenge,
    UnsupportedLink,
    AccessDenied,
    MediaInputDenied,
    Unavailable,
    RateLimited,
    VerificationRequired,
}

impl std::fmt::Display for ExtractorIssue {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::FormatUnavailable => "Источник не предоставил доступный формат видео или звука.",
            Self::JavaScriptChallenge => "Загрузчик не смог выполнить проверку JavaScript у источника.",
            Self::UnsupportedLink => "Загрузчик не поддерживает эту ссылку.",
            Self::Unavailable => "Источник сообщил, что ролик недоступен.",
            Self::AccessDenied | Self::MediaInputDenied => "Источник отказал в доступе к потоку (HTTP 403).",
            Self::RateLimited => "Источник временно ограничил число запросов (HTTP 429).",
            Self::VerificationRequired => "Источник требует войти в аккаунт или подтвердить доступ.",
        })
    }
}

impl std::error::Error for ExtractorIssue {}

async fn extractor_issue(mut stderr: impl tokio::io::AsyncRead + Unpin) -> Result<Option<ExtractorIssue>> {
    use ExtractorIssue::*;
    const PATTERNS: &[(ExtractorIssue, &str)] = &[
        (VerificationRequired, "sign in to confirm"),
        (VerificationRequired, "requires authentication"),
        (RateLimited, "http error 429"),
        (AccessDenied, "http error 403"),
        (MediaInputDenied, "unable to download video data: http error 403"),
        (Unavailable, "video unavailable"),
        (Unavailable, "private video"),
        (Unavailable, "this video is private"),
        (Unavailable, "this video has been removed"),
        (UnsupportedLink, "unsupported url"),
        (JavaScriptChallenge, "no supported javascript runtime"),
        (JavaScriptChallenge, "challenge solving failed"),
        (FormatUnavailable, "requested format is not available"),
        (FormatUnavailable, "no video formats found"),
    ];
    // Consume stderr without keeping or exposing provider messages, which
    // can include signed addresses. Overlap reads so split phrases match.
    let mut buffer = [0; 4096];
    let mut overlap = 0;
    let mut issue = None;
    loop {
        let read = stderr.read(&mut buffer[overlap..]).await?;
        if read == 0 { return Ok(issue); }
        let end = overlap + read;
        buffer[..end].make_ascii_lowercase();
        let text = String::from_utf8_lossy(&buffer[..end]);
        for &(candidate, pattern) in PATTERNS {
            if Some(candidate) > issue && text.contains(pattern) { issue = Some(candidate); }
        }
        overlap = end.min(64);
        buffer.copy_within(end - overlap..end, 0);
    }
}

fn truth(value: &Value) -> bool {
    value == true || value.as_i64().is_some_and(|n| n != 0)
}

fn frame_rate(stream: &Value) -> Option<f64> {
    ["avg_frame_rate", "r_frame_rate"].into_iter().find_map(|field| {
        let value = &stream[field];
        let fps = if let Some((num, den)) = value.as_str().and_then(|s| s.split_once('/')) {
            num.parse::<f64>().ok()? / den.parse::<f64>().ok()?
        } else { number(value)? };
        (fps.is_finite() && fps > 0. && fps <= 1000.).then_some(fps)
    })
}

pub(super) fn parse_info(data: &Value) -> Value {
    const TEXT: &[&str] = &[
        "subrip", "srt", "ass", "ssa", "webvtt", "mov_text", "text", "microdvd",
        "subviewer", "sami", "jacosub", "realtext", "stl", "vplayer", "ttml",
    ];
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    let mut video = None;
    let mut picture = false;
    for stream in data["streams"].as_array().into_iter().flatten() {
        let kind = stream["codec_type"].as_str().unwrap_or_default();
        if kind == "video" {
            if truth(&stream["disposition"]["attached_pic"]) { picture = true; }
            else { video.get_or_insert(stream); }
            continue;
        }
        let tracks = match kind {
            "audio" => &mut audio,
            "subtitle" => &mut subtitles,
            _ => continue,
        };
        if tracks.len() >= 64 { continue; }
        let tags = &stream["tags"];
        let lang = tags["language"].as_str().or_else(|| tags["LANGUAGE"].as_str()).unwrap_or_default();
        let title = tags["title"].as_str().or_else(|| tags["TITLE"].as_str()).unwrap_or_default();
        let codec = stream["codec_name"].as_str().unwrap_or_default();
        let mut track = json!({
            "index": tracks.len(), "streamIndex": stream["index"],
            "lang": truncate(&lang.to_lowercase(), 40), "title": truncate(title, 250),
            "codec": codec, "default": truth(&stream["disposition"]["default"])
        });
        if kind == "subtitle" { track["bitmap"] = json!(!TEXT.contains(&codec)); }
        tracks.push(track);
    }
    let duration = number(&data["format"]["duration"]).filter(|n| *n > 0.);
    json!({
        "duration": duration,
        "hasVideo": video.is_some(), "hasAudio": !audio.is_empty(), "hasPicture": picture,
        "videoCodec": video.and_then(|s| s["codec_name"].as_str()).unwrap_or_default(),
        "audioCodec": audio.first().and_then(|s| s["codec"].as_str()).unwrap_or_default(),
        "width": video.and_then(|s| s["width"].as_u64()).unwrap_or(0),
        "height": video.and_then(|s| s["height"].as_u64()).unwrap_or(0),
        "fps": video.and_then(frame_rate),
        "fileTitle": data["format"]["tags"]["title"].as_str().unwrap_or_default(),
        "audioTracks": audio, "subTracks": subtitles
    })
}

pub(super) async fn probe(layout: &Layout, source: &str, remote: bool) -> Result<Value> {
    let mut cmd = layout.command("ffprobe")?;
    cmd.args(["-v", "error", "-threads", "1"]);
    if remote {
        ensure!(web_url(source).is_some(), "Некорректная ссылка.");
        cmd.args(["-rw_timeout", "15000000", "-protocol_whitelist", "http,https,tls,tcp,httpproxy,crypto"]);
    } else {
        ensure!(Path::new(source).is_absolute(), "Нужен полный путь к файлу.");
        cmd.args(["-protocol_whitelist", "file,pipe"]);
    }
    cmd.args([
        "-show_entries",
        "format=duration,format_name:format_tags=title:stream=index,codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate:stream_tags=language,title:stream_disposition=attached_pic,default",
        "-of", "json", "-i", source,
    ]);
    let bytes = output(&mut cmd, if remote { 40 } else { 20 }, 2 * 1024 * 1024, "FFprobe не смог прочитать файл.").await?;
    Ok(parse_info(&serde_json::from_slice(&bytes)?))
}

// A fast-start MP4 can retain its original duration and stream table after
// losing the entire payload. Reuse the bounded seek probe instead of starting
// an extra decoder. Only a successful, empty video scan proves this condition.
pub(super) async fn start_at(layout: &Layout, path: &Path) -> Option<f64> {
    let Ok(mut cmd) = layout.command("ffprobe") else { return Some(0.) };
    cmd.args(["-v", "quiet", "-protocol_whitelist", "file", "-select_streams", "V:0",
        "-read_intervals", "%+8", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0", "-i"]).arg(path);
    let Ok(bytes) = output(&mut cmd, 8, 262144, "Нет данных о ключевых кадрах.").await else { return Some(0.) };
    first_video_packet(&bytes)
}

fn first_video_packet(bytes: &[u8]) -> Option<f64> {
    if bytes.iter().all(u8::is_ascii_whitespace) { return None; }
    Some(String::from_utf8_lossy(bytes).lines().find(|line| line.contains(",K"))
        .and_then(|s| s.split(',').next()?.parse::<f64>().ok())
        .filter(|t| *t > 0.3 && *t < 8.).unwrap_or(0.0))
}

pub(super) async fn file_stamp(path: &Path) -> Result<Option<FileStamp>> {
    let meta = timeout(Duration::from_secs(3), tokio::fs::metadata(path))
        .await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Диск не ответил вовремя."))??;
    ensure!(meta.is_file(), "Нужен обычный файл.");
    Ok(FileStamp::from(&meta))
}

pub(super) fn unreachable_disk(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    let Some(io) = error.downcast_ref::<std::io::Error>() else { return false };
    #[cfg(windows)]
    if matches!(io.raw_os_error(), Some(53 | 54 | 64 | 67 | 121 | 1201 | 1222 | 1231 | 2250)) {
        return true;
    }
    matches!(io.kind(), ErrorKind::TimedOut | ErrorKind::NetworkUnreachable | ErrorKind::NotConnected)
}

/// Reuse the importer's stream table for track selection, background repairs
/// and playback. A seek hint is needed only for a downloaded file.
pub(super) async fn inspect_cached(
    layout: &Layout, cache: &Mutex<State>, path: &Path, stamp: Option<FileStamp>, seek: bool,
) -> Result<(Value, f64)> {
    let cached = stamp.and_then(|s| cache.lock().unwrap().inspection(path, s));
    let (info, start) = if let Some((info, start)) = cached {
        if !seek || start.is_some() { return Ok((info, start.unwrap_or(0.))); }
        (info, start_at(layout, path).await)
    } else {
        let raw = path.to_str().context("Неверный путь к файлу.")?;
        let (info, start) = tokio::join!(
            probe(layout, raw, false),
            async { if seek { start_at(layout, path).await } else { None } }
        );
        (info?, start)
    };
    ensure!(!seek || info["hasVideo"] != true || start.is_some(),
        "В сохранённой копии нет видеокадров. Воспроизведение продолжится из сети.");
    let start = seek.then_some(start.unwrap_or(0.));
    if let Some(stamp) = stamp {
        cache.lock().unwrap().store_inspection(path.to_owned(), stamp, info.clone(), start);
    }
    Ok((info, start.unwrap_or(0.)))
}

const SUB_EXTENSIONS: &[&str] = &[".srt", ".ass", ".ssa", ".vtt"];

/// A file explicitly dropped on a queue row may have any name, unlike a
/// sidecar discovered automatically. Recheck the file before every playback.
pub(super) async fn valid_subtitle(subtitle: &Value) -> bool {
    let Some(value) = subtitle["path"].as_str() else { return false };
    let path = Path::new(value);
    path.is_absolute()
        && path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext|
            SUB_EXTENSIONS.iter().any(|allowed| ext.eq_ignore_ascii_case(&allowed[1..])))
        && path.file_name().is_some_and(|s| !s.to_string_lossy().contains(':'))
        && matches!(timeout(Duration::from_secs(3), tokio::fs::symlink_metadata(path)).await,
            Ok(Ok(meta)) if meta.is_file())
}

type RankedSidecar = (usize, String, Value);
type SidecarList = HashMap<String, Vec<RankedSidecar>>;

fn sidecar_entry(rest: &str, format: usize, name: &str, path: &Path) -> RankedSidecar {
    static LANGUAGE: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r"^(?:[a-zа-я]{2,3}(?:-[a-z]{2})?|russian|русский|english)$").unwrap());
    let lang = rest.split('.').find(|s| LANGUAGE.is_match(s)).unwrap_or_default();
    let rank = match lang {
        "ru" | "rus" | "russian" | "ru-ru" | "рус" | "русский" => 0,
        "" => 1,
        _ => 2,
    };
    (rank * 10 + format, name.to_lowercase(),
        json!({"path": path, "name": name, "ext": SUB_EXTENSIONS[format], "lang": lang}))
}

pub(super) async fn sidecars(file: &Path) -> Vec<Value> {
    let Some(base) = file.file_stem().and_then(|n| n.to_str()).map(str::to_lowercase) else { return vec![] };
    let Some(parent) = file.parent() else { return vec![] };
    let mut list = HashMap::from([(base, Vec::new())]);
    if timeout(Duration::from_secs(3), scan_sidecars(parent, &mut list, false)).await.is_err() {
        return vec![];
    }
    let mut found = list.into_values().next().unwrap_or_default();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, _, row)| row).collect()
}

/// Match only the selected basenames, including dotted titles. No directory
/// listing survives the request. Imports retain one winner per movie.
async fn scan_sidecars(parent: &Path, wanted: &mut SidecarList, best_only: bool) {
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((stem, ext)) = name.rsplit_once('.') else { continue };
        let Some(format) = SUB_EXTENSIONS.iter().position(|s| s[1..].eq_ignore_ascii_case(ext)) else { continue };
        let stem = stem.to_lowercase();
        let mut prefix = stem.as_str();
        let mut checked = false;
        loop {
            if let Some(matches) = wanted.get_mut(prefix) {
                if !checked && !entry.file_type().await.is_ok_and(|t| t.is_file()) { break; }
                checked = true;
                let candidate = sidecar_entry(&stem[prefix.len()..], format, name, &entry.path());
                if !best_only || matches.is_empty() {
                    matches.push(candidate);
                } else if (candidate.0, &candidate.1) < (matches[0].0, &matches[0].1) {
                    matches[0] = candidate;
                }
            }
            let Some((shorter, _)) = prefix.rsplit_once('.') else { break };
            prefix = shorter;
        }
    }
}

fn subtitle_target(item: &Value) -> Option<(&Path, String)> {
    if item["unavailable"] == true { return None; }
    let file = Path::new(item["sourceUrl"].as_str()?);
    Some((file.parent()?, file.file_stem()?.to_str()?.to_lowercase()))
}

async fn best_sidecars(items: &[Value]) -> HashMap<PathBuf, SidecarList> {
    let mut folders = HashMap::<PathBuf, SidecarList>::new();
    for (folder, base) in items.iter().filter_map(subtitle_target) {
        folders.entry(folder.to_owned()).or_default().entry(base).or_default();
    }
    for (folder, list) in &mut folders {
        if timeout(Duration::from_secs(3), scan_sidecars(folder, list, true)).await.is_err() {
            // An incomplete scan could select the wrong language.
            list.clear();
        }
    }
    folders
}

fn best_match<'a>(folders:&'a HashMap<PathBuf,SidecarList>, item:&Value)->Option<&'a Value>{
    let (parent,base)=subtitle_target(item)?;
    Some(&folders.get(parent)?.get(&base)?.first()?.2)
}

pub(super) async fn sidecar_badges(items:&[Value])->Vec<Value>{
    let folders=best_sidecars(items).await;
    items.iter().filter_map(|item|{
        let best=best_match(&folders,item)?;
        Some(json!({"id":item["id"],"external":[{"lang":best["lang"]}]}))
    }).collect()
}

pub(super) async fn attach_sidecars(items: &mut [Value]) -> usize {
    let folders=best_sidecars(items).await;
    for item in items {
        if let Some(best)=best_match(&folders,item) {
            item["subtitle"] = json!({"kind":"external", "path":best["path"]});
        }
    }
    folders.len()
}

pub(super) fn update_info(item: &mut Value, info: &Value) {
    for key in ["duration", "hasVideo", "hasAudio", "hasPicture", "videoCodec", "audioCodec", "audioTracks", "subTracks"] {
        if key == "duration" && info[key].is_null() { continue; }
        item[key] = info[key].clone();
    }
    item["probed"] = json!(true);
    item["missing"] = json!(false);
    item["unavailable"] = json!(info["hasAudio"] != true && info["hasVideo"] != true);
}

pub(super) async fn local_files(shared: &Shared, paths: &[Value]) -> Result<Vec<Value>> {
    let mut added = Vec::new();
    let mut offline = std::collections::HashSet::new();
    // Let pending track requests run between files in a large folder import.
    for raw in paths.iter().take(100).filter_map(Value::as_str) {
        let Some(file) = super::queue::local_path(raw) else { continue };
        if !media_file(&file) { continue; }
        if !offline.is_empty() && offline.contains(&super::storage::retry_group(&file)) { continue; }
        let stamp = match file_stamp(&file).await {
            Ok(stamp) => stamp,
            Err(error) => {
                if unreachable_disk(&error) { offline.insert(super::storage::retry_group(&file)); }
                continue;
            }
        };
        let filename = file.file_name().unwrap_or_default().to_string_lossy();
        let Some(path) = file.to_str() else { continue };
        let mut entry = json!({
            "id": id(), "title": truncate(&filename, 500), "sourceUrl": path,
            "thumbnail": "", "local": true, "probed": true, "unavailable": true,
            "hasAudio": false, "hasVideo": false, "missing": false,
            "duration": null, "direct": false, "live": false, "anime": false
        });
        let info = {
            let _slot = shared.probe.lock().await;
            inspect_cached(&shared.layout, &shared.cache, &file, stamp, false).await
        };
        if let Ok((info, _)) = info {
            if info["hasAudio"] != true && info["hasVideo"] != true { continue; }
            update_info(&mut entry, &info);
        }
        added.push(entry);
    }
    ensure!(!added.is_empty(), "Не найдено поддерживаемых видео или аудиофайлов.");
    attach_sidecars(&mut added).await;
    Ok(added)
}

pub(super) fn tracks_view(item: &Value, external: &[Value]) -> Value {
    let audio = item["audioTracks"].as_array().map(Vec::as_slice).unwrap_or_default();
    let subtitles = item["subTracks"].as_array().map(Vec::as_slice).unwrap_or_default();
    json!({
        "id": item["id"], "audio": audio, "subtitles": subtitles, "external": external,
        "audioTrack": item["audioTrack"].as_u64().unwrap_or(0), "subtitle": item["subtitle"],
        "subStyle": item["subStyle"].as_str().unwrap_or("normal")
    })
}

pub(super) fn set_tracks(item: &mut Value, ext: &[Value], body: &Value) -> Result<()> {
    if let Some(audio) = body.get("audioTrack") {
        let available = item["audioTracks"].as_array().map(Vec::len).unwrap_or_default().max(1);
        let index = number(audio).map(f64::floor).filter(|n| *n >= 0. && *n < available as f64)
            .context("Такой звуковой дорожки нет.")? as usize;
        if index == 0 { item.as_object_mut().unwrap().remove("audioTrack"); }
        else { item["audioTrack"] = json!(index); }
    }
    if let Some(style) = body.get("subStyle") {
        ensure!(valid_style(style), "Выберите размер субтитров.");
        item["subStyle"] = style.clone();
    }
    if let Some(sub) = body.get("subtitle") {
        if sub.is_null() {
            item.as_object_mut().unwrap().remove("subtitle");
        } else if sub["kind"] == "external" {
            let path = &sub["path"];
            ensure!(path.is_string() && ext.iter().any(|entry| &entry["path"] == path),
                "Файл субтитров не найден или имеет неподдерживаемый тип.");
            item["subtitle"] = json!({"kind": "external", "path": path});
        } else if sub["kind"] == "embedded" {
            let index = sub["index"].as_u64().filter(|n| *n < 64).context("Такой встроенной дорожки субтитров нет.")? as usize;
            let track = &item["subTracks"][index];
            ensure!(item["local"] == true && track.is_object(), "Такой встроенной дорожки субтитров нет.");
            let mut selected = json!({"kind": "embedded", "index": index});
            if track["bitmap"] == true { selected["bitmap"] = json!(true); }
            item["subtitle"] = selected;
        } else {
            bail!("Укажите встроенную дорожку или файл субтитров.");
        }
    }
    Ok(())
}

pub(super) async fn thumbnail(layout: &Layout, item: &Value, source: &Path) -> Result<String> {
    let id = item["id"].as_str().filter(|id| safe_id(id)).context("Некорректный номер ролика.")?;
    let dir = layout.data.join("thumbs");
    ensure!(super::storage::ordinary_dir(&dir), "Неверная папка обложек.");
    let file = tempfile::Builder::new().suffix(".jpg").tempfile_in(&dir)?.into_temp_path();
    let mut cmd = layout.command("ffmpeg")?;
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-threads", "1", "-filter_threads", "1",
        "-protocol_whitelist", "file,pipe"]);
    let video = item["hasVideo"] != false;
    if video {
        let at = number(&item["duration"]).filter(|v| *v > 0.).map_or(0.0, |time| {
            if item["anime"] == true { time * 0.4 } else { (time / 3.).min(1.) }
        });
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.arg("-i").arg(source)
        .args(["-an", "-map", if video { "0:V:0" } else { "0:v:0" }, "-frames:v", "1", "-vf",
            "scale=w='min(320,iw)':h='min(180,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2",
            "-threads", "1", "-q:v", "4", "-y"])
        .arg(&file);
    output(&mut cmd, 16, 1024, "Нет доступной обложки.").await?;
    ensure!(tokio::fs::metadata(&file).await?.len() > 0, "Превью пустое.");
    file.persist(dir.join(format!("{id}.jpg"))).map_err(|e| e.error)?;
    Ok(format!("/thumbs/{id}.jpg?v={}", chrono::Utc::now().timestamp_millis()))
}

// A probe describes the file at one particular stamp. Pass its format to
// the encoder plan without storing new fields in the user's queue.
pub(super) fn video_info(media: &mut Value, info: &Value) {
    if info["hasVideo"] == true {
        for key in ["width", "height", "fps", "videoCodec"] {
            if !info[key].is_null() { media[key] = info[key].clone(); }
        }
    }
}

pub(super) fn combined(item: &Value, source: &str, cached: bool) -> Value {
    let mut media = json!({
        "title": item["title"], "duration": item["duration"],
        "combinedUrl": source, "videoUrl": null, "audioUrl": null,
        "hasVideo": item["hasVideo"] != false, "hasAudio": item["hasAudio"] != false,
        "headers": null, "live": item["live"] == true, "cached": cached
    });
    controls(item, &mut media);
    media
}

pub(super) fn controls(item: &Value, target: &mut Value) {
    for key in ["audioTrack", "subtitle", "subStyle"] {
        target[key] = item[key].clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn empty_packet_table_is_distinct_from_a_missing_or_late_keyframe() {
        assert_eq!(first_video_packet(b"\r\n"), None);
        assert_eq!(first_video_packet(b"0.000000,__\n"), Some(0.));
        assert_eq!(first_video_packet(b"N/A,K_\r\n"), Some(0.));
        assert_eq!(first_video_packet(b"0.010000,__\n0.510000,K_\n"), Some(0.51));
    }

    #[tokio::test]
    async fn extractor_errors_are_classified_across_reads_without_exposing_provider_text() {
        let (reader, mut writer) = tokio::io::duplex(16);
        let write = async move {
            writer.write_all(b"WARNING: No supported JavaScript runtime could be found.\n").await.unwrap();
            writer.write_all(b"ERROR: HTTP Error 403 https://example.invalid/a?token=synthetic-secret\n").await.unwrap();
        };
        let (issue, ()) = tokio::join!(extractor_issue(reader), write);
        let issue = issue.unwrap().unwrap();
        assert_eq!(issue, ExtractorIssue::AccessDenied);
        assert_eq!(issue.to_string(), "Источник отказал в доступе к потоку (HTTP 403).");
        let denied="ERROR: unable to download video data: HTTP Error 403: Forbidden";
        assert_eq!(extractor_issue(denied.as_bytes()).await.unwrap(),Some(ExtractorIssue::MediaInputDenied));
        for warning in ["Sign in to confirm","requires authentication","HTTP Error 429","private video"] {
            assert_ne!(extractor_issue(format!("{denied}\n{warning}").as_bytes()).await.unwrap(),
                Some(ExtractorIssue::MediaInputDenied));
        }
        assert_eq!(extractor_issue(&b"ERROR: Sign in to confirm your access"[..]).await.unwrap(),
            Some(ExtractorIssue::VerificationRequired));
        assert_eq!(extractor_issue(&b"unclassified provider message"[..]).await.unwrap(), None);
    }
}
