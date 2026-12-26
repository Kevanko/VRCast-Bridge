//! Episode catalogues, voice tracks and publicly exposed media sources.

use super::config::{number, truncate};
use super::queue::{MAX_ITEMS, anime_host, web_url};
use super::sources::page;
use super::storage::id;
use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use url::Url;

fn as_text(value: &Value) -> String {
    if let Some(s) = value.as_str() { s.to_owned() }
    else if value.is_number() { value.to_string() }
    else { String::new() }
}

fn field(url: &Url, choice: &Value, name: &str) -> String {
    if !choice[name].is_null() { return as_text(&choice[name]); }
    let param = if name == "translation" { "translation_type" } else { name };
    url.query_pairs().find(|(k, _)| k == param).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn lib(url: &Url) -> bool {
    url.host_str().is_some_and(|host| ["animelib.org", "animelib.me", "anilib.me"].iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}"))))
}

fn slug(url: &Url) -> Result<&str> {
    url.path().split_once("/anime/").and_then(|(_, tail)| tail.split('/').next())
        .filter(|s| !s.is_empty() && *s != ".." && *s != ".")
        .context("Откройте страницу аниме или серии и скопируйте адрес.")
}

async fn api(client: &Client, endpoint: &str, part: Option<&str>, params: &[(&str, &str)]) -> Result<Value> {
    let mut url = Url::parse("https://api.cdnlibs.org/api/")?;
    {
        let mut path = url.path_segments_mut().map_err(|_| anyhow::anyhow!("Неверный адрес каталога."))?;
        path.pop_if_empty().push(endpoint);
        if let Some(value) = part { path.push(value); }
    }
    let req = client.get(url).header("Site-Id", "5").header("Referer", "https://animelib.org/").query(params);
    let mut value: Value = serde_json::from_slice(&page(req).await?)?;
    ensure!(!value["data"].is_null(), "AnimeLib не вернул данные каталога.");
    Ok(value["data"].take())
}

async fn catalog(client: &Client, slug: &str) -> Result<(String, String, Vec<Value>)> {
    let params = [("anime_id", slug)];
    let (info, episodes) = tokio::join!(
        api(client, "anime", Some(slug), &[]),
        api(client, "episodes", None, &params),
    );
    catalog_data(&info.unwrap_or_default(), &episodes?)
}

fn catalog_data(info: &Value, episodes: &Value) -> Result<(String, String, Vec<Value>)> {
    let name = ["rus_name", "name", "eng_name"].iter().find_map(|k| info[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("Аниме").to_owned();
    let cover = info["cover"]["default"].as_str().filter(|s| web_url(s).is_some()).unwrap_or_default().to_owned();
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for row in episodes.as_array().into_iter().flatten() {
        let id = as_text(&row["id"]);
        let number = as_text(&row["number"]);
        if !super::queue::safe_id(&id) || number.trim().is_empty() || !seen.insert(id.clone()) { continue; }
        rows.push(json!({"id":id,"number":number,"name":as_text(&row["name"])}));
    }
    ensure!(!rows.is_empty(), "У этого аниме на AnimeLib пока нет серий.");
    Ok((name, cover, rows))
}

fn open_player(raw: &str) -> Option<Url> {
    let raw = raw.trim();
    let url = if raw.starts_with("//") { web_url(&format!("https:{raw}"))? } else { web_url(raw)? };
    (url.host_str().is_some_and(anime_host) && !lib(&url)).then_some(url)
}

fn native_source(row: &Value) -> Option<(u64, &str)> {
    let height = number(&row["quality"]).filter(|n| (1.0..=8640.).contains(n))? as u64;
    let href = row["href"].as_str()?.trim();
    if href.is_empty() || href.contains('\\') || href.chars().any(|c| c.is_control())
        || (href.split('/').next()?.contains(':') && web_url(href).is_none())
    { return None; }
    Some((height, href))
}

fn playable(player: &Value) -> bool {
    if player["player"] == "Kodik" {
        return player["src"].as_str().and_then(open_player).is_some();
    }
    player["video"]["quality"].as_array().is_some_and(|q| q.iter().any(|v| native_source(v).is_some()))
}

fn requested_quality(url: &Url, choice: &Value) -> u64 {
    number(&choice["quality"]).map(|n| n as u64)
        .or_else(|| url.fragment().and_then(|s| s.strip_prefix("q=")?.parse::<u64>().ok()))
        .filter(|n| (144..=1080).contains(n)).unwrap_or(1080)
}

fn quality_rank(height: u64, limit: u64) -> (u8, u64) {
    if height <= limit { (0, limit - height) } else { (1, height) }
}

pub(super) fn select<'a>(players: &'a [Value], team: &str, translation: &str) -> Option<&'a Value> {
    players.iter().filter(|player| playable(player)).min_by_key(|player| {
        let same_team = !team.is_empty() && as_text(&player["team"]["id"]) == team;
        let same_language = !translation.is_empty() && as_text(&player["translation_type"]["id"]) == translation;
        (!same_team, !same_language)
    })
}

pub(super) async fn inspect(client: &Client, raw: &str) -> Result<Value> {
    let Some(url) = web_url(raw).filter(|url| url.host_str().is_some_and(anime_host)) else {
        return Ok(json!({"kind": "other"}));
    };
    if !lib(&url) {
        let source = public_embed(client, &url, requested_quality(&url, &Value::Null)).await?;
        return Ok(json!({
            "kind": "anime", "site": "Kodik", "title": source.title, "cover": "",
            "episodes": [{"id": "kodik", "number": "1", "name": ""}],
            "episode": "kodik", "teams": [], "team": "", "translation": "", "qualities": source.qualities
        }));
    }
    let (title, cover, episodes) = catalog(client, slug(&url)?).await?;
    let wanted = field(&url, &Value::Null, "episode");
    let episode = episodes.iter().find(|row| row["id"] == wanted).unwrap_or(&episodes[0]);
    let details = api(client, "episodes", episode["id"].as_str(), &[]).await?;
    Ok(inspect_data(&url, &title, &cover, &episodes, episode, &details))
}

fn inspect_data(url: &Url, title: &str, cover: &str, episodes: &[Value], episode: &Value, details: &Value) -> Value {
    let players = details["players"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut seen = HashSet::new();
    let mut teams = Vec::<Value>::new();
    for player in players.iter().filter(|p| playable(p)) {
        let id = as_text(&player["team"]["id"]);
        let translation = as_text(&player["translation_type"]["id"]);
        if !seen.insert((id.clone(), translation.clone())) { continue; }
        teams.push(json!({"id": id, "name": player["team"]["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("Без названия"),
            "translation": translation, "kind": as_text(&player["translation_type"]["label"])}));
    }
    let player = select(players, &field(url, &Value::Null, "team"), &field(url, &Value::Null, "translation"))
        .unwrap_or(&Value::Null);
    json!({
        "kind": "anime", "site": "AnimeLib", "title": title, "cover": cover, "episodes": episodes,
        "episode": episode["id"], "teams": teams, "team": as_text(&player["team"]["id"]),
        "translation": as_text(&player["translation_type"]["id"]), "qualities": [1080, 720, 480, 360]
    })
}

fn entry(title: &str, mut source: Url, thumbnail: &str, quality: u64) -> Value {
    let fragment = (quality < 1080).then(|| format!("q={quality}"));
    source.set_fragment(fragment.as_deref());
    json!({"id": id(), "title": truncate(title, 200), "thumbnail": thumbnail, "sourceUrl": source.as_str(),
        "local": false, "hasAudio": true, "hasVideo": true, "anime": true, "duration": null})
}

pub(super) async fn list(client: &Client, url: &Url, choice: &Value) -> Result<Vec<Value>> {
    if !lib(url) {
        let quality = requested_quality(url, choice);
        let source = public_embed(client, url, quality).await?;
        return Ok(vec![entry(&source.title, url.clone(), "", quality)]);
    }
    let (title, cover, episodes) = catalog(client, slug(url)?).await?;
    selected_rows(url, choice, &title, &cover, &episodes)
}

fn selected_rows(url: &Url, choice: &Value, title: &str, cover: &str, episodes: &[Value]) -> Result<Vec<Value>> {
    ensure!(!episodes.is_empty(), "У этого аниме на AnimeLib пока нет серий.");
    let slug = slug(url)?;
    let quality = requested_quality(url, choice);
    let team = field(url, choice, "team");
    let translation = field(url, choice, "translation");
    let episode = field(url, choice, "episode");
    let first = episodes.iter().position(|row| row["id"] == episode).unwrap_or_default();
    let scope = choice["scope"].as_str().unwrap_or(if episode.is_empty() { "all" } else { "one" });
    let rows = match scope {
        "all" => &episodes[..],
        "from" => &episodes[first..],
        _ => &episodes[first..=first],
    };
    ensure!(rows.len() <= MAX_ITEMS, "Слишком много серий за раз. Добавьте по сезонам.");
    rows.iter().map(|row| {
        let mut link = Url::parse(&format!("https://animelib.org/ru/anime/{slug}/watch"))?;
        link.query_pairs_mut().append_pair("episode", &as_text(&row["id"]));
        if !team.is_empty() { link.query_pairs_mut().append_pair("team", &team); }
        if !translation.is_empty() { link.query_pairs_mut().append_pair("translation_type", &translation); }
        let mut name = format!("{title} — {} серия", as_text(&row["number"]));
        if let Some(s) = row["name"].as_str().filter(|s| !s.is_empty()) {
            name.push_str(". ");
            name.push_str(s);
        }
        Ok(entry(&name, link, cover, quality))
    }).collect()
}

struct PublicSource {
    title: String,
    url: String,
    qualities: Vec<u64>,
}

async fn public_embed(client: &Client, url: &Url, quality: u64) -> Result<PublicSource> {
    ensure!(open_player(url.as_str()).is_some(), "Неподдерживаемый плеер.");
    let html = page(client.get(url.clone())).await?;
    public_source(url, &String::from_utf8_lossy(&html), quality)
}

fn public_source(url: &Url, html: &str, quality: u64) -> Result<PublicSource> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>([^<]+)</title>").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<(?:source|video)\b[^>]*>").unwrap());
    static SOURCE: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r#"(?is)\ssrc\s*=\s*["']([^"']+)["']"#).unwrap());
    static HEIGHT: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r#"(?i)\s(?:label|res|height|(?:data-)?quality)\s*=\s*["']?(\d{3,4})p?(?:["'\s/>])"#).unwrap());
    let title = TITLE.captures(html).and_then(|m| m.get(1)).map(|m| m.as_str().trim())
        .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("kodik")).unwrap_or("Серия с Kodik");
    let mut qualities = Vec::new();
    let mut preferred: Option<((u8, u64), Url)> = None;
    for tag in TAG.find_iter(html).take(100) {
        let Some(src) = SOURCE.captures(tag.as_str()).and_then(|m| m.get(1)) else { continue; };
        let Ok(link) = url.join(&src.as_str().replace("&amp;", "&")) else { continue; };
        if web_url(link.as_str()).is_none() { continue; }
        let height = HEIGHT.captures(tag.as_str()).and_then(|m| m.get(1)?.as_str().parse::<u64>().ok())
            .filter(|n| (144..=8640).contains(n));
        if let Some(height) = height { qualities.push(height); }
        let rank = height.map(|h| quality_rank(h, quality)).unwrap_or((2,0));
        if preferred.as_ref().is_none_or(|(best, _)| rank < *best) { preferred = Some((rank,link)); }
    }
    let (_, link) = preferred.context("Плеер не опубликовал прямую ссылку на серию.")?;
    qualities.sort_unstable_by(|a, b| b.cmp(a));
    qualities.dedup();
    Ok(PublicSource { title:truncate(&title.replace("&amp;", "&"), 200), url:link.to_string(), qualities })
}

async fn video_server(client: &Client) -> Result<Url> {
    static SERVER: tokio::sync::Mutex<Option<(Instant, Url)>> = tokio::sync::Mutex::const_new(None);
    let mut cached = SERVER.lock().await;
    if let Some((at, url)) = cached.as_ref() && at.elapsed() < Duration::from_secs(300) {
        return Ok(url.clone());
    }
    let constants = api(client, "constants", None, &[("fields[]", "videoServers")]).await?;
    let list = constants["videoServers"].as_array().context("AnimeLib не отдал адрес видео.")?;
    let url = list.iter().filter_map(|s| Some((s["id"] != "main", web_url(s["url"].as_str()?)?)))
        .min_by_key(|p| p.0).map(|p| p.1).context("AnimeLib не отдал адрес видео.")?;
    *cached = Some((Instant::now(), url.clone()));
    Ok(url)
}

pub(super) async fn resolve(client: &Client, url: &Url) -> Result<String> {
    let max_quality = requested_quality(url, &Value::Null);
    if !lib(url) { return Ok(public_embed(client, url, max_quality).await?.url); }
    let episode = field(url, &Value::Null, "episode");
    ensure!(!episode.is_empty(), "В ссылке нет серии.");
    let details = api(client, "episodes", Some(&episode), &[]).await?;
    let players = details["players"].as_array().context("У этой серии нет доступного плеера.")?;
    let player = select(players, &field(url, &Value::Null, "team"), &field(url, &Value::Null, "translation"))
        .context("У этой серии нет доступного плеера.")?;
    if player["player"] == "Kodik" {
        let player_url = player["src"].as_str().and_then(open_player).context("Нет ссылки на плеер.")?;
        return Ok(public_embed(client, &player_url, max_quality).await?.url);
    }
    let quality = player["video"]["quality"].as_array().into_iter().flatten().filter_map(native_source)
        .min_by_key(|(height, _)| quality_rank(*height, max_quality)).context("AnimeLib не отдал адрес видео.")?;
    let server = video_server(client).await?;
    let media = server.join(quality.1.trim_start_matches('/'))?;
    ensure!(web_url(media.as_str()).is_some(), "Неверная ссылка на видео.");
    Ok(media.to_string())
}

/// Read timing tags only. Never count a sliding live window as the duration
/// of an episode, request a segment or follow a variant to a different host.
fn vod_duration(text: &str) -> Option<f64> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    if lines.next()? != "#EXTM3U" { return None; }
    let mut sum = 0.;
    let mut pending = None;
    for line in lines {
        if line == "#EXT-X-ENDLIST" {
            return (sum > 0. && pending.is_none()).then_some(sum);
        }
        if let Some(duration) = line.strip_prefix("#EXTINF:") {
            if pending.is_some() { return None; }
            let seconds = duration.split(',').next()?.trim().parse::<f64>().ok()?;
            if !seconds.is_finite() || !(0.0..=86400.).contains(&seconds) { return None; }
            pending = Some(seconds);
        } else if !line.is_empty() && !line.starts_with('#') {
            sum += pending.take()?;
        }
    }
    None
}

fn variant(base: &Url, text: &str) -> Option<Url> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    if lines.next()? != "#EXTM3U" { return None; }
    let mut uri = false;
    for line in lines {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            uri = true;
        } else if uri && !line.is_empty() && !line.starts_with('#') {
            uri = false;
            if let Ok(url) = base.join(line)
                && url.origin() == base.origin() && url != *base && web_url(url.as_str()).is_some()
                && url.path().to_ascii_lowercase().ends_with(".m3u8")
            { return Some(url); }
        }
    }
    None
}

pub(super) async fn hls_duration(client: &Client, url: &Url) -> Option<f64> {
    const LIMIT: usize = 512 * 1024;
    let first = super::sources::bounded_page(client.get(url.clone()), LIMIT).await.ok()?;
    let text = std::str::from_utf8(&first).ok()?;
    if let Some(duration) = vod_duration(text) { return Some(duration); }
    let nested = variant(url, text)?;
    let list = super::sources::bounded_page(client.get(nested), LIMIT).await.ok()?;
    vod_duration(std::str::from_utf8(&list).ok()?)
}

pub(super) async fn check(client: &Client) -> Value {
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let _ = video_server(client).await?;
        let (_, _, episodes) = catalog(client, "246--bleach-anime").await?;
        let episode = api(client, "episodes", episodes[0]["id"].as_str(), &[]).await?;
        let players = episode["players"].as_array().context("Неверная форма списка плееров.")?;
        let link = players.iter().find(|p| p["player"] == "Kodik").and_then(|p| p["src"].as_str());
        let Some(link) = link else { return Ok::<_, anyhow::Error>(None); };
        let url = Url::parse("https://animelib.org/")?.join(link)?;
        Ok(Some(public_embed(client, &url, 1080).await.is_ok()))
    }).await;
    let (animelib, kodik, message) = match result {
        Ok(Ok(Some(true))) => (Some(true), Some(true), "Аниме-сайты отвечают как ожидалось."),
        Ok(Ok(Some(false))) => (Some(true), Some(false), "Kodik не отдал открытую ссылку на поток."),
        Ok(Ok(None)) => (Some(true), None, "В проверяемой серии нет плеера Kodik."),
        Ok(Err(_)) => (Some(false), None, "AnimeLib не отдал каталог серий."),
        Err(_) => (None, None, "Сайт не ответил за отведённое время."),
    };
    let stamp = |ok: Option<bool>| json!({"ok": ok, "checkedAt": chrono::Utc::now().timestamp_millis(),
        "error": if ok == Some(true) { "" } else { message }});
    json!({"animelib": stamp(animelib), "kodik": stamp(kodik), "message": message})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_timing_uses_complete_vod_only_and_never_treats_live_or_master_windows_as_episodes() {
        let list = "\u{feff}#EXTM3U\r\n#EXTINF:4.004,One\r\na.ts\r\n#EXT-X-DISCONTINUITY\r\n#EXTINF:1.75,\r\nb.ts\r\n";
        assert_eq!(vod_duration(list), None);
        let complete = format!("{list}#EXT-X-ENDLIST\n");
        assert!((vod_duration(&complete).unwrap() - 5.754).abs() < 1e-8);
        for invalid in [
            "#EXTM3U\n#EXTINF:NaN,\na.ts\n#EXT-X-ENDLIST",
            "#EXTM3U\n#EXTINF:1,\n#EXT-X-ENDLIST",
            "#EXTM3U\n#EXTINF:-1,\na.ts\n#EXT-X-ENDLIST",
            "#EXTM3U\n#EXTINF:3,\na.ts\n#EXTINF:3,\n#EXT-X-ENDLIST",
        ] { assert!(vod_duration(invalid).is_none()); }
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4000\nhttps://other.invalid/file.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nlow/list.m3u8?x=1\n";
        let base = Url::parse("https://example.invalid/path/main.m3u8").unwrap();
        assert_eq!(variant(&base, master).unwrap().as_str(), "https://example.invalid/path/low/list.m3u8?x=1");
        assert!(vod_duration(master).is_none());
        assert!(variant(&base, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nfile:///playlist.m3u8").is_none());
        assert!(variant(&base, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nsegment.m4s").is_none());
    }

    #[test]
    fn inspect_and_add_retain_episode_voice_quality_scope_and_distinct_ids() {
        let (title, cover, episodes) = catalog_data(&json!({
            "rus_name":"Сериал","name":"Fallback","cover":{"default":"https://example.invalid/cover.png"}
        }), &json!([
            null, {"number":1}, {"id":41,"number":"1","name":"Начало"},
            {"id":42,"number":2}, {"id":"42","number":"2"}, {"id":"bad/43","number":3},
            {"id":"43","number":"3.5","name":"Финал"}
        ])).unwrap();
        assert_eq!(title, "Сериал");
        assert_eq!(episodes.len(), 3);
        let url = Url::parse("https://anilib.me/ru/anime/fixture/watch?episode=42&team=7&translation_type=2#q=480").unwrap();
        let details = json!({"players":[
            {"player":"Kodik","src":"","team":{"id":7}},
            {"team":{"id":7},"translation_type":{"id":2},"video":{"quality":[{}]}},
            {"team":{"id":9},"translation_type":{"id":2},"video":{"quality":[{"quality":720,"href":"first.mp4"}]}},
            {"team":{"id":7,"name":"Voice"},"translation_type":{"id":2,"label":"Dub"},
                "video":{"quality":[{"quality":"480","href":"/second.mp4"}]}},
            {"player":"Kodik","src":"//kodik.info/fixture","team":{"id":7},"translation_type":{"id":2}},
            {"player":"Kodik","src":"//example.invalid/fixture","team":{"id":42},"translation_type":{"id":2}}
        ]});
        let view = inspect_data(&url, &title, &cover, &episodes, &episodes[1], &details);
        assert_eq!(view["teams"].as_array().unwrap().len(), 2);
        assert_eq!(view["teams"][1], json!({"id":"7","name":"Voice","translation":"2","kind":"Dub"}));
        assert_eq!(view["episode"], "42");
        assert_eq!(view["team"], "7");
        assert_eq!(view["translation"], "2");
        assert_eq!(select(details["players"].as_array().unwrap(), "", "").unwrap()["team"]["id"], 9);
        let one = selected_rows(&url, &Value::Null, &title, &cover, &episodes).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["sourceUrl"], "https://animelib.org/ru/anime/fixture/watch?episode=42&team=7&translation_type=2#q=480");
        assert_eq!(one[0]["thumbnail"], cover);
        assert_eq!(one[0]["title"], "Сериал — 2 серия");
        let from = selected_rows(&url, &json!({"scope":"from","team":"9","quality":1080}), &title, &cover, &episodes).unwrap();
        assert_eq!(from.len(), 2);
        assert_eq!(from[1]["title"], "Сериал — 3.5 серия. Финал");
        assert_eq!(from[1]["sourceUrl"], "https://animelib.org/ru/anime/fixture/watch?episode=43&team=9&translation_type=2");
        assert_ne!(from[0]["id"], from[1]["id"]);
        let all = selected_rows(&url, &json!({"scope":"all","translation":3,"quality":720}), &title, &cover, &episodes).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0]["sourceUrl"], "https://animelib.org/ru/anime/fixture/watch?episode=41&team=7&translation_type=3#q=720");
        assert!(selected_rows(&url, &Value::Null, &title, &cover, &[]).is_err());
    }

    #[test]
    fn open_player_sources_advertise_only_valid_public_resolutions() {
        let url = Url::parse("https://kodik.info/fixture/player").unwrap();
        let html = r#"<title>Title &amp; text</title>
            <video src="blob:fixture"></video>
            <source label="720p" src="/movie.mp4?a=1&amp;b=2">
            <source src="https://example.invalid/hd.m3u8" data-quality="1080">
            <source src="low.mp4" res='360'>
            <source src='other.mp4' height="720">
            <source src="file:///not-media" res="480">
            <source data-src="ignored.mp4" data-quality="600">"#;
        let result = public_source(&url, html, 720).unwrap();
        assert_eq!(result.title, "Title & text");
        assert_eq!(result.qualities, vec![1080,720,360]);
        assert_eq!(result.url, "https://kodik.info/movie.mp4?a=1&b=2");
        assert_eq!(public_source(&url, html, 480).unwrap().url, "https://kodik.info/fixture/low.mp4");
        assert_eq!(public_source(&url, html, 144).unwrap().url, "https://kodik.info/fixture/low.mp4");
        assert_eq!(public_source(&url, html, 1080).unwrap().url, "https://example.invalid/hd.m3u8");
        assert!(public_source(&url, "<script>hidden</script>", 720).is_err());
        assert!(native_source(&json!({"href":"file:///bad","quality":"480"})).is_none());
        assert!(native_source(&json!({"href":"","quality":"720"})).is_none());
    }
}
