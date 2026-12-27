//! Public catalogue metadata, direct streams and playlist confirmation.
//! No application credentials or browser profile are sent to extractors.

use super::anime;
use super::config::{number, truncate};
use super::media::{self, ExtractorIssue, extractor_output};
use super::queue::{MAX_ITEMS, anime_host, media_file, normalize, web_url};
use super::storage::{Layout, id};
use anyhow::{Context, Result, bail, ensure};
use percent_encoding::percent_decode_str;
use regex::Regex;
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const ASK_OVER: usize = 10;
const PAGE_LIMIT: usize = 8 * 1024 * 1024;

struct PendingList {
    url: String,
    at: Instant,
    items: Vec<Value>,
}

/// A phone and the desktop may each be waiting for confirmation. Retain
/// their independent choices for ten minutes, with a bounded memory cost.
#[derive(Default)]
pub(super) struct Pending(VecDeque<PendingList>);

impl Pending {
    fn take(&mut self, url: &str) -> Option<Vec<Value>> {
        self.0.retain(|p| p.at.elapsed() < Duration::from_secs(600));
        let index = self.0.iter().position(|p| p.url == url)?;
        self.0.remove(index).map(|p| p.items)
    }

    fn remember(&mut self, url: &str, items: Vec<Value>) {
        self.take(url);
        while !self.0.is_empty() && (self.0.len() >= 4
            || self.0.iter().map(|p| p.items.len()).sum::<usize>() + items.len() > MAX_ITEMS * 2)
        {
            self.0.pop_front();
        }
        self.0.push_back(PendingList { url: url.to_owned(), at: Instant::now(), items });
    }
}

fn video_id(url: &Url) -> Option<String> {
    let query = url.query_pairs().find(|(k, v)| k == "v" && super::queue::safe_id(v));
    if let Some((_, id)) = query { return Some(id.into_owned()); }
    let mut path = url.path_segments()?;
    let id = match url.host_str()? {
        "youtu.be" => path.next()?,
        host if host == "youtube.com" || host.ends_with(".youtube.com") => {
            if !matches!(path.next()?, "shorts" | "embed" | "live") { return None; }
            path.next()?
        }
        _ => return None,
    };
    super::queue::safe_id(id).then(|| id.to_owned())
}

fn single_row(items: Vec<Value>, target: &str) -> Option<Value> {
    items.into_iter().find(|row| row["sourceUrl"].as_str().and_then(web_url)
        .and_then(|url| video_id(&url)).as_deref() == Some(target))
}

pub(super) enum Addition {
    Ask(Value),
    Items(Vec<Value>),
}

pub(super) async fn page(request: RequestBuilder) -> Result<Vec<u8>> {
    bounded_page(request, PAGE_LIMIT).await
}

pub(super) async fn bounded_page(request: RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let mut response = request.timeout(Duration::from_secs(12)).send().await
        .map_err(|_| anyhow::anyhow!("Сайт не ответил."))?;
    ensure!(response.status().is_success(), "Сайт ответил {}.", response.status().as_u16());
    ensure!(response.content_length().is_none_or(|n| n <= limit as u64), "Ответ сайта слишком велик.");
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("Ответ сайта прервался."))? {
        ensure!(data.len() + chunk.len() <= limit, "Ответ сайта слишком велик.");
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(super) fn direct_title(url: &Url, info: &Value) -> String {
    static BORING: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r"(?i)^(?:\d{3,4}p?|video|movie|index|master|playlist|stream|out|file|media)$").unwrap());
    let title = info["fileTitle"].as_str().unwrap_or_default().trim();
    if !title.is_empty() && !BORING.is_match(title) { return truncate(title, 200); }
    let filename = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or_default();
    let filename = percent_decode_str(filename).decode_utf8_lossy();
    let base = filename.rsplit_once('.').map_or(filename.as_ref(), |p| p.0);
    if !base.is_empty() && !BORING.is_match(base) { return truncate(&filename, 200); }
    let host = url.host_str().unwrap_or_default().trim_start_matches("www.");
    let site = host.rsplit_once('.').map_or(host, |(left, _)| left);
    let quality = info["height"].as_u64().filter(|n| *n > 0).map(|height| format!("{height}p"))
        .unwrap_or_else(|| base.to_owned());
    truncate(format!("Видео с {site} {quality}").trim_end(), 200)
}

pub(super) fn spotify_links(raw: &str) -> Vec<(String, String)> {
    static LINK: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r"(?:open\.spotify\.com/(?:intl-[a-z-]+/)?(?:embed/)?|spotify:)(track|album|playlist)[/:]([A-Za-z0-9]{22})").unwrap());
    let mut seen = HashSet::new();
    LINK.captures_iter(raw).filter_map(|m| {
        let pair = (m[1].to_owned(), m[2].to_owned());
        seen.insert(pair.clone()).then_some(pair)
    }).collect()
}

fn last_cover(entries: &Value) -> Option<&str> {
    entries.as_array()?.iter().rev().filter_map(|entry| entry["url"].as_str())
        .find(|url| url.starts_with("https://") && url.len() <= 2000 && web_url(url).is_some())
}

fn artwork(data: &Value) -> Option<&str> {
    data["thumbnail"].as_str().filter(|url| url.len() <= 2000 && web_url(url).is_some())
        .or_else(|| last_cover(&data["thumbnails"]))
}

pub(super) fn spotify_page(html: &str) -> Result<(String, Vec<Value>)> {
    static EMBED: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r#"(?s)<script[^>]*\bid=["']__NEXT_DATA__["'][^>]*>(.*?)</script>"#).unwrap());
    let payload = EMBED.captures(html).and_then(|m| m.get(1)).map(|m| m.as_str())
        .context("Spotify не отдал список треков. Возможно, ссылка закрыта или неверна.")?;
    let data: Value = serde_json::from_str(payload)?;
    let entity = data.pointer("/props/pageProps/state/data/entity")
        .context("Spotify не отдал список треков. Возможно, ссылка закрыта или неверна.")?;
    let title = entity["name"].as_str().or_else(|| entity["title"].as_str()).unwrap_or_default().to_owned();
    let cover = if entity["type"] == "playlist" { "" } else {
        last_cover(&entity["coverArt"]["sources"]).or_else(|| last_cover(&entity["visualIdentity"]["image"])).unwrap_or_default()
    };
    let one = entity["type"] == "track";
    let rows = if one { std::slice::from_ref(entity) } else {
        entity["trackList"].as_array().map(Vec::as_slice).unwrap_or_default()
    };
    let tracks = rows.iter().filter_map(|track| {
        if track["isPlayable"] == false { return None; }
        let track_id = track["uri"].as_str()?.rsplit(':').next()?;
        if track_id.len() != 22 || !track_id.bytes().all(|n| n.is_ascii_alphanumeric()) { return None; }
        let name = if one { &title } else { track["title"].as_str()? };
        if name.trim().is_empty() { return None; }
        let artist = if one {
            track["artists"].as_array().into_iter().flatten().filter_map(|a| a["name"].as_str())
                .collect::<Vec<_>>().join(", ")
        } else {
            track["subtitle"].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let duration = number(&track["duration"]).filter(|n| *n > 0.).map(|n| (n / 1000.).round() as u64);
        let full = if artist.is_empty() { name.to_owned() } else { format!("{artist} — {name}") };
        let query = if artist.is_empty() { name.to_owned() } else { format!("{artist} - {name}") };
        Some(json!({
            "id": id(), "title": truncate(&full, 500), "search": truncate(&query, 300),
            "sourceUrl": format!("https://open.spotify.com/track/{track_id}"),
            "duration": duration, "thumbnail": cover, "local": false, "hasVideo": true, "hasAudio": true
        }))
    }).collect();
    Ok((title, tracks))
}

async fn spotify(client: &Client, links: Vec<(String, String)>) -> Result<(String, Vec<Value>)> {
    ensure!(links.len() <= MAX_ITEMS, "За один раз можно добавить до {MAX_ITEMS} треков.");
    let mut seen = HashSet::new();
    let mut tracks = Vec::new();
    let mut title = String::new();
    for (kind, link_id) in &links {
        let request = client.get(format!("https://open.spotify.com/embed/{kind}/{link_id}"));
        let bytes = page(request).await?;
        let (name, rows) = spotify_page(std::str::from_utf8(&bytes)?)?;
        if links.len() == 1 { title = name; }
        for item in rows {
            if seen.insert(item["sourceUrl"].as_str().unwrap_or_default().to_owned()) {
                tracks.push(item);
                ensure!(tracks.len() <= MAX_ITEMS, "За один раз можно добавить до {MAX_ITEMS} треков.");
            }
        }
    }
    ensure!(!tracks.is_empty(), "В этой ссылке Spotify нет доступных треков.");
    Ok((title, tracks))
}

pub(super) async fn spotify_cover(client: &Client, source: &str) -> Option<String> {
    let track_id = source.strip_prefix("https://open.spotify.com/track/")?;
    if track_id.len() != 22 || !track_id.bytes().all(|c| c.is_ascii_alphanumeric()) { return None; }
    let request = client.get("https://open.spotify.com/oembed").query(&[("url", source)]);
    let data: Value = serde_json::from_slice(&page(request).await.ok()?).ok()?;
    let thumb = data["thumbnail_url"].as_str()?;
    (thumb.starts_with("https://") && web_url(thumb).is_some()).then(|| thumb.to_owned())
}

async fn extractor(layout: &Layout, args: &[&str], url: &str) -> Result<Value> {
    ensure!(web_url(url).is_some(), "Вставьте полную ссылку с http:// или https://");
    let mut cmd = layout.command("yt-dlp")?;
    cmd.args(["--ignore-config", "--no-progress", "--skip-download", "--dump-single-json",
        "--socket-timeout", "10", "--extractor-retries", "1", "--retries", "1",
        "--playlist-end", "2001"]).args(args).arg("--").arg(url);
    let seconds = if args.contains(&"--flat-playlist") { 45 } else { 23 };
    let data = extractor_output(&mut cmd, seconds, 32 * 1024 * 1024,
        "Не удалось получить сведения о видео. Попробуйте прямую ссылку на файл.").await?;
    // Playlist JSON may be tens of MiB. Never parse that on a runtime worker
    // shared with the live transport and its time-sensitive audio producer.
    tokio::task::spawn_blocking(move ||
        serde_json::from_slice(&data).context("Не удалось прочитать ответ загрузчика видео.")
    ).await?
}

pub(super) fn playlist(flat: &Value, url: &Url) -> Result<Vec<Value>> {
    let mut candidates = flat["entries"].as_array().into_iter().flatten().filter(|e| e.is_object()).collect::<Vec<_>>();
    let list = flat["entries"].is_array()
        && !(candidates.is_empty() && flat["_type"] != "playlist"
            && (flat["url"].as_str().and_then(web_url).is_some() || flat["formats"].is_array()));
    if !list { candidates.push(flat); }
    ensure!(candidates.len() <= MAX_ITEMS, "За один раз можно добавить до {MAX_ITEMS} видео.");
    let youtube = url.host_str().is_some_and(|host| host == "youtu.be" || host == "youtube.com" || host.ends_with(".youtube.com"));
    let mut rows = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        // A single extraction's url may be a temporary CDN stream. Keep the
        // permanent watch page in a persisted queue, never its expiring URL.
        let source = if let Some(page) = candidate["webpage_url"].as_str().filter(|s| web_url(s).is_some()) {
            page.to_owned()
        } else if !list {
            url.to_string()
        } else if youtube && let Some(video) = candidate["id"].as_str().filter(|s| super::queue::safe_id(s)) {
            format!("https://www.youtube.com/watch?v={video}")
        } else if let Some(page) = candidate["url"].as_str().filter(|s| web_url(s).is_some()) {
            page.to_owned()
        } else {
            continue;
        };
        let title = candidate["title"].as_str().filter(|v| !v.trim().is_empty())
            .or_else(|| flat["title"].as_str()).unwrap_or(&source);
        let thumbnail = artwork(candidate).unwrap_or_default();
        if let Some(item) = normalize(&json!({
            "sourceUrl": source, "title": title, "duration": candidate["duration"], "thumbnail": thumbnail
        }), true) {
            rows.push(item);
        }
    }
    ensure!(!rows.is_empty(), "В ссылке не нашлось подходящих роликов.");
    Ok(rows)
}

pub(super) async fn add(layout: &Layout, client: &Client, body: &Value, pending: &Mutex<Pending>) -> Result<Addition> {
    let raw = body["url"].as_str().unwrap_or_default().trim();
    let confirmation = body["confirm"].as_str();
    let target = if confirmation == Some("single") {
        Some(web_url(raw).and_then(|url| video_id(&url)).context("В ссылке не указан отдельный ролик.")?)
    } else { None };
    let saved = pending.lock().unwrap().take(raw);
    if let Some(items) = saved {
        if confirmation == Some("all") { return Ok(Addition::Items(items)); }
        if let Some(id) = &target && let Some(row) = single_row(items, id) {
            return Ok(Addition::Items(vec![row]));
        }
    }
    let links = spotify_links(raw);
    let (title, items, single) = if links.is_empty() {
        let url = web_url(raw).context("Вставьте полную ссылку с http:// или https://")?;
        let host = url.host_str().unwrap_or_default();
        ensure!(host != "open.spotify.com", "Это не трек, альбом или плейлист Spotify.");
        if anime_host(host) {
            let items = anime::list(client, &url, &body["anime"]).await?;
            return Ok(Addition::Items(items));
        }
        let name = url.path().to_ascii_lowercase();
        let live = name.ends_with(".m3u8") || name.ends_with(".mpd");
        if live || media_file(Path::new(&name)) {
            let info = if live { Value::Null } else { media::probe(layout, raw, true).await? };
            ensure!(live || info["hasVideo"] == true || info["hasAudio"] == true, "В файле нет видео или звука.");
            let mut item = json!({
                "id": id(), "sourceUrl": raw, "title": direct_title(&url, &info),
                "duration": info["duration"], "thumbnail": "", "local": false,
                "hasAudio": live || info["hasAudio"] == true, "hasVideo": live || info["hasVideo"] == true,
                "direct": true, "live": live
            });
            if !live { media::update_info(&mut item, &info); }
            return Ok(Addition::Items(vec![item]));
        }
        let single = video_id(&url).is_some();
        let mut args = vec!["--flat-playlist"];
        if single && confirmation == Some("single") {
            args.push("--no-playlist");
        }
        let flat = match extractor(layout, &args, raw).await {
            Ok(flat) => flat,
            Err(error) if error.downcast_ref::<ExtractorIssue>().is_some_and(|issue| {
                *issue != ExtractorIssue::UnsupportedLink
            }) => return Err(error),
            Err(_) => {
                args.push("--force-generic-extractor");
                extractor(layout, &args, raw).await?
            }
        };
        tokio::task::spawn_blocking(move || -> Result<_> {
            Ok((flat["title"].as_str().unwrap_or_default().to_owned(), playlist(&flat, &url)?, single))
        }).await??
    } else {
        let (title, items) = spotify(client, links).await?;
        (title, items, false)
    };
    if let Some(id) = target {
        // Some extractors ignore --no-playlist. Never append an entire
        // playlist, or an arbitrary first entry, after "only this video".
        let row = single_row(items, &id).context("Указанный ролик не найден в списке.")?;
        return Ok(Addition::Items(vec![row]));
    }
    if items.len() > ASK_OVER && confirmation != Some("all") {
        let ask = json!({"title": truncate(&title, 200), "count": items.len(), "single": single});
        pending.lock().unwrap().remember(raw, items);
        return Ok(Addition::Ask(ask));
    }
    Ok(Addition::Items(items))
}

pub(super) fn height(config: &Value) -> u16 {
    match config["mediaQuality"].as_str() {
        Some("480p") => 480,
        Some("1080p") => 1080,
        _ => 720,
    }
}

/// Match catalogue metadata against user-supplied media. Require an exact
/// normalised title and rank alternate recordings by duration.
pub(super) fn matching_file<'a>(queue: &'a [Value], track: &Value) -> Option<&'a Value> {
    let clean = |title: &str| title.chars().filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase).collect::<String>();
    let query = clean(track["search"].as_str()?);
    if query.is_empty() { return None; }
    let wanted = number(&track["duration"]).filter(|n| *n > 0.);
    queue.iter().filter(|item| item["local"] == true && item["unavailable"] != true && item["hasAudio"] != false)
        .filter_map(|item| {
            let source = item["sourceUrl"].as_str()?;
            let filename = Path::new(source).file_stem()?.to_str()?;
            let title = item["title"].as_str().unwrap_or_default();
            if clean(filename) != query && clean(title) != query { return None; }
            let distance = match (wanted, number(&item["duration"])) {
                (Some(a), Some(b)) => (a - b).abs(),
                _ => 25.,
            };
            (distance <= 25.).then_some((distance, item))
        }).min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, item)| item)
}

fn playable_url(item: &Value) -> Result<&str> {
    if let Some(found) = item["foundUrl"].as_str().filter(|s| web_url(s).is_some()) {
        return Ok(found);
    }
    let source = item["sourceUrl"].as_str().context("Источник не найден.")?;
    if item["search"].is_string() || source.starts_with("https://open.spotify.com/") {
        bail!("Для этого трека доступна только карточка Spotify. Добавьте аудиофайл из своей медиатеки.");
    }
    Ok(source)
}

pub(super) async fn address(client: &Client, item: &Value) -> Result<String> {
    let link = playable_url(item)?;
    if item["anime"] == true {
        let url = web_url(link).context("Неверная ссылка на серию.")?;
        return anime::resolve(client, &url).await;
    }
    Ok(link.to_owned())
}

fn active_codec(value: &Value) -> bool {
    value.as_str().is_some_and(|codec| !codec.is_empty() && codec != "none")
}

fn safe_headers(value: &Value) -> Value {
    let mut headers = serde_json::Map::new();
    for (name, value) in value.as_object().into_iter().flatten() {
        if matches!(name.to_ascii_lowercase().as_str(), "user-agent" | "referer" | "origin" | "accept" | "accept-language")
            && let Some(text) = value.as_str().filter(|s| s.len() <= 2048 && !s.chars().any(|c| c.is_control()))
        {
            headers.insert(name.to_owned(), json!(text));
        }
    }
    if headers.is_empty() { Value::Null } else { Value::Object(headers) }
}

pub(super) fn format_media(data: &Value, item: &Value) -> Result<Value> {
    let formats = data["requested_formats"].as_array().map(Vec::as_slice).unwrap_or_default();
    let url = |v: &Value| v["url"].as_str().filter(|s| web_url(s).is_some()).map(str::to_owned);
    let video = formats.iter().find(|f| active_codec(&f["vcodec"]) && url(f).is_some());
    let audio = formats.iter().find(|f| active_codec(&f["acodec"]) && url(f).is_some());
    let mut video_url = video.and_then(url);
    let mut audio_url = audio.and_then(url);
    let combined = if video_url == audio_url && video_url.is_some() {
        audio_url = None;
        video_url.take()
    } else if video_url.is_none() && audio_url.is_none() {
        url(data).or_else(|| formats.iter().find_map(url))
    } else { None };
    ensure!(combined.is_some() || video_url.is_some() || audio_url.is_some(), "Нет доступной ссылки на поток.");
    let codec = |field: &str, fallback: &str| {
        match data[field].as_str().filter(|value| !value.is_empty()) {
            Some(codec) => codec != "none",
            None => item[fallback] != false,
        }
    };
    let has_video = video.is_some() || (combined.is_some() && codec("vcodec", "hasVideo"));
    let has_audio = audio.is_some() || (combined.is_some() && codec("acodec", "hasAudio"));
    ensure!(has_audio || has_video, "В потоке нет видео или звука.");
    let headers = video.or(audio).and_then(|v| v.get("http_headers"))
        .unwrap_or(&data["http_headers"]);
    let rendition = video.unwrap_or(data);
    let codec = rendition["vcodec"].as_str().unwrap_or("").split('.').next().unwrap_or("");
    let avc = ["h264", "avc1", "avc3"].iter().any(|name| codec.eq_ignore_ascii_case(name));
    let mut media = json!({
        "title": data["title"].as_str().filter(|t| !t.trim().is_empty()).map(|s| truncate(s, 500))
            .map(Value::String).unwrap_or_else(|| item["title"].clone()),
        "duration": number(&data["duration"]).filter(|n| *n > 0.).or_else(|| number(&item["duration"])),
        "thumbnail": artwork(data).or_else(|| item["thumbnail"].as_str()),
        "combinedUrl": combined, "videoUrl": video_url, "audioUrl": audio_url,
        "hasVideo": has_video, "hasAudio": has_audio,
        "width": rendition["width"].as_u64().unwrap_or(0),
        "height": rendition["height"].as_u64().unwrap_or(0), "fps": number(&rendition["fps"]),
        "videoCodec": if has_video && avc { "h264" } else { "" },
        "headers": safe_headers(headers), "cached": false, "live": data["is_live"] == true
    });
    if media["videoUrl"].is_string() && media["audioUrl"].is_string() {
        // Different CDNs can expect different request metadata. Do not send
        // video-only headers to the audio host, even if its own set is empty.
        let fields=safe_headers(audio.and_then(|a|a.get("http_headers")).unwrap_or(&data["http_headers"]));
        if fields!=media["headers"] {media["audioHeaders"]=fields;}
    }
    media::controls(item, &mut media);
    Ok(media)
}

/// Only public descriptive fields may travel back from an extractor into
/// the queue. A user's title, cover or known duration always takes priority.
pub(super) fn supplement(item: &Value, media: &Value) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    if number(&item["duration"]).is_none_or(|n| n <= 0.)
        && let Some(duration) = number(&media["duration"]).filter(|n| *n > 0.)
    {
        fields.insert("duration".into(), json!(duration));
    }
    if item["thumbnail"].as_str().is_none_or(|uri| uri.is_empty())
        && let Some(cover) = artwork(media)
    {
        fields.insert("thumbnail".into(), json!(cover));
    }
    if (item["title"] == item["sourceUrl"] || item["title"].as_str().is_none_or(|s| s.trim().is_empty()))
        && let Some(title) = media["title"].as_str().map(str::trim).filter(|s| !s.is_empty())
        && item["title"] != title && web_url(title).is_none()
    {
        fields.insert("title".into(), json!(truncate(title, 500)));
    }
    for field in ["hasVideo", "hasAudio"] {
        if media[field].is_boolean() && item[field] != media[field] {
            fields.insert(field.into(), media[field].clone());
        }
    }
    fields
}

pub(super) async fn resolve(layout: &Layout, client: &Client, item: &Value, config: &Value) -> Result<Value> {
    let source = address(client, item).await?;
    if item["direct"] == true || item["anime"] == true {
        return Ok(media::combined(item, &source, false));
    }
    let h = height(config);
    let fps = if config["mediaFps"] == 30 { 30 } else { 60 };
    let pref = playback_formats(h, fps);
    let data = extractor(layout, &["--no-playlist", "-f", &pref], &source).await?;
    let mut media=playback_media(&data, item, h, fps)?;
    if media["live"]!=true && let Some(page)=item["sourceUrl"].as_str() {
        let target=json!({"height":h,"fps":fps,"key":super::cache::key(page)});
        if media["combinedFallback"].is_object(){media["combinedFallback"]["resolvedFor"]=target.clone();}
        media["resolvedFor"]=target;
    }
    Ok(media)
}

// Keep at most one independent, progressive rendition in memory. A page
// and its split audio/video CDN can have different availability. This uses
// only formats already returned for this item, without a second extraction
// or a network probe on the successful playback path.
fn playback_media(data:&Value,item:&Value,height:u16,fps:u16)->Result<Value> {
    let mut media=format_media(data,item)?;
    if media["live"]==true || !media["videoUrl"].is_string() || !media["audioUrl"].is_string() {
        return Ok(media);
    }
    let best=data["formats"].as_array().into_iter().flatten().filter(|f| {
        active_codec(&f["vcodec"]) && active_codec(&f["acodec"])
            && (f["has_drm"].is_null() || f["has_drm"]==false)
            && matches!(f["protocol"].as_str(),Some("https"|"http"))
            && !f["fragments"].is_array()
            && f["url"]!=media["videoUrl"] && f["url"]!=media["audioUrl"]
            && f["url"].as_str().and_then(web_url).is_some()
            && number(&f["height"]).is_some_and(|h|h>0. && h<=f64::from(height))
            && number(&f["fps"]).is_none_or(|rate|rate<=f64::from(fps))
    }).max_by_key(|f| (f["height"].as_u64().unwrap_or(0),
        f["vcodec"].as_str().is_some_and(|c|c.starts_with("avc1"))));
    if let Some(format)=best && let Ok(mut fallback)=format_media(format,item) {
        for field in ["title","duration","thumbnail"] {fallback[field]=media[field].clone();}
        if fallback["headers"].is_null(){fallback["headers"]=safe_headers(&data["http_headers"]);}
        media["combinedFallback"]=fallback;
    }
    Ok(media)
}

fn playback_formats(h: u16, fps: u16) -> String {
    let filter = format!("[height<={h}][fps<={fps}]");
    let height = format!("[height<={h}]");
    // When no combined or split A/V rendition exists, retain a usable
    // single track. `best` by itself requires both tracks.
    [
        format!("bestvideo[vcodec^=avc1]{filter}+bestaudio[acodec^=mp4a]"),
        format!("bestvideo[vcodec^=avc1]{filter}+bestaudio"),
        format!("bestvideo{filter}+bestaudio"),
        format!("bestvideo[vcodec^=avc1]{height}+bestaudio"),
        format!("bestvideo{height}+bestaudio"),
        format!("best{height}"),
        "best".into(),
        format!("bestvideo[height<=?{h}]+bestaudio"),
        "worstvideo+bestaudio".into(),
        format!("bestvideo[height<=?{h}]"),
        "bestaudio".into(),
        "bestvideo".into(),
    ].join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_startup_keeps_only_an_independent_compatible_combined_rendition() {
        let split=json!([{"url":"https://v.invalid/main","vcodec":"avc1","acodec":"none"},
            {"url":"https://v.invalid/sound","vcodec":"none","acodec":"aac"}]);
        let av=json!({"url":"https://v.invalid/full","protocol":"https","height":360,
            "fps":30,"vcodec":"avc1","acodec":"aac","http_headers":{"Origin":"https://v.invalid","Cookie":"private"}});
        let mut data=json!({"duration":48,"requested_formats":split,"formats":[av]});
        let item=json!({"title":"Synthetic"});
        let resolved=playback_media(&data,&item,480,30).unwrap();
        let fallback=&resolved["combinedFallback"];
        assert_eq!(fallback["combinedUrl"],av["url"]);
        assert_eq!(fallback["duration"],48.);
        assert_eq!(fallback["headers"],json!({"Origin":"https://v.invalid"}));
        assert!(fallback["combinedFallback"].is_null());
        for (key,value) in [("fps",json!(60)),("height",json!(720)),("has_drm",json!(true)),
            ("url",json!("file:///private")),("protocol",json!("m3u8_native")),("acodec",json!("none")),
            ("url",split[0]["url"].clone())] {
            data["formats"][0]=av.clone();
            data["formats"][0][key]=value;
            assert!(playback_media(&data,&item,480,30).unwrap()["combinedFallback"].is_null());
        }
        data["formats"][0]=av;
        data["is_live"]=json!(true);
        assert!(playback_media(&data,&item,480,30).unwrap()["combinedFallback"].is_null());
    }

    #[test]
    fn playback_format_order_preserves_av_and_keeps_standalone_tracks_playable() {
        let preference = playback_formats(720, 30);
        let choices = preference.split('/').collect::<Vec<_>>();
        assert_eq!(choices[0], "bestvideo[vcodec^=avc1][height<=720][fps<=30]+bestaudio[acodec^=mp4a]");
        assert_eq!(&choices[5..], ["best[height<=720]", "best", "bestvideo[height<=?720]+bestaudio",
            "worstvideo+bestaudio", "bestvideo[height<=?720]", "bestaudio", "bestvideo"]);
        let audio = format_media(&json!({"url":"https://example.invalid/synthetic.ogg",
            "vcodec":"none", "acodec":"opus"}), &json!({})).unwrap();
        assert_eq!(audio["hasVideo"], false);
        assert_eq!(audio["hasAudio"], true);
        let video = format_media(&json!({"url":"https://example.invalid/synthetic.mp4",
            "vcodec":"avc1.64001f", "acodec":"none"}), &json!({})).unwrap();
        assert_eq!(video["hasVideo"], true);
        assert_eq!(video["hasAudio"], false);
    }

    #[tokio::test]
    async fn independent_confirmations_reuse_the_right_selection_without_a_network_request() {
        let first = "https://www.youtube.com/watch?list=fixture&v=second";
        let other = "https://example.invalid/list";
        let rows = playlist(&json!({"entries":[{"id":"first"},{"id":"second"},{"id":"third"}]}), &Url::parse(first).unwrap()).unwrap();
        let pending = Mutex::new(Pending::default());
        {
            let mut queue = pending.lock().unwrap();
            queue.remember(first, rows);
            queue.remember(other, vec![json!({"title":"Unrelated"})]);
        }
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().into(), dir.path().join("tools")).unwrap();
        let client = Client::new();
        let pick = json!({"url":first,"confirm":"single"});
        let Addition::Items(rows) = add(&layout, &client, &pick, &pending).await.unwrap() else { panic!() };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sourceUrl"], "https://www.youtube.com/watch?v=second");
        let all = json!({"url":other,"confirm":"all"});
        let Addition::Items(rows) = add(&layout, &client, &all, &pending).await.unwrap() else { panic!() };
        assert_eq!(rows, vec![json!({"title":"Unrelated"})]);
        assert!(pending.lock().unwrap().0.is_empty());
    }

    #[test]
    fn playlist_selection_handles_empty_metadata_stale_confirmations_and_large_lists() {
        let url = Url::parse("https://youtu.be/second?list=fixture").unwrap();
        assert_eq!(video_id(&url).as_deref(), Some("second"));
        let result = playlist(&json!({"entries":[],"url":"https://example.invalid/transient"}), &url).unwrap();
        assert!(single_row(result.clone(), "absent").is_none());
        assert_eq!(single_row(result, "second").unwrap()["sourceUrl"], url.as_str());
        assert!(playlist(&json!({"_type":"playlist","entries":[],"url":"https://example.invalid/list"}), &url).is_err());
        let mut pending = Pending::default();
        for n in 0..6 { pending.remember(&n.to_string(), vec![json!(n)]); }
        assert_eq!(pending.0.len(), 4);
        assert!(pending.take("0").is_none());
        pending.0[0].at -= Duration::from_secs(620);
        assert!(pending.take("2").is_none());
        for n in 0..3 {
            pending.remember(&format!("list-{n}"), vec![Value::Null; MAX_ITEMS]);
        }
        assert_eq!(pending.0.len(), 2);
        assert!(pending.take("list-0").is_none());
    }
}
