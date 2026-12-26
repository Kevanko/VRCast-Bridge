//! Queue interchange and validation. Local files can disappear with a removable drive.

use super::config::{number, truncate};
use super::storage::{id, now};
use anyhow::{Result, ensure};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use url::Url;

pub(super) const MAX_ITEMS: usize = 2000;

#[derive(Default)]
pub(super) struct PlaybackChange {
    pub sources: bool,
    pub selection: bool,
    pub availability: bool,
}

/// Compute once on the blocking writer, never in the render or event loop.
/// A metadata-only repair can reuse both the ordered source hashes and
/// the cache view. Resolve a local track match again if its inputs change.
pub(super) fn playback_change(
    before: &std::sync::Arc<Vec<Value>>, after: &std::sync::Arc<Vec<Value>>,
) -> PlaybackChange {
    if std::sync::Arc::ptr_eq(before, after) { return PlaybackChange::default(); }
    let replaced = || PlaybackChange { sources: true, selection: true, availability: true };
    if before.len() != after.len() { return replaced(); }
    let mut change = PlaybackChange::default();
    let mut matching_input = false;
    for (a, b) in before.iter().zip(after.iter()) {
        if a["id"] != b["id"] || a["sourceUrl"] != b["sourceUrl"] || (a["local"] == true) != (b["local"] == true) {
            return replaced();
        }
        if change.selection { continue; }
        if a == b { continue; }
        change.selection = ["audioTrack", "subtitle", "subStyle", "foundUrl", "search"].iter()
            .any(|k| a[*k] != b[*k])
            || ["direct", "anime", "live"].iter().any(|k| (a[*k] == true) != (b[*k] == true));
        change.availability |= ["missing", "unavailable"].iter().any(|k| (a[*k] == true) != (b[*k] == true))
            || ["hasAudio", "hasVideo"].iter().any(|k| (a[*k] == false) != (b[*k] == false));
        matching_input |= (a["local"] == true && (a["title"] != b["title"] || a["duration"] != b["duration"]))
            || (a["search"].is_string() && a["duration"] != b["duration"]);
    }
    if matching_input && after.iter().any(|row| row["search"].is_string() && row["foundUrl"].is_null()) {
        change.availability = true;
    }
    change
}
pub(super) const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "ts", "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus",
];

pub(super) fn media_file(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext|
        MEDIA_EXTENSIONS.iter().any(|entry| entry.eq_ignore_ascii_case(ext)))
}

pub(super) fn web_url(raw: &str) -> Option<Url> {
    if raw.chars().any(|ch| ch.is_control()) || raw.contains('\\')
        || !raw.split_once("://").is_some_and(|(scheme, rest)|
            !rest.starts_with('/') && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")))
    {
        return None;
    }
    Url::parse(raw).ok().filter(|url| matches!(url.scheme(), "http" | "https")
        && url.has_host() && url.username().is_empty() && url.password().is_none())
}

/// Legacy lists and recovery files may keep a local file URL even after
/// the same active row was normalized to a filesystem path. Compare both
/// spellings without looking up an offline drive or expanding cleanup scope.
pub(super) fn reference_key(source: &str) -> PathBuf {
    if source.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("file://"))
        && let Some(path) = local_path(source)
    {
        return super::storage::file_key(&path);
    }
    super::storage::file_key(Path::new(source))
}

/// Only used for a trusted local picker or a row explicitly marked local.
/// A URL pasted into the network endpoint must never open a desktop file.
pub(super) fn local_path(raw: &str) -> Option<PathBuf> {
    if raw.trim().is_empty() || raw.contains('\0') { return None; }
    let path = if raw.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("file://")) {
        let uri = Url::parse(raw).ok()?;
        if uri.query().is_some() || uri.fragment().is_some() { return None; }
        uri.to_file_path().ok()?
    } else {
        if !Path::new(raw).is_absolute() && Url::parse(raw).is_ok() { return None; }
        std::path::absolute(raw).ok()?
    };
    if !path.is_absolute() || path.to_str()?.contains('\0') { return None; }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(prefix)) = path.components().next() else { return None };
        if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_))
            || path.components().any(|part| matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            return None;
        }
    }
    Some(path)
}

pub(super) fn anime_host(host: &str) -> bool {
    [
        "animelib.org", "animelib.me", "anilib.me", "kodik.com", "kodik.info",
        "kodik.cc", "kodik.biz", "kodikplayer.com", "kodikplayer.info",
        "kodikplayer.cc", "kodikplayer.biz", "aniqit.com",
    ].iter().any(|domain| host == *domain || host.strip_suffix(*domain).is_some_and(|s| s.ends_with('.')))
}

pub(super) fn thumb_file(data: &Path, thumb: &str) -> Option<PathBuf> {
    let name = thumb.strip_prefix("/thumbs/")?.split(['?', '#']).next()?;
    let name = percent_decode_str(name).decode_utf8().ok()?;
    if name.is_empty() || name.len() > 200 || name.starts_with('.')
        || name.contains(['/', '\\', ':', '\0'])
    {
        return None;
    }
    let ext = name.rsplit_once('.')?.1;
    if !["jpg", "jpeg", "webp", "png"].iter().any(|s| s.eq_ignore_ascii_case(ext)) {
        return None;
    }
    Some(data.join("thumbs").join(name.as_ref()))
}

pub(super) fn valid_thumb(data: &Path, thumb: &str) -> bool {
    web_url(thumb).is_some()
        || thumb_file(data, thumb).is_some_and(|path| path.symlink_metadata().is_ok_and(|m| m.is_file()))
}

pub(super) fn safe_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 128 &&
        raw.bytes().all(|n| n.is_ascii_alphanumeric() || matches!(n, b'-' | b'_'))
}

pub(super) fn valid_style(value: &Value) -> bool {
    matches!(value.as_str(), Some("small" | "normal" | "large"))
}

pub(super) fn valid_loop(value: &Value) -> bool {
    matches!(value.as_str(), Some("one" | "once" | "all"))
}

pub(super) fn normalize(raw: &Value, fresh: bool) -> Option<Value> {
    normalize_item(raw, fresh, &mut super::storage::DriveKinds::default())
}

fn normalize_item(raw: &Value, fresh: bool, drives: &mut super::storage::DriveKinds) -> Option<Value> {
    let source = raw["sourceUrl"].as_str()?.trim();
    if source.is_empty() || source.contains('\0') {
        return None;
    }
    let local = raw["local"] == true;
    let (source, filename, missing, anime) = if local {
        let path = local_path(source)?;
        // A sleeping network share can block stat() for tens of seconds
        // per row. Only reconnect on an explicit playback request.
        let missing = if drives.network(&path) {
            raw["missing"] == true
        } else {
            match path.metadata() {
                Ok(meta) if !meta.is_file() => return None,
                Ok(_) => false,
                Err(_) => true,
            }
        };
        let filename = path.file_name()?.to_string_lossy().to_string();
        (path.to_str()?.to_owned(), filename, missing, false)
    } else {
        let url = web_url(source)?;
        let anime = url.host_str().is_some_and(anime_host);
        (source.to_owned(), source.to_owned(), false, anime)
    };
    let entry_id = raw["id"].as_str().filter(|s| !fresh && safe_id(s)).map(str::to_owned).unwrap_or_else(id);
    let title = raw["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(&filename);
    let duration = number(&raw["duration"]).filter(|n| *n > 0.);
    let thumbnail = raw["thumbnail"].as_str().filter(|s|
        web_url(s).is_some() || (!fresh && thumb_file(Path::new(""), s).is_some())).unwrap_or("");
    let mut entry = json!({
        "id": entry_id, "sourceUrl": source, "title": truncate(title, 500),
        "thumbnail": truncate(thumbnail, 2000), "duration": duration,
        "local": local, "anime": anime || raw["anime"] == true,
        "direct": raw["direct"] == true, "live": raw["live"] == true,
        "hasVideo": raw["hasVideo"] != false, "hasAudio": raw["hasAudio"] != false,
        "videoCodec": raw["videoCodec"].as_str().unwrap_or(""),
        "audioCodec": raw["audioCodec"].as_str().unwrap_or(""),
        "unavailable": missing || (raw["unavailable"] == true && raw["missing"] != true),
        "probed": raw["probed"] == true, "missing": missing
    });
    if !fresh && local && raw["hasPicture"].is_boolean() {
        entry["hasPicture"] = raw["hasPicture"].clone();
    }
    if let Some(q) = raw["search"].as_str().filter(|s| !s.is_empty()) {
        entry["search"] = json!(truncate(q, 300));
    }
    if let Some(link) = raw["foundUrl"].as_str().filter(|s| web_url(s).is_some()) {
        entry["foundUrl"] = json!(link);
    }
    if let Some(track) = number(&raw["audioTrack"]).filter(|n| (1.0..64.0).contains(n)) {
        entry["audioTrack"] = json!(track.floor() as u8);
    }
    if valid_style(&raw["subStyle"]) {
        entry["subStyle"] = raw["subStyle"].clone();
    }
    for key in ["audioTracks", "subTracks"] {
        if let Some(list) = raw[key].as_array() {
            entry[key] = Value::Array(list.iter().take(64).filter(|t| t.is_object()).cloned().collect());
        }
    }
    let sub = &raw["subtitle"];
    if local && sub["kind"] == "embedded" && sub["index"].as_u64().is_some_and(|n| n < 64) {
        entry["subtitle"] = json!({"kind": "embedded", "index": sub["index"]});
        if sub["bitmap"] == true {
            entry["subtitle"]["bitmap"] = json!(true);
        }
    } else if !fresh && sub["kind"] == "external"
        && let Some(path) = sub["path"].as_str().filter(|s| !s.is_empty())
    {
        // A saved picker choice is checked again at playback. A fresh export
        // does not contain local subtitle paths and cannot import arbitrary ones.
        entry["subtitle"] = json!({"kind": "external", "path": path});
    }
    Some(entry)
}

/// The JSON parser already allocated a row vector for a saved collection.
/// Reuse its capacity and release each old row as soon as its normalized
/// replacement is ready, rather than holding two complete 10k-item lists.
pub(super) fn restore_owned(mut rows: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::with_capacity(rows.len());
    let mut drives = super::storage::DriveKinds::default();
    rows.retain_mut(|raw| {
        let Some(mut item) = normalize_item(raw, false, &mut drives) else { return false; };
        if !seen.insert(item["id"].as_str().unwrap_or_default().to_owned()) {
            item["id"] = json!(id());
        }
        *raw = item;
        true
    });
    rows
}

pub(super) fn normalize_list(items: &[Value], fresh: bool) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut drives = super::storage::DriveKinds::default();
    // Untrusted imports stop once the first overflow is known. Existing
    // profiles from versions without a limit retain every valid entry.
    let limit = if fresh { MAX_ITEMS + 1 } else { usize::MAX };
    items.iter().filter_map(|raw| {
        let mut item = normalize_item(raw, fresh, &mut drives)?;
        if !seen.insert(item["id"].as_str()?.to_owned()) {
            item["id"] = json!(id());
        }
        Some(item)
    }).take(limit).collect()
}

pub(super) fn with_extensions(mut prior: Value, doc: &Value) -> Option<Value> {
    let mut extra = std::collections::HashMap::new();
    for row in prior["items"].as_array_mut()? {
        let Some(fields) = row.as_object_mut() else { continue };
        let Some(id) = fields.remove("id").and_then(|v| v.as_str().map(str::to_owned)) else { continue };
        let source = fields.remove("sourceUrl")?;
        fields.retain(|name, _| !matches!(name.as_str(),
            "title" | "thumbnail" | "duration" | "local" | "hasVideo" | "hasAudio" | "hasPicture" |
            "videoCodec" | "audioCodec" | "unavailable" | "probed" | "missing" |
            "direct" | "live" | "anime" | "search" | "foundUrl" | "audioTrack" |
            "subtitle" | "subStyle" | "audioTracks" | "subTracks"));
        if !fields.is_empty() { extra.insert(id, (source, std::mem::take(fields))); }
    }
    if extra.is_empty() { return None; }
    let mut saved = doc.clone();
    for row in saved["items"].as_array_mut()? {
        if let Some((source, fields)) = row["id"].as_str().and_then(|id| extra.remove(id))
            && source == row["sourceUrl"]
        {
            row.as_object_mut()?.extend(fields);
        }
    }
    Some(saved)
}

pub(super) fn imported(body: &Value) -> Result<Vec<Value>> {
    let raw = body.as_array().or_else(|| body["items"].as_array())
        .ok_or_else(|| anyhow::anyhow!("В файле нет списка роликов. Нужен файл, сохранённый кнопкой «Экспорт»."))?;
    let restored = normalize_list(raw, true);
    ensure!(!restored.is_empty(), "В файле не нашлось подходящих роликов.");
    ensure!(restored.len() <= MAX_ITEMS, "Слишком много роликов в файле. Максимум {MAX_ITEMS}.");
    Ok(restored)
}

pub(super) fn export(queue: &[Value]) -> Value {
    let items = queue.iter().map(|item| {
        let mut fields = serde_json::Map::new();
        for field in [
            "title", "sourceUrl", "duration", "thumbnail", "local", "hasVideo", "hasAudio",
            "direct", "live", "anime", "search", "foundUrl",
        ] {
            if let Some(value) = item.get(field) {
                fields.insert(field.to_owned(), value.clone());
            }
        }
        Value::Object(fields)
    }).collect::<Vec<_>>();
    json!({"app": "VRCast Bridge", "kind": "queue", "version": 1, "exportedAt": now(), "items": items})
}

pub(super) fn position(queue: &[Value], id: &str) -> Result<usize> {
    queue.iter().position(|item| item["id"] == id)
        .ok_or_else(|| anyhow::anyhow!("Ролик не найден в очереди."))
}

/// Visit each candidate at most once. If a collection was switched while
/// the old item was playing, the new list always starts at its first row.
pub(super) fn successors<'a>(
    rows: &'a [Value], current: &str, mode: &Value,
) -> impl Iterator<Item = &'a Value> + use<'a> {
    let start = rows.iter().position(|row| row["id"] == current)
        .map_or(0, |at| if mode == "one" { at } else { at + 1 });
    let wrap = if mode == "all" { start } else { 0 };
    rows[start..].iter().chain(rows[..wrap].iter())
}
