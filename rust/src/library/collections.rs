//! Collection index and per-list files compatible with VRCast Bridge 0.62.x.
//! All mutations run on one blocking writer. A failed disk write must never
//! advance the active list, reorder playback or drop a source file.

use super::config::{number, truncate};
use super::queue::{MAX_ITEMS, restore_owned, valid_loop, valid_thumb};
use super::recovery::Recovery;
use super::storage::{id, now, suffixed};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

const MAX_COLLECTIONS: usize = 200;
const MAX_NAME: usize = 60;
const DEFAULT_NAME: &str = "Основная";

pub(super) fn clean_name(raw: &str) -> Result<String> {
    let name = raw.replace(|ch: char| ch.is_control() || ch == '\u{feff}', " ")
        .split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(!name.is_empty(), "Введите название коллекции.");
    ensure!(name.encode_utf16().count() <= MAX_NAME, "Название длиннее {MAX_NAME} символов.");
    Ok(name)
}

pub(super) fn valid_id(raw: &str) -> bool {
    raw.len() == 36 && Uuid::parse_str(raw).is_ok_and(|value| value.to_string() == raw)
}

fn good_item(item: &Value) -> bool {
    item["sourceUrl"].as_str().is_some_and(|s| !s.trim().is_empty())
}

fn signature(items: &[Value]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for item in items.iter().filter(|v| good_item(v)) {
        let bytes = item["sourceUrl"].as_str().unwrap_or_default().as_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    hash.finalize().into()
}

fn iso(value: &Value) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(time.to_utc().to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn duration(items: &[Value]) -> Option<u64> {
    let seconds: f64 = items.iter().filter_map(|v| number(&v["duration"])).filter(|n| *n > 0.0).sum();
    (seconds > 0.).then(|| seconds.round() as u64)
}

fn cover(data: &Path, items: &[Value]) -> Option<String> {
    items.iter().take(12).filter_map(|v| v["thumbnail"].as_str())
        .find(|url| valid_thumb(data, url)).map(str::to_owned)
}

fn build(name: String, items: Vec<Value>, mode: &Value) -> Value {
    let stamp = now();
    let mut doc = json!({"id": id(), "name": name, "createdAt": stamp, "updatedAt": stamp});
    doc["items"] = Value::Array(items);
    if valid_loop(mode) {
        doc["loopMode"] = mode.clone();
    }
    doc
}

fn read_doc(path: &Path, id: &str, recovery: &Recovery) -> Result<Option<Value>> {
    let Some(mut doc) = recovery.read(path)? else { return Ok(None) };
    if doc["id"] != id || !doc["name"].is_string() {
        recovery.quarantine(path)?;
        return Ok(None);
    }
    if let Some(items) = doc["items"].as_array_mut() {
        items.retain(good_item);
    } else {
        doc["items"] = json!([]);
    }
    Ok(Some(doc))
}

fn pending_doc(path: &Path, id: &str, recovery: &Recovery) -> Result<Option<Value>> {
    recovery.pending(path, 64 << 20, |doc| {
        doc["id"] == id
            && doc["name"].as_str().is_some_and(|name| clean_name(name).is_ok())
            && doc["items"].as_array().is_some_and(|items| items.iter().all(good_item))
    })
}

fn pending_index(doc: &Value) -> bool {
    let Some(order) = doc["order"].as_array() else { return false; };
    let Some(active) = doc["active"].as_str() else { return false; };
    let mut seen = HashSet::new();
    order.len() <= MAX_COLLECTIONS
        && order.iter().all(|id| id.as_str().is_some_and(|id| valid_id(id) && seen.insert(id)))
        && seen.contains(active)
}

fn items(doc: &Value) -> &[Value] {
    doc["items"].as_array().map(Vec::as_slice).unwrap_or_default()
}

#[derive(Default)]
struct Episode {
    duration: Option<f64>,
    thumbnail: Option<String>,
}

/// 0.62.x saved supplementary episode information separately from the
/// lists. A stale or broken cache is disposable; never move, rewrite or
/// quarantine it while opening an otherwise healthy profile.
fn legacy_episodes(data: &Path) -> Option<HashMap<String, Episode>> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let path = data.join("media-info.json");
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT { return None; }
    let mut bytes = vec![];
    fs::File::open(path).ok()?.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT { return None; }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let json: Value = serde_json::from_slice(bytes).ok()?;
    let mut map = HashMap::new();
    for (url, entry) in json.as_object()? {
        let duration = number(&entry["duration"]).filter(|n| *n > 0.);
        let thumbnail = entry["thumbnail"].as_str().filter(|s| !s.is_empty() && s.len() <= 2000)
            .map(str::to_owned);
        if duration.is_some() || thumbnail.is_some() {
            map.insert(url.clone(), Episode { duration, thumbnail });
        }
    }
    Some(map)
}

#[derive(Clone)]
struct Entry {
    id: String,
    name: String,
    count: usize,
    duration: Option<u64>,
    cover: Option<String>,
    // Retain future fields when updating a list in an older version.
    fields: Value,
}

// Inactive lists need only three row fields for their menu. Skip titles,
// tracks and other nested data while parsing. Keep all document-level
// extensions so activation and the next save retain forward compatibility.
#[derive(Deserialize)]
struct InactiveDocument {
    items: Vec<InactiveItem>,
    #[serde(flatten)]
    fields: serde_json::Map<String, Value>,
}

#[derive(Deserialize)]
struct InactiveItem {
    #[serde(rename = "sourceUrl")]
    source: Option<String>,
    thumbnail: Option<String>,
    #[serde(default)]
    duration: Value,
}

// A repeat or title edit must not reconstruct the queue from its public,
// normalized representation. Read the actual saved header on every edit,
// and copy the validated JSON array into the atomic writer byte-for-byte.
#[derive(Deserialize, Serialize)]
struct ListHeader<'a> {
    #[serde(flatten)]
    fields: serde_json::Map<String, Value>,
    #[serde(borrow)]
    items: &'a RawValue,
}

fn read_header<'a>(bytes: &'a [u8], id: &str) -> Option<ListHeader<'a>> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let doc: ListHeader<'a> = serde_json::from_slice(bytes).ok()?;
    if doc.fields.get("id")? != id || !doc.fields.get("name")?.is_string()
        || !doc.items.get().starts_with('[') { return None; }
    Some(doc)
}

impl Entry {
    fn read_inactive(data: &Path, path: &Path, expected: &str) -> Option<Self> {
        let bytes = super::storage::profile_hint(path, 64 << 20)?;
        let raw = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        let InactiveDocument { items, fields } = serde_json::from_slice(raw).ok()?;
        let fields = Value::Object(fields);
        if fields["id"] != expected { return None; }
        let name = fields["name"].as_str()?.to_owned();
        let mut count = 0;
        let mut duration = 0.;
        let mut cover = None;
        for item in items {
            if item.source.as_deref().is_none_or(|s| s.trim().is_empty()) { continue; }
            count += 1;
            if let Some(sec) = number(&item.duration).filter(|s| *s > 0.) { duration += sec; }
            if count <= 12 && cover.is_none() {
                cover = item.thumbnail.filter(|url| valid_thumb(data, url));
            }
        }
        Some(Self {
            id: expected.to_owned(), name, count, cover, fields,
            duration: (duration > 0.).then(|| duration.round() as u64),
        })
    }

    fn new(data: &Path, doc: &Value) -> Self {
        let list = items(doc);
        let mut fields = serde_json::Map::new();
        for (k, v) in doc.as_object().unwrap() {
            if k != "items" {
                fields.insert(k.clone(), v.clone());
            }
        }
        Self {
            id: doc["id"].as_str().unwrap().to_owned(),
            name: doc["name"].as_str().unwrap().to_owned(),
            count: list.len(),
            duration: duration(list),
            cover: cover(data, list),
            fields: Value::Object(fields),
        }
    }
}

pub(super) struct Collections {
    pub recovery: Recovery,
    data: PathBuf,
    dir: PathBuf,
    index_fields: Value,
    entries: Vec<Entry>,
    episodes: OnceLock<HashMap<String, Episode>>,
    pub active: String,
    pub queue: Arc<Vec<Value>>,
    pub revision: u64,
}

impl Collections {
    pub fn open(data: &Path, default_loop: &Value, recovery: Recovery) -> Result<Self> {
        let mut lists = Self {
            recovery,
            data: data.to_owned(),
            dir: data.join("collections"),
            index_fields: json!({}),
            entries: Vec::new(),
            episodes: OnceLock::new(),
            active: String::new(),
            queue: Arc::new(Vec::new()),
            revision: 0,
        };
        let index_file = lists.dir.join("index.json");
        let mut index = lists.recovery.read(&index_file)?;
        if index.as_ref().is_some_and(|v| !v["order"].is_array()) {
            lists.recovery.quarantine(&index_file)?;
            index = None;
        }
        if index.is_none() {
            index = lists.recovery.pending(&index_file, 1024 * 1024, pending_index)?;
        }
        let mut seen = HashSet::new();
        let mut saved_doc = None;
        let legacy = ["queue.json", "templates.json"];
        let may_migrate = index.is_none() && legacy.iter().any(|name| data.join(name).is_file());
        let mut signatures = HashMap::new();
        if let Some(index) = &index {
            lists.index_fields = index.clone();
            lists.index_fields.as_object_mut().unwrap().remove("active");
            lists.index_fields.as_object_mut().unwrap().remove("order");
            for id in index["order"].as_array().unwrap().iter().filter_map(Value::as_str) {
                if !valid_id(id) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let path = lists.path(id);
                let tombstone = suffixed(&path, ".removed");
                if !path.try_exists()? && tombstone.try_exists()? {
                    super::storage::check_file(&path)?;
                    super::storage::check_file(&tombstone)?;
                    fs::rename(&tombstone, &path)?;
                }
                // Ambiguous or malformed old files go through the ordinary
                // recovery path instead of being modified by the fast reader.
                if index["active"] != id && let Some(entry) = Entry::read_inactive(data, &path, id) {
                    lists.entries.push(entry);
                    continue;
                }
                let mut doc = read_doc(&path, id, &lists.recovery)?;
                if doc.is_none() { doc = pending_doc(&path, id, &lists.recovery)?; }
                if let Some(doc) = doc {
                    lists.entries.push(Entry::new(data, &doc));
                    if index["active"] == id { saved_doc = Some(doc); }
                }
            }
        }
        // A crash between creating a list and committing the index can leave
        // a complete list unreferenced. Never discard such a list on startup.
        for file in fs::read_dir(&lists.dir)? {
            let file = file?;
            let name = file.file_name();
            if index.is_none() && lists.entries.len() < MAX_COLLECTIONS
                && let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json.tmp"))
                && valid_id(id) && !seen.contains(id)
            {
                let path = lists.path(id);
                if !path.try_exists()? && !suffixed(&path, ".removed").try_exists()?
                    && let Some(doc) = pending_doc(&path, id, &lists.recovery)?
                {
                    seen.insert(id.to_owned());
                    lists.entries.push(Entry::new(data, &doc));
                    if may_migrate { signatures.insert(id.to_owned(), signature(items(&doc))); }
                }
                continue;
            }
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) else { continue };
            if valid_id(id) && seen.insert(id.to_owned())
                && let Some(doc) = read_doc(&file.path(), id, &lists.recovery)?
            {
                lists.entries.push(Entry::new(data, &doc));
                if may_migrate { signatures.insert(id.to_owned(), signature(items(&doc))); }
                if index.as_ref().is_some_and(|index| index["active"] == id) { saved_doc = Some(doc); }
            }
        }
        let to_migrate = may_migrate && lists.entries.len() < MAX_COLLECTIONS
            && (lists.entries.is_empty() || !legacy.iter().any(|name| data.join(format!("{name}.migrated")).exists()));
        if index.is_none() {
            lists.entries.sort_by(|a, b| {
                a.fields["createdAt"].as_str().cmp(&b.fields["createdAt"].as_str())
                    .then_with(|| (b.name == DEFAULT_NAME).cmp(&(a.name == DEFAULT_NAME)))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        if to_migrate {
            lists.migrate(default_loop, signatures)?;
        }
        if lists.entries.is_empty() {
            let doc = build(DEFAULT_NAME.to_owned(), vec![], default_loop);
            let entry = Entry::new(data, &doc);
            lists.recovery.save(&lists.path(&entry.id), &doc)?;
            lists.entries.push(entry);
            saved_doc = Some(doc);
        }
        let saved = index.as_ref().and_then(|v| v["active"].as_str());
        lists.active = saved.filter(|id| lists.entries.iter().any(|e| e.id == *id))
            .unwrap_or(&lists.entries[0].id).to_owned();
        let new_index = lists.index(&lists.entries, &lists.active);
        if Some(&new_index) != index.as_ref() {
            lists.recovery.save(&index_file, &new_index)?;
        }
        if to_migrate {
            for name in legacy {
                let from = data.join(name);
                let to = suffixed(&from, ".migrated");
                if from.is_file() && !to.exists() {
                    let _ = fs::rename(&from, to);
                }
            }
        }
        // Reuse the active JSON already parsed during index validation.
        let doc = match saved_doc {
            Some(doc) if doc["id"] == lists.active => doc,
            _ => read_doc(&lists.path(&lists.active), &lists.active, &lists.recovery)?
                .context("Не удалось прочитать активную коллекцию.")?,
        };
        lists.queue = Arc::new(lists.restored(doc));
        Ok(lists)
    }

    fn fill_episodes(&self, rows: &mut [Value], same_collection: &[Value]) {
        if !rows.iter().any(|row| row["anime"] == true) { return; }
        let mut known = HashMap::new();
        // Only append operations can inherit per-list overrides. During
        // activation self.queue still belongs to the previous collection.
        for item in same_collection.iter().filter(|row| row["anime"] == true) {
            if let Some(source) = item["sourceUrl"].as_str() { known.insert(source, item); }
        }
        for item in rows.iter_mut().filter(|row| row["anime"] == true) {
            let Some(source) = item["sourceUrl"].as_str() else { continue; };
            let previous = known.get(source).copied();
            let cover = item["thumbnail"].as_str().unwrap_or_default();
            let missing_cover = cover.is_empty() || (cover.starts_with("/thumbs/") && !valid_thumb(&self.data, cover));
            let missing_duration = number(&item["duration"]).is_none_or(|d| d <= 0.);
            if !missing_cover && !missing_duration { continue; }
            let episodes = self.episodes.get_or_init(|| legacy_episodes(&self.data).unwrap_or_default());
            let legacy = episodes.get(source);
            if missing_duration && let Some(duration) = previous.and_then(|row| number(&row["duration"]))
                .filter(|value| *value > 0.).or_else(|| legacy.and_then(|entry| entry.duration))
            {
                item["duration"] = json!(duration);
            }
            // A per-episode still is more specific than the generic series
            // poster. Preserve an explicitly imported duration and artwork.
            if let Some(cover) = [
                previous.and_then(|row| row["thumbnail"].as_str()),
                legacy.and_then(|entry| entry.thumbnail.as_deref()),
            ].into_iter().flatten().find(|url| {
                (missing_cover || (missing_duration && url.starts_with("/thumbs/"))) && valid_thumb(&self.data, url)
            }) {
                item["thumbnail"] = json!(cover);
            }
        }
    }

    fn restored(&self, mut doc: Value) -> Vec<Value> {
        let Value::Array(raw) = doc["items"].take() else { return Vec::new(); };
        let mut rows = restore_owned(raw);
        self.fill_episodes(&mut rows, &[]);
        rows
    }

    fn migrate(&mut self, default_loop: &Value, mut remaining: HashMap<String, [u8; 32]>) -> Result<()> {
        let queue = self.recovery.read(&self.data.join("queue.json"))?.unwrap_or(Value::Null);
        let templates = self.recovery.read(&self.data.join("templates.json"))?.unwrap_or(Value::Null);
        let old_order = self.entries.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        let mut order = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut seen_content = HashSet::new();
        let mut main = json!({"name": DEFAULT_NAME, "settings": {"loopMode": default_loop}});
        main["items"] = queue;
        for (i, row) in std::iter::once(&main)
            .chain(templates.as_array().into_iter().flatten()).enumerate()
        {
            if self.entries.len() >= MAX_COLLECTIONS { break; }
            let valid = items(row).iter().filter(|item| good_item(item)).cloned().collect::<Vec<_>>();
            if i != 0 && valid.is_empty() { continue; }
            let name = clean_name(row["name"].as_str().unwrap_or_default())
                .unwrap_or_else(|_| "Без названия".to_string());
            let key = signature(&valid);
            if i != 0 {
                let old_id = row["id"].as_str().filter(|s| !s.is_empty());
                let content = (name.to_lowercase(), key);
                if seen_content.contains(&content) || old_id.is_some_and(|id| seen_ids.contains(id)) {
                    continue;
                }
                seen_content.insert(content);
                if let Some(id) = old_id { seen_ids.insert(id.to_owned()); }
            }
            let name = self.unique_name(&name, |entry| remaining.get(&entry.id) == Some(&key));
            if let Some(existing) = self.entries.iter().find(|e|
                remaining.get(&e.id) == Some(&key) && e.name.to_lowercase() == name.to_lowercase())
            {
                remaining.remove(&existing.id);
                order.push(existing.id.clone());
                continue;
            }
            let mut doc = build(name, valid, &row["settings"]["loopMode"]);
            for field in ["createdAt", "updatedAt"] {
                if let Some(timestamp) = iso(&row[field]) { doc[field] = json!(timestamp); }
            }
            let entry = Entry::new(&self.data, &doc);
            self.recovery.save(&self.path(&entry.id), &doc)?;
            order.push(entry.id.clone());
            self.entries.push(entry);
        }
        order.extend(old_order.into_iter().filter(|id| remaining.contains_key(id)));
        let position = order.into_iter().enumerate().map(|(i, id)| (id, i)).collect::<HashMap<_, _>>();
        self.entries.sort_by_key(|e| position.get(&e.id).copied().unwrap_or(usize::MAX));
        Ok(())
    }

    fn path(&self, id: &str) -> PathBuf {
        debug_assert!(valid_id(id));
        self.dir.join(format!("{id}.json"))
    }

    fn at(&self, id: &str) -> Result<usize> {
        self.entries.iter().position(|e| e.id == id).context("Коллекция не найдена.")
    }

    fn index(&self, entries: &[Entry], active: &str) -> Value {
        let mut index = self.index_fields.clone();
        index["active"] = json!(active);
        index["order"] = json!(entries.iter().map(|e| &e.id).collect::<Vec<_>>());
        index
    }

    fn commit(&mut self, entries: Vec<Entry>, active: &str) -> Result<()> {
        self.recovery.save(&self.dir.join("index.json"), &self.index(&entries, active))?;
        self.entries = entries;
        self.active = active.to_owned();
        self.revision += 1;
        Ok(())
    }

    fn unique_name(&self, base: &str, ignore: impl Fn(&Entry) -> bool) -> String {
        let names = self.entries.iter().filter(|e| !ignore(e)).map(|e| e.name.to_lowercase())
            .collect::<HashSet<_>>();
        if !names.contains(&base.to_lowercase()) { return base.to_owned(); }
        for number in 2u32.. {
            let suffix = format!(" {number}");
            let candidate = format!("{}{suffix}", truncate(base, MAX_NAME - suffix.len()).trim_end());
            if !names.contains(&candidate.to_lowercase()) { return candidate; }
        }
        unreachable!()
    }

    pub fn mode(&self) -> Option<&Value> {
        let value = &self.entries.get(self.at(&self.active).ok()?)?.fields["loopMode"];
        valid_loop(value).then_some(value)
    }

    pub fn next_mode(&self, id: &str, remove: bool) -> Result<Option<Value>> {
        let at = self.at(id)?;
        let entry = if remove {
            if self.active != id { return Ok(None); }
            self.entries.get(at + 1).or_else(|| at.checked_sub(1).and_then(|i| self.entries.get(i)))
        } else {
            self.entries.get(at)
        };
        Ok(entry.and_then(|e| e.fields.get("loopMode")).filter(|v| valid_loop(v)).cloned())
    }

    pub fn view(&self, full: bool) -> Value {
        let lists = self.entries.iter().map(|e| {
            let active = e.id == self.active;
            let count = if active { self.queue.len() } else { e.count };
            let mut row = json!({"id": e.id, "name": e.name, "count": count});
            if full {
                row["updatedAt"] = e.fields["updatedAt"].clone();
                row["durationSec"] = json!(if active { duration(&self.queue) } else { e.duration });
                row["cover"] = json!(if active { cover(&self.data, &self.queue) } else { e.cover.clone() });
            }
            row
        }).collect::<Vec<_>>();
        let mut view = json!({"active": self.active});
        view["collections"] = Value::Array(lists);
        view
    }

    fn load(&mut self, id: &str) -> Result<Value> {
        let at = self.at(id)?;
        if id == self.active {
            let mut doc = self.entries[at].fields.clone();
            doc["items"] = Value::Array(self.queue.as_ref().clone());
            return Ok(doc);
        }
        if let Some(doc) = read_doc(&self.path(id), id, &self.recovery)? {
            return Ok(doc);
        }
        let mut next = self.entries.clone();
        next.remove(at);
        self.commit(next, &self.active.clone())?;
        bail!("Файл коллекции повреждён и убран в .bad.");
    }

    fn replace(&mut self, mut doc: Value) -> Result<()> {
        let id = doc["id"].as_str().context("Коллекция не найдена.")?.to_owned();
        let at = self.at(&id)?;
        let path = self.path(&id);
        // Missing or malformed active data is recoverable from the live queue.
        // Transient read failures (locked drive, permissions) are not corruption.
        let prior = if id == self.active { read_doc(&path, &id, &self.recovery)? } else { None };
        doc["updatedAt"] = json!(now());
        let next = Entry::new(&self.data, &doc);
        // Extensions belong in the persisted document, never in status,
        // exports or the phone API. Avoid a clone on ordinary 0.62.x lists.
        let saved = prior.and_then(|prior| super::queue::with_extensions(prior, &doc));
        self.recovery.save(&path, saved.as_ref().unwrap_or(&doc))?;
        if id == self.active {
            let Value::Array(list) = doc["items"].take() else { unreachable!() };
            self.queue = Arc::new(list);
        }
        self.entries[at] = next;
        self.revision += 1;
        Ok(())
    }

    pub fn save(&mut self, queue: Vec<Value>, mode: &Value) -> Result<()> {
        ensure!(queue.len() <= MAX_ITEMS.max(self.queue.len()), "Лимит коллекции — {MAX_ITEMS} роликов.");
        let mut doc = self.entries[self.at(&self.active)?].fields.clone();
        doc["items"] = Value::Array(queue);
        if valid_loop(mode) { doc["loopMode"] = mode.clone(); }
        self.replace(doc)
    }

    pub fn append(&mut self, mut items: Vec<Value>, mode: &Value) -> Result<()> {
        ensure!(self.queue.len() + items.len() <= MAX_ITEMS,
            "В коллекции помещается до {MAX_ITEMS} роликов. Создайте другую коллекцию.");
        self.fill_episodes(&mut items, &self.queue);
        let mut next = self.queue.as_ref().clone();
        next.extend(items);
        self.save(next, mode)
    }

    fn insert(&mut self, mut doc: Value, at: usize, activate: bool) -> Result<()> {
        ensure!(self.entries.len() < MAX_COLLECTIONS, "Коллекций не больше {MAX_COLLECTIONS}.");
        let entry = Entry::new(&self.data, &doc);
        let path = self.path(&entry.id);
        let active = if activate { entry.id.clone() } else { self.active.clone() };
        let mut next = self.entries.clone();
        next.insert(at, entry);
        self.recovery.save(&path, &doc)?;
        if let Err(error) = self.commit(next, &active) {
            fs::remove_file(path)?;
            return Err(error);
        }
        if activate {
            let Value::Array(items) = doc["items"].take() else { unreachable!() };
            self.queue = Arc::new(items);
        }
        Ok(())
    }

    pub fn create(&mut self, name: &str, mut queue: Vec<Value>, mode: &Value) -> Result<()> {
        ensure!(queue.len() <= MAX_ITEMS, "Лимит коллекции — {MAX_ITEMS} роликов.");
        self.fill_episodes(&mut queue, &[]);
        let name = self.unique_name(&clean_name(name)?, |_| false);
        self.insert(build(name, queue, mode), self.entries.len(), true)
    }

    pub fn duplicate(&mut self, id: &str) -> Result<()> {
        let at = self.at(id)?;
        let mut source = self.load(id)?;
        let base = format!("{} копия", truncate(&self.entries[at].name, MAX_NAME - 7));
        let name = self.unique_name(&base, |_| false);
        let Value::Array(items) = source["items"].take() else { unreachable!() };
        let doc = build(name, items, &source["loopMode"]);
        self.insert(doc, at + 1, false)
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<()> {
        let at = self.at(id)?;
        let name = self.unique_name(&clean_name(name)?, |e| e.id == id);
        if self.entries[at].name == name { return Ok(()); }
        self.update_header(id, "name", Value::String(name))
    }

    pub fn set_mode(&mut self, mode: &Value) -> Result<()> {
        ensure!(valid_loop(mode), "Выберите режим повтора.");
        self.update_header(&self.active.clone(), "loopMode", mode.clone())
    }

    fn update_header(&mut self, id: &str, key: &str, value: Value) -> Result<()> {
        let at = self.at(id)?;
        let path = self.path(id);
        if let Some(raw) = super::storage::profile_hint(&path, 64 << 20)
            && let Some(mut doc) = read_header(&raw, id)
        {
            doc.fields.insert(key.to_owned(), value);
            doc.fields.insert("updatedAt".to_owned(), json!(now()));
            self.recovery.save(&path, &doc)?;
            let entry = &mut self.entries[at];
            entry.name = doc.fields["name"].as_str().unwrap().to_owned();
            entry.fields = Value::Object(doc.fields);
            self.revision += 1;
            return Ok(());
        }
        // Keep the historical recovery path for damaged, missing and large
        // lists. A transient read error must still abort the settings write.
        if key == "loopMode" {
            return self.save(self.queue.as_ref().clone(), &value);
        }
        let mut doc = if id == self.active {
            match read_doc(&path, id, &self.recovery)? {
                Some(doc) => doc,
                None => self.load(id)?,
            }
        } else { self.load(id)? };
        doc[key] = value;
        doc["updatedAt"] = json!(now());
        self.recovery.save(&path, &doc)?;
        self.entries[at] = Entry::new(&self.data, &doc);
        self.revision += 1;
        Ok(())
    }

    pub fn activate(&mut self, id: &str) -> Result<()> {
        if id == self.active { return Ok(()); }
        let doc = self.load(id)?;
        let queue = self.restored(doc);
        self.commit(self.entries.clone(), id)?;
        self.queue = Arc::new(queue);
        Ok(())
    }

    pub fn clear(&mut self, id: &str) -> Result<()> {
        let mut doc = if id == self.active {
            self.entries[self.at(id)?].fields.clone()
        } else { self.load(id)? };
        doc["items"] = json!([]);
        self.replace(doc)
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        let at = self.at(id)?;
        let mut next = self.entries.clone();
        next.remove(at);
        let seed = next.is_empty().then(|| build(DEFAULT_NAME.to_owned(), vec![], &Value::Null));
        if let Some(doc) = &seed { next.push(Entry::new(&self.data, doc)); }
        let was_active = self.active == id;
        let new_active = if was_active { next[at.min(next.len() - 1)].id.clone() } else { self.active.clone() };
        let next_queue = if was_active && seed.is_none() {
            let doc = self.load(&new_active)?;
            self.restored(doc)
        } else {
            Vec::new()
        };
        let path = self.path(id);
        let pending = suffixed(&path, ".removed");
        let exists = path.try_exists()?;
        if exists {
            self.recovery.before_change()?;
            ensure!(path.symlink_metadata()?.is_file(), "Не удалось удалить файл коллекции.");
            ensure!(!pending.try_exists()?, "Предыдущее удаление коллекции не завершено.");
            fs::rename(&path, &pending)?;
        }
        let result = (|| -> Result<()> {
            if let Some(doc) = &seed { self.recovery.save(&self.path(&new_active), doc)?; }
            self.commit(next, &new_active)
        })();
        if let Err(error) = result {
            if exists { fs::rename(&pending, &path)?; }
            if seed.is_some() { let _ = fs::remove_file(self.path(&new_active)); }
            return Err(error);
        }
        if was_active { self.queue = Arc::new(next_queue); }
        if exists { let _ = fs::remove_file(&pending); }
        Ok(())
    }

    pub fn visit_sources(&self, mut visit: impl FnMut(&Value)) -> Result<()> {
        // Used only by the storage worker. If a list cannot be read, abort the
        // cleanup rather than deleting files that may still be referenced.
        for entry in &self.entries {
            if entry.id == self.active {
                self.queue.iter().for_each(&mut visit);
            } else {
                let path = self.path(&entry.id);
                let doc: Value = serde_json::from_slice(&fs::read(path)?)?;
                ensure!(doc["id"] == entry.id && doc["items"].is_array(), "Не удалось проверить сохранённые коллекции.");
                items(&doc).iter().for_each(&mut visit);
            }
        }
        Ok(())
    }
}
