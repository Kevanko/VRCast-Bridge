//! Native VRCast library. UI reads immutable snapshots. A single blocking
//! writer serializes profile mutations, independently of probes and downloads.

mod anime;
mod cache;
mod collections;
mod config;
mod download;
mod media;
#[cfg(windows)]
mod private_windows;
mod queue;
#[cfg(all(test, any(windows, target_os = "linux")))]
mod read_costs;
mod recovery;
mod sources;
mod storage;
mod thumbnails;
mod workers;
#[cfg(test)]
mod tests;

pub use download::{prepare_tools, prepare_tools_with_progress, tools_status};
pub use config::{LegacyAppearance, legacy_appearance};
pub use storage::{default_data_dir, default_tools_dir, legacy_window};

use anyhow::{Context, Result, bail, ensure};
use collections::Collections;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::time::Duration;
use storage::Layout;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

struct Store {
    layout: Layout,
    config: Value,
    lists: Collections,
    _profile: storage::ProfileLease,
}

impl Store {
    fn snapshot(&self, previous: Option<&Snapshot>) -> Snapshot {
        let mut revisions = Revisions::default();
        let mut reuse = None;
        if let Some(old) = previous {
            revisions = old.revisions;
            let change = queue::playback_change(&old.queue, &self.lists.queue);
            if !change.sources { reuse = Some(old.keys.clone()); }
            if change.selection || old.active() != self.lists.active
                || ["loopMode", "mediaQuality", "mediaFps", "cacheRoot"].iter().any(|k| old.config[*k] != self.config[*k])
            {
                revisions.selection = revisions.selection.wrapping_add(1);
                revisions.playlist = revisions.playlist.wrapping_add(1);
            } else if change.availability {
                // A local probe may itself repair availability while resolving
                // the successor. Notify the scheduler without invalidating the
                // in-flight probe's own result.
                revisions.playlist = revisions.playlist.wrapping_add(1);
            }
        }
        let keys = reuse.unwrap_or_else(|| {
            Arc::new(self.lists.queue.iter().map(|row| {
                let item_id = row["id"].as_str().unwrap_or_default().to_owned();
                let key = (row["local"] != true).then(|| cache::key(row["sourceUrl"].as_str().unwrap_or_default()));
                (item_id, key)
            }).collect())
        });
        let (collections, catalog) = match previous {
            Some(old) if old.list_revision == self.lists.revision =>
                (old.collections.clone(), old.catalog.clone()),
            _ => (Arc::new(self.lists.view(false)), Arc::new(self.lists.view(true))),
        };
        Snapshot {
            config: self.config.clone(),
            public_config: config::public(&self.config),
            collections,
            catalog,
            list_revision: self.lists.revision,
            queue: self.lists.queue.clone(),
            keys,
            revisions,
        }
    }

    fn set_config(&mut self, patch: &Value) -> Result<()> {
        let next = config::patch(&self.config, patch)?;
        if self.config == next { return Ok(()); }
        let path = self.layout.data.join("config.json");
        self.lists.recovery.save(&path, &next)?;
        if next["loopMode"] != self.config["loopMode"]
            && let Err(error) = self.lists.set_mode(&next["loopMode"])
        {
            self.lists.recovery.save(&path, &self.config)?;
            return Err(error);
        }
        self.config = next;
        Ok(())
    }

    fn persist_active_mode(&mut self) -> Result<()> {
        // 0.62.x saved the most recent repeat change in config.json first,
        // without updating the collection until the next queue mutation.
        if self.lists.mode() != Some(&self.config["loopMode"]) {
            self.lists.set_mode(&self.config["loopMode"])?;
        }
        Ok(())
    }

    fn switch(&mut self, id: &str, remove: bool) -> Result<()> {
        if !remove && self.lists.active == id { return Ok(()); }
        let mode = self.lists.next_mode(id, remove)?;
        if !remove { self.persist_active_mode()?; }
        let config_path = self.layout.data.join("config.json");
        let next = mode.filter(|mode| mode != &self.config["loopMode"]).map(|mode| {
            let mut cfg = self.config.clone();
            cfg["loopMode"] = mode;
            cfg
        });
        if let Some(cfg) = &next { self.lists.recovery.save(&config_path, cfg)?; }
        let result = if remove { self.lists.remove(id) } else { self.lists.activate(id) };
        if let Err(error) = result {
            if next.is_some() { self.lists.recovery.save(&config_path, &self.config)?; }
            return Err(error);
        }
        if let Some(cfg) = next { self.config = cfg; }
        Ok(())
    }

    fn append(&mut self, rows: Vec<Value>, expected: &str) -> Result<()> {
        ensure!(self.lists.active == expected, "Коллекция сменилась во время добавления. Повторите в нужной коллекции.");
        self.lists.append(rows, &self.config["loopMode"])
    }

    fn edit_queue(&mut self, edit: impl FnOnce(&mut Vec<Value>) -> Result<()>) -> Result<()> {
        let mut next = self.lists.queue.as_ref().clone();
        edit(&mut next)?;
        if next != *self.lists.queue {
            self.lists.save(next, &self.config["loopMode"])?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Revisions {
    selection: u64,
    playlist: u64,
}

struct Snapshot {
    config: Value,
    public_config: Value,
    collections: Arc<Value>,
    catalog: Arc<Value>,
    list_revision: u64,
    queue: Arc<Vec<Value>>,
    keys: Arc<cache::QueueKeys>,
    revisions: Revisions,
}

impl Snapshot {
    fn active(&self) -> &str {
        self.collections["active"].as_str().unwrap_or_default()
    }

    fn item(&self, id: &str) -> Result<Value> {
        Ok(self.queue[queue::position(&self.queue, id)?].clone())
    }

    fn same_play_order(&self, current: &Self) -> bool {
        self.revisions.selection == current.revisions.selection
    }
}

struct Shared {
    layout: Layout,
    store: Mutex<Store>,
    snapshot: RwLock<Arc<Snapshot>>,
    events: broadcast::Sender<()>,
    client: Client,
    thumbnails: thumbnails::Thumbnails,
    tools: Mutex<Value>,
    parsers: Mutex<Value>,
    pending: Mutex<sources::Pending>,
    inspecting: Semaphore,
    resolving: [AsyncMutex<()>; 32],
    next_watch: Mutex<Option<workers::NextWatch>>,
    next_generation: AtomicU64,
    cache: Arc<Mutex<cache::State>>,
    scan: Arc<AsyncMutex<()>>,
    scan_stop: Mutex<CancellationToken>,
    upload: AsyncMutex<()>,
    probe: Arc<AsyncMutex<()>>,
    download: Arc<AsyncMutex<()>>,
    broadcasting: AtomicBool,
    repair_stop: Mutex<CancellationToken>,
    warm_stop: Mutex<CancellationToken>,
    warm_generation: Arc<AtomicU64>,
    cancel: CancellationToken,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
pub struct Library(Arc<Shared>);

#[derive(Clone, Copy)]
enum Reply {
    Complete,
    Service,
}

impl Reply {
    fn status(self, lib: &Library) -> Value {
        match self {
            Self::Complete => lib.status(),
            // Service::library_request replaces a top-level status after
            // applying player changes, so do not allocate its queue twice.
            Self::Service => json!({"queue":null, "config":null}),
        }
    }

    fn nested(self, lib: &Library, snap: &Snapshot) -> Value {
        match self {
            Self::Complete => lib.status_for(snap),
            Self::Service => Value::Null,
        }
    }
}

impl Library {
    pub fn open(data_dir: PathBuf, tools_dir: PathBuf) -> Result<Self> {
        let (library,())=Self::open_after_config(data_dir,tools_dir,|_|Ok(()))?;
        library.start_maintenance();
        Ok(library)
    }

    /// Reserve the service address under the profile lock, before opening
    /// or migrating any collections. Keep the reservation through startup.
    pub(crate) fn open_after_config<T>(data_dir:PathBuf,tools_dir:PathBuf,
        reserve:impl FnOnce(&Value)->Result<T>) -> Result<(Self,T)> {
        let layout = Layout::new(data_dir, tools_dir)?;
        let profile = layout.prepare()?;
        let recovery = recovery::Recovery::open(&layout.data)?;
        let (mut config, stored_loop) = config::load(&layout, &recovery)?;
        let reservation=reserve(&config)?;
        let lists = Collections::open(&layout.data, &config["loopMode"], recovery)?;
        if !stored_loop && let Some(mode) = lists.mode() { config["loopMode"] = mode.clone(); }
        let store = Store { layout: layout.clone(), config, lists, _profile: profile };
        let snapshot = Arc::new(store.snapshot(None));
        let client = Client::builder().user_agent("VRCast-Bridge")
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(25))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let tools = tools_status(&layout.data, &layout.tools);
        let cancel = CancellationToken::new();
        let library = Self(Arc::new(Shared {
            layout, store: Mutex::new(store), snapshot: RwLock::new(snapshot),
            events: broadcast::channel(16).0, client, tools: Mutex::new(tools),
            thumbnails: thumbnails::Thumbnails::default(),
            parsers: Mutex::new(json!({"message": "Проверка аниме-сайтов ещё не выполнялась."})),
            pending: Mutex::new(sources::Pending::default()), cache: Arc::new(Mutex::new(cache::State::default())),
            inspecting: Semaphore::new(2),
            resolving: std::array::from_fn(|_| AsyncMutex::new(())),
            next_watch: Mutex::new(None), next_generation: AtomicU64::new(0),
            scan: Arc::new(AsyncMutex::new(())), scan_stop: Mutex::new(cancel.child_token()),
            upload: AsyncMutex::new(()),
            probe: Arc::new(AsyncMutex::new(())), download: Arc::new(AsyncMutex::new(())),
            broadcasting: AtomicBool::new(false),
            repair_stop: Mutex::new(cancel.child_token()),
            warm_stop: Mutex::new(cancel.child_token()),
            warm_generation: Arc::new(AtomicU64::new(0)),
            cancel,
        }));
        Ok((library,reservation))
    }

    pub(crate) fn start_maintenance(&self) {
        if tokio::runtime::Handle::try_current().is_ok() {
            self.scan_storage(false);
            self.schedule_repair();
        }
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        self.0.snapshot.read().unwrap().clone()
    }

    fn notify(&self) {
        let _ = self.0.events.send(());
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.0.events.subscribe()
    }

    /// Cancel detached readers and background probes even while desktop or
    /// phone tasks retain a library handle. An atomic write already running
    /// under the profile lease is allowed to finish.
    pub fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.inspecting.close();
        self.0.next_generation.fetch_add(1, Ordering::AcqRel);
        self.0.next_watch.lock().unwrap().take();
    }

    async fn while_open<T>(&self, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.0.cancel.cancelled() => bail!("Медиатека закрыта."),
            result = work => result,
        }
    }

    pub fn config(&self) -> Value {
        self.snapshot().config.clone()
    }

    /// Read one field or evaluate a predicate without copying the profile.
    /// The immutable snapshot survives concurrent updates, no lock is held.
    pub fn with_config<T>(&self, read: impl FnOnce(&Value) -> T) -> T {
        read(&self.snapshot().config)
    }

    /// O(1) immutable queue access for the player, native list and transport.
    pub fn queue(&self) -> Arc<Vec<Value>> {
        self.snapshot().queue.clone()
    }

    /// O(1) scheduler hint. Cosmetic list edits and component progress do
    /// not invalidate a prepared successor, even for a very large queue.
    pub fn playlist_revision(&self) -> u64 {
        self.0.snapshot.read().unwrap().revisions.playlist
    }

    pub(crate) fn selection_revision(&self) -> u64 {
        self.0.snapshot.read().unwrap().revisions.selection
    }

    /// Full collection summaries only. Reading this handle never waits for
    /// a disk probe, acquires the profile writer or walks the active queue.
    pub fn collections_view(&self) -> Arc<Value> {
        self.0.snapshot.read().unwrap().catalog.clone()
    }

    /// Native save dialog. Resolve directory aliases before guarding the
    /// profile, then atomically replace only the chosen JSON file.
    pub async fn export_queue(&self, destination: &Path) -> Result<()> {
        let snap = self.snapshot();
        let layout = self.0.layout.clone();
        let destination = destination.to_owned();
        tokio::task::spawn_blocking(move || {
            let path = layout.export_path(&destination, &snap.config)?;
            storage::write_json(&path, &queue::export(&snap.queue))
        }).await?
    }

    /// Only application thumbnails. Encoded separators, alternate streams,
    /// links and arbitrary paths are never valid media URLs.
    pub fn thumbnail_path(&self, uri: &str) -> Option<PathBuf> {
        let path = queue::thumb_file(&self.0.layout.data, uri)?;
        let stem = path.file_stem()?.to_str()?;
        if !queue::safe_id(stem) || !storage::ordinary_dir(path.parent()?) {
            return None;
        }
        path.symlink_metadata().ok()?.is_file().then_some(path)
    }

    /// HTTP status on failure matches /api/local-media/:id in 0.62.x.
    pub async fn local_media_path(&self, id: &str) -> std::result::Result<PathBuf, u16> {
        let path = self.queue().iter()
            .find(|row| row["id"] == id && row["local"] == true)
            .and_then(|row| row["sourceUrl"].as_str()).map(PathBuf::from).ok_or(404u16)?;
        if !path.is_absolute() || !matches!(
            tokio::time::timeout(Duration::from_secs(3), tokio::fs::symlink_metadata(&path)).await,
            Ok(Ok(meta)) if meta.is_file())
        {
            return Err(404);
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or_default();
        if !["mp4", "webm", "m4v", "m4a", "mp3", "aac", "ogg", "opus", "wav"]
            .iter().any(|entry| entry.eq_ignore_ascii_case(ext))
        {
            return Err(415);
        }
        Ok(path)
    }

    /// The caller can retain its previous queue when Arc::ptr_eq is true.
    /// This keeps position, volume and delivery events cheap on large lists.
    pub fn status_summary(&self) -> Value {
        self.summary(&self.snapshot(), true)
    }

    /// Internal progress events use counters and current transfers only.
    /// Public status responses keep the full ordered cache.readyIds list.
    pub fn display_summary(&self) -> Value {
        self.summary(&self.snapshot(), false)
    }

    pub fn status(&self) -> Value {
        let snap = self.snapshot();
        self.status_for(&snap)
    }

    fn status_for(&self, snap: &Snapshot) -> Value {
        let mut status = self.summary(snap, true);
        status["queue"] = Value::Array(snap.queue.as_ref().clone());
        status
    }

    fn summary(&self, snap: &Snapshot, include_ids: bool) -> Value {
        let (disk, cache) = {
            let mut state = self.0.cache.lock().unwrap();
            let cache = if include_ids {
                state.status(&self.0.layout, &snap.config, &snap.keys)
            } else {
                state.display(&self.0.layout, &snap.config, &snap.keys)
            };
            (state.disk.free_space(), cache)
        };
        let mut status = json!({"toolDownloads": {}});
        status["config"] = snap.public_config.clone();
        status["collections"] = snap.collections.as_ref().clone();
        status["cache"] = cache;
        status["disk"] = disk;
        status["tools"] = self.0.tools.lock().unwrap().clone();
        status["parsers"] = self.0.parsers.lock().unwrap().clone();
        status
    }

    fn added(&self, value: Value, reply: Reply) -> Value {
        let mut response = json!({});
        response["added"] = value;
        response["status"] = reply.nested(self, &self.snapshot());
        response
    }

    pub fn refresh_tools(&self) {
        let tools = tools_status(&self.0.layout.data, &self.0.layout.tools);
        *self.0.tools.lock().unwrap() = tools;
        self.0.cache.lock().unwrap().preview_retry.clear();
        self.notify();
        self.schedule_repair();
    }

    async fn change<T: Send + 'static>(
        &self, apply: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shared = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = shared.store.lock().unwrap();
            let before = store.lists.revision;
            let result = apply(&mut store);
            let old = shared.snapshot.read().unwrap().clone();
            if before != store.lists.revision || old.config != store.config {
                let snapshot = Arc::new(store.snapshot(Some(&old)));
                *shared.snapshot.write().unwrap() = snapshot;
                let _ = shared.events.send(());
            }
            result
        }).await?
    }

    /// Derive the patch inside the single profile writer. A measurement can
    /// arrive after an interactive edit removed or replaced its server.
    pub async fn save_measurements(
        &self, patch: impl FnOnce(&Value) -> Option<Value> + Send + 'static,
    ) -> Result<bool> {
        self.change(move |store| {
            let Some(changes) = patch(&store.config) else { return Ok(false); };
            ensure!(config::only_measurements(&store.config, &changes), "Некорректные данные замера канала.");
            if changes.as_object().is_some_and(|fields| fields.iter().all(|(k, v)| &store.config[k] == v)) {
                return Ok(false);
            }
            store.set_config(&changes)?;
            Ok(true)
        }).await
    }

    pub async fn configure(&self, patch: Value) -> Result<()> {
        let old = self.config();
        if patch.get("cacheRoot").is_some() {
            let next = config::patch(&old, &patch)?;
            if old["cacheRoot"] != next["cacheRoot"] {
                // Never hold the profile writer while reconnecting a share.
                let path = self.0.layout.cache(&next);
                let check = tokio::task::spawn_blocking(move || storage::check_writable(&path));
                let result = tokio::time::timeout(Duration::from_secs(4), check)
                    .await.context("Диск кеша не ответил вовремя.")?;
                result??;
            }
        }
        self.change(move |store| store.set_config(&patch)).await?;
        let new = self.config();
        if old["cacheRoot"] != new["cacheRoot"] || old["cacheLimitGb"] != new["cacheLimitGb"] {
            self.stop_prefetch();
            if old["cacheRoot"] != new["cacheRoot"] {
                self.0.cache.lock().unwrap().set_disk(cache::Disk::default());
            }
            self.scan_storage(false);
        }
        let quality = old["mediaQuality"] != new["mediaQuality"] || old["mediaFps"] != new["mediaFps"];
        if quality {
            let mut state = self.0.cache.lock().unwrap();
            state.resolved.clear();
            state.upgrade_retry.clear();
        }
        if quality || old["videoBitrate"] != new["videoBitrate"] || old["loopMode"] != new["loopMode"] {
            if quality || old["videoBitrate"] != new["videoBitrate"] { self.stop_prefetch(); }
            if self.0.cache.lock().unwrap().playing.is_some() { self.warm_queue(); }
        }
        Ok(())
    }

    /// Called on engine status transitions. An unchanged state is a single
    /// atomic read, even while a large collection is being indexed.
    pub fn set_broadcast_active(&self, active: bool) {
        let busy = &self.0.broadcasting;
        if busy.load(Ordering::Acquire) == active || busy.swap(active, Ordering::AcqRel) == active {
            return;
        }
        self.schedule_repair();
        if active {
            self.stop_prefetch();
            if self.0.cache.lock().unwrap().playing.is_some() { self.warm_queue(); }
        } else {
            self.scan_storage(false);
        }
    }

    pub fn set_playing(&self, id: Option<String>) {
        let snap = self.snapshot();
        let mut cache = self.0.cache.lock().unwrap();
        if cache.playing.as_ref().map(|p| &p.0) == id.as_ref() { return; }
        let previous = cache.playing_item.take();
        cache.playing_item = id.as_deref().and_then(|id| snap.item(id).ok());
        cache.playing = id.map(|id| {
            let key = snap.keys.iter().find(|row| row.0 == id).and_then(|row| row.1.clone()).unwrap_or_default();
            (id, key)
        });
        let active = cache.playing.is_some();
        drop(cache);
        if let Some(item) = previous
            && item["local"] == true
            && item["sourceUrl"].as_str().and_then(|s| Path::new(s).parent())
                == Some(self.0.layout.data.join("uploads").as_path())
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let library = self.clone();
            tokio::spawn(async move { library.drop_uploads(&[item]).await; });
        }
        if active { self.warm_queue(); } else { self.stop_prefetch(); }
    }

    async fn add(&self, active: String, items: Vec<Value>, reply: Reply) -> Result<Value> {
        let items = self.change(move |store| {
            let first = store.lists.queue.len();
            store.append(items, &active)?;
            Ok(store.lists.queue[first..].to_vec())
        }).await?;
        self.schedule_repair();
        self.warm_queue_after_add(&items);
        Ok(self.added(Value::Array(items), reply))
    }

    async fn collections(&self, method: &str, path: &str, body: Value, reply: Reply) -> Result<Value> {
        if method == "GET" && path.is_empty() {
            return Ok(self.collections_view().as_ref().clone());
        }
        if (method == "GET" && path == "folder") || (method == "POST" && path == "open-folder") {
            let folder = self.0.layout.data.join("collections");
            if method == "POST" && std::env::var_os("VRCAST_NO_OPEN").is_none() {
                let opener = if cfg!(windows) { "explorer.exe" } else { "xdg-open" };
                storage::command(opener.into()).arg(&folder).kill_on_drop(false).spawn()?;
            }
            return Ok(json!({"ok": true, "path": folder}));
        }
        let (id, action) = path.split_once('/').unwrap_or((path, ""));
        let id = id.to_owned();
        let action = action.to_owned();
        let method = method.to_owned();
        let (with_status, changed, removed) = self.change(move |store| {
            let previous = store.lists.active.clone();
            let old_queue = store.lists.queue.clone();
            let name = body["name"].as_str().unwrap_or_default();
            let mut removed = false;
            let status = match (method.as_str(), id.as_str(), action.as_str()) {
                ("POST", "", "") => {
                    store.persist_active_mode()?;
                    store.lists.create(name, vec![], &store.config["loopMode"])?;
                    true
                }
                ("POST", id, "activate") => { store.switch(id, false)?; true }
                ("POST", id, "clear") => { removed = id == previous; store.lists.clear(id)?; true }
                ("POST", id, "duplicate") => {
                    if id == previous { store.persist_active_mode()?; }
                    store.lists.duplicate(id)?;
                    false
                }
                ("PATCH", id, "") => { store.lists.rename(id, name)?; false }
                ("DELETE", id, "") => { removed = id == previous; store.switch(id, true)?; true }
                _ => bail!("Неизвестная команда коллекции."),
            };
            let changed = previous != store.lists.active || removed;
            let discarded = if removed { Some(old_queue) } else { None };
            Ok((status, changed, discarded))
        }).await?;
        if changed {
            self.schedule_repair();
            self.warm_queue();
        }
        if let Some(queue) = removed { self.drop_uploads(&queue).await; }
        let snap = self.snapshot();
        let mut view = snap.catalog.as_ref().clone();
        if with_status { view["status"] = reply.nested(self, &snap); }
        Ok(view)
    }

    async fn inspect_file(&self, path: &Path, seek: bool) -> Result<(Value, f64)> {
        let stamp = media::file_stamp(path).await?;
        // A cached track picker need not wait for another movie's thumbnail.
        // Playback of a downloaded file already has a per-source lock.
        let _slot = if seek { None } else {
            if let Some((info, _)) = stamp.and_then(|s| self.0.cache.lock().unwrap().inspection(path, s)) {
                return Ok((info, 0.));
            }
            Some(self.0.probe.lock().await)
        };
        media::inspect_cached(&self.0.layout, &self.0.cache, path, stamp, seek).await
    }

    /// Visible desktop rows only. A subtitle hint never needs to start
    /// ffprobe, modify track selections or expose paths to another client.
    pub async fn subtitle_badges(&self, ids:&[Value])->Value{
        let snapshot=self.snapshot();
        let items:Vec<_>=ids.iter().take(24).filter_map(|id|snapshot.item(id.as_str()?).ok())
            .filter(|item|item["local"]==true && item["unavailable"]!=true).collect();
        drop(snapshot);
        Value::Array(media::sidecar_badges(&items).await)
    }

    async fn tracks(&self, id: &str, update: Option<Value>) -> Result<Value> {
        let snap = self.snapshot();
        let mut item = snap.item(id)?;
        let mut ext = Vec::new();
        if item["local"] == true && item["unavailable"] != true {
            let source = item["sourceUrl"].as_str().unwrap_or_default().to_owned();
            if let Ok((info, _)) = self.inspect_file(Path::new(&source), false).await {
                item["audioTracks"] = info["audioTracks"].clone();
                item["subTracks"] = info["subTracks"].clone();
            }
            ext = media::sidecars(Path::new(&source)).await;
        }
        let Some(update) = update else { return Ok(media::tracks_view(&item, &ext)) };
        // Only the desktop can call the tracks endpoint. The original picker
        // also allowed a subtitle file from another folder or a dropped file.
        let external = &update["subtitle"];
        let custom = external["kind"] == "external"
            && !ext.iter().any(|entry| entry["path"] == external["path"])
            && media::valid_subtitle(external).await;
        if custom { ext.push(json!({"path": external["path"]})); }
        let id = id.to_owned();
        self.change(move |store| {
            ensure!(store.lists.active == snap.active(), "Другая коллекция уже открыта.");
            let index = queue::position(&store.lists.queue, &id)?;
            store.edit_queue(|items| {
                let target = &mut items[index];
                ensure!(target["sourceUrl"] == item["sourceUrl"], "Ролик в очереди изменился.");
                for field in ["audioTracks", "subTracks"] {
                    if item[field].is_array() { target[field] = item[field].clone(); }
                }
                media::set_tracks(target, &ext, &update)
            })?;
            if custom { ext.pop(); }
            Ok(media::tracks_view(&store.lists.queue[index], &ext))
        }).await
    }

    pub async fn request(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        self.while_open(self.request_inner(method, path, body, Reply::Complete)).await
    }

    /// Internal transport only. The service must fill the status marker
    /// after adjusting playback, before sending the final public response.
    pub(crate) async fn request_for_service(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        self.while_open(self.request_inner(method, path, body, Reply::Service)).await
    }

    async fn request_inner(&self, method: &str, path: &str, body: Value, reply: Reply) -> Result<Value> {
        let path = path.split('?').next().unwrap_or_default().trim_end_matches('/');
        let active = self.snapshot().active().to_owned();
        match (method, path) {
            (_, "/api/collections") => self.collections(method, "", body, reply).await,
            (_, path) if path.starts_with("/api/collections/") => {
                self.collections(method, &path["/api/collections/".len()..], body, reply).await
            }
            ("GET", "/api/queue/export") => Ok(queue::export(&self.snapshot().queue)),
            ("POST", "/api/queue/inspect") => {
                let _slot = self.0.inspecting.try_acquire().context("Дождитесь проверки предыдущих ссылок.")?;
                tokio::time::timeout(Duration::from_secs(25),
                    anime::inspect(&self.0.client, body["url"].as_str().unwrap_or_default().trim())
                ).await.context("Сайт не ответил вовремя.")?
            }
            ("POST", "/api/queue") => {
                let _slot = self.0.inspecting.try_acquire().context("Дождитесь проверки предыдущих ссылок.")?;
                let addition = tokio::time::timeout(Duration::from_secs(55),
                    sources::add(&self.0.layout, &self.0.client, &body, &self.0.pending)
                ).await.context("Не удалось получить список вовремя.")??;
                match addition {
                    sources::Addition::Ask(ask) => Ok(json!({"ask": ask})),
                    sources::Addition::Items(items) => self.add(active, items, reply).await,
                }
            }
            ("POST", "/api/queue/local") => {
                let paths = body["paths"].as_array().context("Выберите файлы.")?;
                let added = media::local_files(&self.0, paths).await?;
                self.add(active, added, reply).await
            }
            ("POST", "/api/queue/import") => {
                let count = self.change(move |store| {
                    let rows = queue::imported(&body)?;
                    let count = rows.len();
                    if body["asCollection"] == true {
                        let name = body["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("Импорт");
                        store.persist_active_mode()?;
                        store.lists.create(name, rows, &store.config["loopMode"])?;
                    } else {
                        store.append(rows, &active)?;
                    }
                    Ok(count)
                }).await?;
                self.schedule_repair();
                Ok(self.added(json!(count), reply))
            }
            ("POST", "/api/queue/move") => {
                self.change(move |store| store.edit_queue(|items| {
                    let from = queue::position(items, body["id"].as_str().unwrap_or_default())?;
                    let to = (config::number(&body["to"]).unwrap_or(0.).round() as usize).min(items.len() - 1);
                    if from != to { let item = items.remove(from); items.insert(to, item); }
                    Ok(())
                })).await?;
                self.warm_queue();
                Ok(reply.status(self))
            }
            ("GET" | "POST", path) if path.starts_with("/api/queue/") && path.ends_with("/tracks") => {
                let id = path.strip_prefix("/api/queue/").and_then(|tail| tail.strip_suffix("/tracks"))
                    .context("Ролик не найден в очереди.")?;
                self.tracks(id, (method == "POST").then_some(body)).await
            }
            ("DELETE", path) if path == "/api/queue" || path.starts_with("/api/queue/") => {
                let id = path.strip_prefix("/api/queue/").map(str::to_owned);
                let removed = self.change(move |store| {
                    ensure!(store.lists.active == active, "Другая коллекция уже открыта.");
                    let mut removed = Vec::new();
                    store.edit_queue(|items| {
                        if let Some(id) = id {
                            if let Ok(index) = queue::position(items, &id) { removed.push(items.remove(index)); }
                        } else {
                            removed = std::mem::take(items);
                        }
                        Ok(())
                    })?;
                    Ok(removed)
                }).await?;
                self.drop_uploads(&removed).await;
                self.schedule_repair();
                self.warm_queue();
                Ok(reply.status(self))
            }
            ("POST", "/api/cache/clear") => {
                self.stop_prefetch();
                let _download = self.0.download.lock().await;
                self.refresh_storage(true).await?;
                Ok(reply.status(self))
            }
            ("POST", "/api/parsers/check") => {
                let data = anime::check(&self.0.client).await;
                *self.0.parsers.lock().unwrap() = data.clone();
                self.notify();
                Ok(data)
            }
            _ => bail!("Неизвестная команда медиатеки."),
        }
    }

    /// Automatic progression is cancellable by dropping this future. No probe
    /// is detached, and a manual selection can still retry a failed source.
    pub async fn resolve_next(&self, current: &str) -> Result<Option<(String, Value)>> {
        self.resolve_next_excluding(current,&HashSet::new()).await
    }

    pub(crate) async fn resolve_next_excluding(&self, current: &str, failed: &HashSet<String>) -> Result<Option<(String, Value)>> {
        self.while_open(self.next_inner(current, failed)).await
    }

    async fn next_inner(&self, current: &str, failed: &HashSet<String>) -> Result<Option<(String, Value)>> {
        let generation = {
            let mut slot = self.0.next_watch.lock().unwrap();
            slot.take();
            self.0.next_generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
        };
        let snap = self.snapshot();
        let mut attempted = HashSet::new();
        if !failed.is_empty() {
            for item in snap.queue.iter() {
                if item["id"].as_str().is_some_and(|id|failed.contains(id))
                    && let Some(source)=item["sourceUrl"].as_str() {
                    attempted.insert(source);
                }
            }
        }
        let mut offline = std::collections::HashSet::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        for (index, item) in queue::successors(&snap.queue, current, &snap.config["loopMode"]).enumerate() {
            if index % 32 == 31 { tokio::task::yield_now().await; }
            if generation != self.0.next_generation.load(Ordering::Acquire) { return Ok(None); }
            let Some(id) = item["id"].as_str() else { continue };
            if failed.contains(id) { continue; }
            let Some(source) = item["sourceUrl"].as_str() else { continue };
            if item["unavailable"] == true && item["missing"] != true { continue; }
            if !attempted.insert(source) { continue; }
            if item["local"] == true && !offline.is_empty()
                && offline.contains(&storage::retry_group(Path::new(source))) { continue; }
            ensure!(snap.same_play_order(&self.snapshot()), "Очередь уже изменилась.");
            let result = tokio::time::timeout_at(deadline, self.resolve_item(&snap, item.clone()))
                .await.context("Истекло время поиска доступного ролика.")?;
            if let Err(error) = &result && item["local"] == true && media::unreachable_disk(error) {
                offline.insert(storage::retry_group(Path::new(source)));
            }
            if let Ok(media) = result {
                if generation != self.0.next_generation.load(Ordering::Acquire) { return Ok(None); }
                ensure!(snap.same_play_order(&self.snapshot()), "Очередь уже изменилась.");
                self.arm_next(generation, item, &media, media["higherQuality"] == true);
                return Ok(Some((id.to_owned(), media)));
            }
        }
        Ok(None)
    }

    pub async fn resolve(&self, id: &str) -> Result<Value> {
        let snap = self.snapshot();
        // Changing collections does not interrupt the current track. A seek or
        // quality change can still reopen it until the engine advances.
        let item = snap.item(id).or_else(|error| {
            self.0.cache.lock().unwrap().playing_item.as_ref()
                .filter(|item| item["id"] == id).cloned().ok_or(error)
        })?;
        self.resolve_item(&snap, item).await
    }

    /// Ordered navigation may skip a vanished file. A direct click remains
    /// exact: failure to open a selected page must not play another title.
    pub(crate) async fn resolve_available(&self, first: &str) -> Result<(String, Value)> {
        let snap=self.snapshot();
        let queue=&snap.queue;
        let start=queue.iter().position(|row|row["id"]==first).context("Ролик удалён из очереди.")?;
        let wrap=if snap.config["loopMode"]=="all" {start}else{0};
        let deadline=tokio::time::Instant::now()+Duration::from_secs(30);
        let mut offline=std::collections::HashSet::new();
        for (index,item) in queue[start..].iter().chain(&queue[..wrap]).enumerate() {
            if index%32==31 {tokio::task::yield_now().await;}
            let Some(id)=item["id"].as_str() else {continue;};
            let Some(source)=item["sourceUrl"].as_str() else {continue;};
            if item["unavailable"]==true && item["missing"]!=true {continue;}
            let local=item["local"]==true;
            if local && !offline.is_empty() && offline.contains(&storage::retry_group(Path::new(source))) {continue;}
            let result=tokio::time::timeout_at(deadline,self.resolve_item(&snap,item.clone()))
                .await.context("Истекло время поиска доступного ролика.")?;
            match result {
                Ok(media)=>{
                    let current=self.snapshot();
                    ensure!(snap.active()==current.active() && current.item(id)?["sourceUrl"]==source,
                        "Очередь уже изменилась.");
                    return Ok((id.to_owned(),media));
                }
                Err(error) if local=>{
                    if media::unreachable_disk(&error) {offline.insert(storage::retry_group(Path::new(source)));}
                }
                Err(error)=>return Err(error),
            }
        }
        anyhow::bail!("В очереди нет доступных роликов.")
    }

    // Keep an on-air source tied to the same permanent queue entry across
    // edits. Do not follow a reused id into a different page or collection.
    fn extracted_item(&self,id:&str,media:&Value)->Option<(Arc<Snapshot>,Value)> {
        let expected=media["resolvedFor"]["key"].as_str()?;
        if media["live"]==true {return None;}
        let snap=self.snapshot();
        let item=snap.item(id).ok().or_else(||self.0.cache.lock().unwrap().playing_item.as_ref()
            .filter(|entry|entry["id"]==id).cloned())?;
        if item["local"]==true || item["direct"]==true || item["live"]==true
            || cache::key(item["sourceUrl"].as_str()?)!=expected {return None;}
        Some((snap,item))
    }

    pub(crate) async fn reselect_for_edit(&self,id:&str,media:&Value)->Option<Value> {
        let target=&media["resolvedFor"];
        if !target.is_object() || media["hasVideo"]!=true {return None;}
        let snap=self.snapshot();
        let height=sources::height(&snap.config);
        let fps=if snap.config["mediaFps"]==30 {30}else{60};
        if target["height"]==height && target["fps"]==fps {return None;}
        let (snap,item)=self.extracted_item(id,media)?;
        // A cached movie already at the target requires neither a new
        // network lookup nor another disk probe. Never exchange a usable
        // local track for an inferior online rendition.
        if media["cached"]==true && !cache::needs_upgrade(&item,media,&snap.config) {return None;}
        let fresh=tokio::time::timeout(Duration::from_millis(1850),self.resolve_item(&snap,item)).await.ok()?.ok()?;
        // A disappearing format must never turn a playing video into just
        // audio, switch movies, or drop an existing audio track on an edit.
        if fresh["hasVideo"]!=true || (media["hasAudio"]==true && fresh["hasAudio"]!=true)
            || fresh["live"]==true || fresh["resolvedFor"]["key"]!=target["key"]
            || (media["cached"]==true && !cache::improves(media,&fresh,&snap.config))
            || matches!((media["duration"].as_f64(),fresh["duration"].as_f64()),
                (Some(a),Some(b)) if (a-b).abs()>2.0_f64.max(a*0.02)) {return None;}
        Some(fresh)
    }

    pub(crate) fn retry_failed_resolution(&self,id:&str,failed:&Value)->bool {
        // An FPS/quality change clears the lookup cache. The encoder may
        // still hold the previous rendition. A verified source identity is
        // sufficient to re-resolve it without deleting a newer entry.
        failed["cached"]!=true &&
            (self.invalidate_failed_resolution(id,failed) || self.extracted_item(id,failed).is_some())
    }

    /// Discard just the network inputs that failed to start. Another caller
    /// may have refreshed them since the engine received its copy.
    pub(crate) fn invalidate_failed_resolution(&self, id: &str, failed: &Value) -> bool {
        const INPUTS: [&str; 5] = ["combinedUrl", "videoUrl", "audioUrl", "headers","audioHeaders"];
        if failed["cached"] == true || failed["live"] == true
            || !INPUTS[..3].iter().any(|field| failed[*field].as_str().and_then(queue::web_url).is_some())
        {
            return false;
        }
        let snap = self.snapshot();
        let mut state = self.0.cache.lock().unwrap();
        let Some(item) = snap.queue.iter().find(|row| row["id"] == id)
            .or_else(|| state.playing_item.as_ref().filter(|row| row["id"] == id)) else { return false; };
        if item["local"] == true || item["direct"] == true || item["live"] == true { return false; }
        let Some(source) = item["sourceUrl"].as_str() else { return false; };
        let key = cache::key(source);
        if failed["resolvedFor"]["key"].as_str().is_some_and(|expected|expected!=key) {
            return false;
        }
        if !state.resolved.get(&key).is_some_and(|(_, current)| {
            INPUTS.iter().all(|field| current[*field] == failed[*field])
        }) {
            return false;
        }
        let previous=state.resolved.remove(&key);
        if failed["higherQuality"] == true {
            // The original file is still usable. Give it priority on retry.
            state.defer_upgrade(key, std::time::Duration::from_secs(45));
        } else if let Some((until,mut previous))=previous && until>std::time::Instant::now()
            && previous["combinedFallback"].is_object() {
            // Use only the fallback of the exact cache entry that failed.
            // remember() rechecks the combined URL's own expiry. Resolution
            // will still prefer any file completed in the meantime.
            let alternate=previous["combinedFallback"].take();
            state.remember(key,alternate);
        }
        true
    }

    async fn resolve_item(&self, snap: &Snapshot, item: Value) -> Result<Value> {
        self.while_open(self.resolve_inner(snap, item)).await
    }

    async fn resolve_inner(&self, snap: &Snapshot, mut item: Value) -> Result<Value> {
        if item["search"].is_string() && item["foundUrl"].is_null()
            && let Some(local) = sources::matching_file(&snap.queue, &item)
        {
            item = local.clone();
        }
        let source = item["sourceUrl"].as_str().context("Ролик не найден.")?.to_owned();
        let external = item["subtitle"]["kind"] == "external";
        if item["local"] == true {
            let path = Path::new(&source);
            let stamp = media::file_stamp(path).await.context("Файл не найден. Проверьте подключение диска.")?;
            if external && !media::valid_subtitle(&item["subtitle"]).await {
                item.as_object_mut().unwrap().remove("subtitle");
            }
            let inspected = if item["missing"] == true || item["unavailable"] == true || item["probed"] != true {
                let (info, _) = media::inspect_cached(&self.0.layout, &self.0.cache, path, stamp, false).await?;
                media::update_info(&mut item, &info);
                ensure!(item["unavailable"] != true, "В файле нет звука и видео.");
                self.commit_repairs(snap.active().to_owned(), vec![item.clone()]).await?;
                Some(info)
            } else {
                let cached=stamp.and_then(|s| self.0.cache.lock().unwrap().inspection(path,s).map(|(info,_)|info));
                // 0.62.x lists retain the codec but not the dimensions or
                // frame rate. After a relaunch, recover that information on
                // first use only. Never rescan a collection, wait behind a
                // thumbnail, or make an optional probe a playback requirement.
                if cached.is_none() && stamp.is_some() && item["videoCodec"]=="h264"
                    && item["hasVideo"]!=false && !storage::network_path(path)
                    && let Ok(_slot)=self.0.probe.try_lock()
                {
                    tokio::time::timeout(Duration::from_millis(180),
                        media::inspect_cached(&self.0.layout,&self.0.cache,path,stamp,false))
                        .await.ok().and_then(Result::ok).map(|(info,_)|info)
                }else{cached}
            };
            // A file replaced in place may have different tracks and length.
            // Use this inspection only for playback, without editing the list.
            if let Some(info)=&inspected {
                for key in ["hasVideo","hasAudio","duration"] {
                    if !info[key].is_null(){item[key]=info[key].clone();}
                }
            }
            let mut media = media::combined(&item, &source, false);
            if let Some(info) = inspected { media::video_info(&mut media, &info); }
            return Ok(media);
        }
        if external && !media::valid_subtitle(&item["subtitle"]).await {
            item.as_object_mut().unwrap().remove("subtitle");
        }
        if item["live"] == true || item["direct"] == true { return Ok(media::combined(&item, &source, false)); }
        let key = cache::key(&source);
        let slot = usize::from_str_radix(&key[1..3], 16).unwrap_or_default() % self.0.resolving.len();
        let _slot = self.0.resolving[slot].lock().await;
        let root = self.0.layout.cache(&snap.config);
        let file_key = key.clone();
        // A missing optional cache must not take the online source down.
        let local = if storage::network_path(&root) && !self.0.cache.lock().unwrap().disk.ready.contains(&file_key) {
            None
        } else {
            tokio::time::timeout(Duration::from_millis(1200), tokio::task::spawn_blocking(move ||
                cache::media_path(&root, &file_key))).await.ok().and_then(|task| task.ok()).flatten()
        };
        if let Some(path) = local
            && let Some(file) = path.to_str()
        {
            if let Ok((info, start)) = self.inspect_file(&path, true).await
                && (info["hasAudio"] == true || info["hasVideo"] == true)
            {
                if let Some(video) = self.better_stream(snap, &item, &info, &key).await {
                    self.save_metadata(snap.active(), &item, &video);
                    return Ok(video);
                }
                self.save_metadata(snap.active(), &item, &info);
                media::update_info(&mut item, &info);
                let mut media = media::combined(&item, file, true);
                media::video_info(&mut media, &info);
                media["startAt"] = json!(start);
                media["resolvedFor"]=json!({"key":key,"height":sources::height(&snap.config),
                    "fps":if snap.config["mediaFps"]==30 {30}else{60}});
                return Ok(media);
            }
        }
        if let Some((until, previous)) = self.0.cache.lock().unwrap().resolved.get(&key)
            && *until > std::time::Instant::now()
        {
            let mut media = previous.clone();
            media::controls(&item, &mut media);
            self.save_metadata(snap.active(), &item, &media);
            return Ok(media);
        }
        let media = tokio::time::timeout(Duration::from_secs(25),
            sources::resolve(&self.0.layout, &self.0.client, &item, &snap.config)
        ).await.context("Источник видео не ответил вовремя.")??;
        let current = self.snapshot();
        if current.config["mediaQuality"] == snap.config["mediaQuality"]
            && current.config["mediaFps"] == snap.config["mediaFps"]
        {
            self.0.cache.lock().unwrap().remember(key.clone(), media.clone());
            if item["anime"] == true { self.schedule_duration(snap.active(), &item, &media, key); }
        }
        self.save_metadata(snap.active(), &item, &media);
        Ok(media)
    }

    pub async fn upload(
        &self, name: &str, content_length: Option<u64>, reader: impl AsyncRead + Unpin,
    ) -> Result<Value> {
        self.while_open(self.receive_upload(name, content_length, reader, Reply::Complete)).await
    }

    /// Phone responses already build a filtered status from the service.
    pub(crate) async fn upload_for_service(
        &self, name: &str, content_length: Option<u64>, reader: impl AsyncRead + Unpin,
    ) -> Result<Value> {
        self.while_open(self.receive_upload(name, content_length, reader, Reply::Service)).await
    }

    async fn receive_upload(
        &self, name: &str, content_length: Option<u64>, mut reader: impl AsyncRead + Unpin, reply: Reply,
    ) -> Result<Value> {
        let _slot = self.0.upload.try_lock().context("Дождитесь окончания загрузки предыдущего файла.")?;
        let active = self.snapshot().active().to_owned();
        let name = upload_name(name)?;
        let dir = self.0.layout.data.join("uploads");
        tokio::fs::create_dir_all(&dir).await?;
        ensure!(storage::ordinary_dir(&dir), "Неверная папка загрузки.");
        let max = fs2::available_space(&dir)?.saturating_sub(2 * cache::GIB);
        ensure!(content_length.is_none_or(|n| n <= max), "На компьютере не хватает места для этого файла.");
        let target = dir.join(format!("{}-{name}", &storage::id()[..8]));
        let ext = Path::new(&name).extension().unwrap_or_default().to_string_lossy();
        let tmp = tempfile::Builder::new().prefix(".upload-").suffix(&format!(".{ext}")).tempfile_in(&dir)?;
        let mut file = tokio::fs::File::from_std(tmp.reopen()?);
        let mut buf = vec![0u8; 128 * 1024];
        let mut received = 0u64;
        loop {
            let n = tokio::time::timeout(Duration::from_secs(60), reader.read(&mut buf))
                .await.context("Передача файла прервалась.")??;
            if n == 0 { break; }
            received += n as u64;
            ensure!(received <= max, "На компьютере не хватает места для этого файла.");
            ensure!(content_length.is_none_or(|expected| received <= expected), "Размер файла больше ожидаемого.");
            file.write_all(&buf[..n]).await?;
        }
        ensure!(received > 0 && content_length.is_none_or(|n| n == received), "Файл пришёл не полностью, попробуйте ещё раз.");
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        let mut items = media::local_files(&self.0, &[json!(tmp.path())]).await?;
        ensure!(items[0]["unavailable"] != true, "Файл не удалось прочитать. Это не видео и не звук.");
        items[0]["title"] = json!(name);
        items[0]["sourceUrl"] = json!(target);
        let added = items.clone();
        self.change(move |store| {
            let _saved = tmp.persist_noclobber(&target).map_err(|e| e.error)?;
            if let Err(error) = store.append(items, &active) {
                drop(_saved);
                let _ = std::fs::remove_file(target);
                return Err(error);
            }
            Ok(())
        }).await?;
        self.schedule_repair();
        Ok(self.added(Value::Array(added), reply))
    }
}

fn upload_name(raw: &str) -> Result<String> {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let safe = last.replace(|c: char| c.is_control() || "<>:\"|?*".contains(c), "_");
    let safe = safe.trim();
    let (mut start, mut units) = (safe.len(), 0);
    for (index, ch) in safe.char_indices().rev() {
        units += ch.len_utf16();
        if units > 120 { break; }
        start = index;
    }
    let name = &safe[start..];
    ensure!(queue::media_file(Path::new(name)), "Нужен видео- или аудиофайл (mp4, mkv, webm, mov, mp3 и т. п.).");
    Ok(name.to_owned())
}
