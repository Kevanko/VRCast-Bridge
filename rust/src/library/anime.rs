//! Episode catalogues, voice tracks and publicly exposed media sources.

use super::config::{number, truncate};
use super::queue::{MAX_ITEMS, anime_host, web_url};
use super::sources::page;
use super::storage::id;
use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Duration;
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
    let info = info.unwrap_or_default();
    let name = ["rus_name", "name", "eng_name"].iter().find_map(|k| info[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("Аниме").to_owned();
    let cover = info["cover"]["default"].as_str().filter(|s| web_url(s).is_some()).unwrap_or_default().to_owned();
    let episodes = episodes?;
    let rows = episodes.as_array().into_iter().flatten().filter(|row| !row["id"].is_null() && !row["number"].is_null())
        .map(|row| json!({"id": as_text(&row["id"]), "number": as_text(&row["number"]), "name": as_text(&row["name"])}))
        .collect::<Vec<_>>();
    ensure!(!rows.is_empty(), "У этого аниме на AnimeLib пока нет серий.");
    Ok((name, cover, rows))
}

fn playable(player: &Value) -> bool {
    (player["player"] == "Kodik" && player["src"].is_string())
        || player["video"]["quality"].as_array().is_some_and(|q| !q.is_empty())
}

pub(super) fn select<'a>(players: &'a [Value], team: &str, translation: &str) -> Option<&'a Value> {
    players.iter().filter(|player| playable(player)).min_by_key(|player| {
        let same_team = as_text(&player["team"]["id"]) == team;
        let same_language = as_text(&player["translation_type"]["id"]) == translation;
        (!same_team, !same_language)
    })
}

pub(super) async fn inspect(client: &Client, raw: &str) -> Result<Value> {
    let Some(url) = web_url(raw).filter(|url| url.host_str().is_some_and(anime_host)) else {
        return Ok(json!({"kind": "other"}));
    };
    if !lib(&url) {
        let (title, _) = public_embed(client, &url).await?;
        return Ok(json!({
            "kind": "anime", "site": "Kodik", "title": title, "cover": "",
            "episodes": [{"id": "kodik", "number": "1", "name": ""}],
            "episode": "kodik", "teams": [], "team": "", "translation": "", "qualities": [1080, 720, 480, 360]
        }));
    }
    let (title, cover, episodes) = catalog(client, slug(&url)?).await?;
    let wanted = field(&url, &Value::Null, "episode");
    let episode = episodes.iter().find(|row| row["id"] == wanted).unwrap_or(&episodes[0]);
    let details = api(client, "episodes", episode["id"].as_str(), &[]).await?;
    let players = details["players"].as_array().context("Нет плееров для выбранной серии.")?;
    let mut teams = Vec::<Value>::new();
    for player in players.iter().filter(|p| playable(p)) {
        let id = as_text(&player["team"]["id"]);
        let translation = as_text(&player["translation_type"]["id"]);
        if teams.iter().any(|t| t["id"] == id && t["translation"] == translation) { continue; }
        teams.push(json!({"id": id, "name": player["team"]["name"].as_str().unwrap_or("Без названия"),
            "translation": translation, "kind": as_text(&player["translation_type"]["label"])}));
    }
    let player = select(players, &field(&url, &Value::Null, "team"), &field(&url, &Value::Null, "translation"))
        .unwrap_or(&Value::Null);
    Ok(json!({
        "kind": "anime", "site": "AnimeLib", "title": title, "cover": cover, "episodes": episodes,
        "episode": episode["id"], "teams": teams, "team": as_text(&player["team"]["id"]),
        "translation": as_text(&player["translation_type"]["id"]), "qualities": [1080, 720, 480, 360]
    }))
}

pub(super) async fn list(client: &Client, url: &Url, choice: &Value) -> Result<Vec<Value>> {
    let quality = number(&choice["quality"]).filter(|n| (144.0..1080.0).contains(n)).map(|n| format!("q={}", n as u64));
    let entry = |title: &str, mut source: Url, thumbnail: &str| {
        source.set_fragment(quality.as_deref());
        json!({"id": id(), "title": truncate(title, 200), "thumbnail": thumbnail, "sourceUrl": source.as_str(),
            "local": false, "hasAudio": true, "hasVideo": true, "anime": true, "duration": null})
    };
    if !lib(url) {
        let (title, _) = public_embed(client, url).await?;
        return Ok(vec![entry(&title, url.clone(), "")]);
    }
    let slug = slug(url)?;
    let (title, cover, episodes) = catalog(client, slug).await?;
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
        Ok(entry(&name, link, &cover))
    }).collect()
}

async fn public_embed(client: &Client, url: &Url) -> Result<(String, String)> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>([^<]+)</title>").unwrap());
    static SOURCE: LazyLock<Regex> = LazyLock::new(||
        Regex::new(r#"(?is)<(?:source|video)\b[^>]*\bsrc=["']([^"']+)["']"#).unwrap());
    ensure!(url.host_str().is_some_and(anime_host), "Неподдерживаемый плеер.");
    let html = page(client.get(url.clone())).await?;
    let html = String::from_utf8_lossy(&html);
    let title = TITLE.captures(&html).and_then(|m| m.get(1)).map(|m| m.as_str().trim()).unwrap_or("Серия с Kodik");
    let src = SOURCE.captures(&html).and_then(|m| m.get(1)).map(|m| m.as_str())
        .context("Плеер не опубликовал прямую ссылку на серию.")?;
    let link = url.join(&src.replace("&amp;", "&"))?;
    ensure!(web_url(link.as_str()).is_some(), "Нет доступной ссылки на серию.");
    Ok((truncate(title, 200), link.to_string()))
}

async fn video_server(client: &Client) -> Result<Url> {
    let constants = api(client, "constants", None, &[("fields[]", "videoServers")]).await?;
    let list = constants["videoServers"].as_array().context("AnimeLib не отдал адрес видео.")?;
    list.iter().filter_map(|s| Some((s["id"] != "main", web_url(s["url"].as_str()?)?)))
        .min_by_key(|p| p.0).map(|p| p.1).context("AnimeLib не отдал адрес видео.")
}

pub(super) async fn resolve(client: &Client, url: &Url) -> Result<String> {
    if !lib(url) { return Ok(public_embed(client, url).await?.1); }
    let episode = field(url, &Value::Null, "episode");
    ensure!(!episode.is_empty(), "В ссылке нет серии.");
    let details = api(client, "episodes", Some(&episode), &[]).await?;
    let players = details["players"].as_array().context("У этой серии нет доступного плеера.")?;
    let player = select(players, &field(url, &Value::Null, "team"), &field(url, &Value::Null, "translation"))
        .context("У этой серии нет доступного плеера.")?;
    if player["player"] == "Kodik" {
        let player_url = url.join(player["src"].as_str().context("Нет ссылки на плеер.")?)?;
        return Ok(public_embed(client, &player_url).await?.1);
    }
    let max_quality = url.fragment().and_then(|s| s.strip_prefix("q=")?.parse::<u64>().ok()).unwrap_or(1080);
    let quality = player["video"]["quality"].as_array().into_iter().flatten().filter_map(|q| {
        Some((number(&q["quality"])? as u64, q["href"].as_str()?))
    }).min_by_key(|(height, _)| {
        if *height <= max_quality { (0, max_quality - height) } else { (1, *height) }
    }).context("AnimeLib не отдал адрес видео.")?;
    let server = video_server(client).await?;
    let media = server.join(quality.1.trim_start_matches('/'))?;
    ensure!(web_url(media.as_str()).is_some(), "Неверная ссылка на видео.");
    Ok(media.to_string())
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
        Ok(Some(public_embed(client, &url).await.is_ok()))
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
