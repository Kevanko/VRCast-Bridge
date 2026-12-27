//! Background jobs hold weak references to the profile. Closing the window or
//! changing the active collection cancels pending work without a polling loop.

use super::{Library, cache, media, queue, sources, storage};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::time::sleep;

pub(super) struct NextWatch {
    generation: u64,
    id: String,
    key: String,
    after: Instant,
    ignore_ready: bool,
}

impl Library {
    /// Ask for format metadata only, never re-download or evict the original
    /// cache entry on a preset change. This runs under the per-source lock.
    /// A blocked endpoint or an unchanged source falls back to local bytes.
    pub(super) async fn better_stream(
        &self, snap: &super::Snapshot, item: &Value, file: &Value, key: &str,
    ) -> Option<Value> {
        if !cache::needs_upgrade(item, file, &snap.config) { return None; }
        let now = Instant::now();
        let previous = {
            let state = self.0.cache.lock().unwrap();
            if state.upgrade_retry.get(key).is_some_and(|at| *at > now)
                || state.backoff.get(key).is_some_and(|(_, at)| *at > now)
                || state.offline_until.is_some_and(|until| until > now)
            {
                return None;
            }
            state.resolved.get(key).filter(|(until, _)| *until > now).map(|(_, v)| v.clone())
        };
        let mut candidate = if let Some(previous) = previous {
            previous
        } else {
            if std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1")
                || std::env::var_os("VRCAST_NO_PREFETCH").is_some()
            {
                return None;
            }
            let result = tokio::time::timeout(Duration::from_secs(3),
                sources::resolve(&self.0.layout, &self.0.client, item, &snap.config)).await;
            let current = self.snapshot();
            if current.config["mediaQuality"] != snap.config["mediaQuality"]
                || current.config["mediaFps"] != snap.config["mediaFps"] { return None; }
            let mut state = self.0.cache.lock().unwrap();
            let Ok(Ok(stream)) = result else {
                // A disconnected network should not add a timeout to each
                // transition in an otherwise usable offline playlist.
                state.offline_until = Some(Instant::now() + Duration::from_secs(45));
                return None;
            };
            state.remember(key.to_owned(), stream.clone());
            if !state.resolved.contains_key(key) { return None; }
            stream
        };
        if !cache::improves(file, &candidate, &snap.config) {
            self.0.cache.lock().unwrap().defer_upgrade(key.to_owned(), Duration::from_secs(1800));
            return None;
        }
        media::controls(item, &mut candidate);
        candidate["higherQuality"] = json!(true);
        Some(candidate)
    }

    /// Only run once per newly resolved user-selected episode. A slow
    /// manifest cannot delay the first frame or a transition to this item.
    pub(super) fn schedule_duration(&self, active: &str, item: &Value, media: &Value, key: String) {
        if item["anime"] != true || media["live"] == true || !media["duration"].is_null()
            || std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1")
        { return; }
        let Some(url) = media["combinedUrl"].as_str().and_then(queue::web_url)
            .filter(|url| url.path().to_ascii_lowercase().ends_with(".m3u8")) else { return; };
        let weak = Arc::downgrade(&self.0);
        let client = self.0.client.clone();
        let stop = self.0.cancel.clone();
        let item = item.clone();
        let active = active.to_owned();
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = stop.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(3), super::anime::hls_duration(&client, &url)) => result,
            };
            let (Ok(Some(duration)), Some(shared)) = (result, weak.upgrade()) else { return; };
            let lib = Library(shared);
            {
                let mut cache = lib.0.cache.lock().unwrap();
                let Some((_, current)) = cache.resolved.get_mut(&key) else { return; };
                if current["combinedUrl"] != url.as_str() || !current["duration"].is_null() { return; }
                current["duration"] = json!(duration);
            }
            lib.save_metadata(&active, &item, &json!({"duration":duration}));
        });
    }

    /// Completing metadata must never delay opening the stream. Re-evaluate
    /// after acquiring the writer, so a newer title/cover wins a race.
    pub(super) fn save_metadata(&self, active: &str, item: &Value, media: &Value) {
        let fields = sources::supplement(item, media);
        if fields.is_empty() { return; }
        let partial = Value::Object(fields);
        let source = item["sourceUrl"].clone();
        let active = active.to_owned();
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let Some(shared) = weak.upgrade() else { return };
            let _ = Library(shared).change(move |store| {
                if store.lists.active != active { return Ok(()); }
                store.edit_queue(|items| {
                    for target in items.iter_mut().filter(|row| row["sourceUrl"] == source) {
                        let patch = sources::supplement(target, &partial);
                        target.as_object_mut().unwrap().extend(patch);
                    }
                    Ok(())
                })
            }).await;
        });
    }

    pub(super) fn arm_next(&self, generation: u64, item: &Value, media: &Value, ignore_ready: bool) {
        if item["local"] == true || item["direct"] == true || item["live"] == true
            || media["cached"] == true || media["live"] == true
            || !["combinedUrl", "videoUrl", "audioUrl"].iter()
                .any(|field| media[*field].as_str().and_then(queue::web_url).is_some())
        {
            return;
        }
        let (Some(id), Some(url)) = (item["id"].as_str(), item["sourceUrl"].as_str()) else { return };
        let key = cache::key(url);
        let earliest = Instant::now() + Duration::from_secs(30);
        let after = self.0.cache.lock().unwrap().resolved.get(&key)
            .map_or(earliest, |(until, _)| (*until).max(earliest));
        let mut slot = self.0.next_watch.lock().unwrap();
        if generation == self.0.next_generation.load(Ordering::Acquire) {
            *slot = Some(NextWatch { generation, id: id.into(), key, after, ignore_ready });
        }
    }

    /// One cancellable change to a previously returned online successor. A
    /// local/cache hit is terminal. A renewed URL arms exactly one further
    /// wait. Subscribing before checking disk state closes the completion race.
    pub async fn watch_next(&self, id: &str) -> Result<Option<Value>> {
        let mut events = self.subscribe();
        let mut watch = {
            let mut slot = self.0.next_watch.lock().unwrap();
            if slot.as_ref().is_none_or(|watch| watch.id != id) { return Ok(None); }
            slot.take().unwrap()
        };
        let snap = self.snapshot();
        loop {
            if watch.generation != self.0.next_generation.load(Ordering::Acquire)
                || !snap.same_play_order(&self.snapshot())
            {
                return Ok(None);
            }
            let ready = self.0.cache.lock().unwrap().disk.ready.contains(&watch.key);
            if !ready { watch.ignore_ready = false; }
            let renew = Instant::now() >= watch.after;
            if renew || (ready && !watch.ignore_ready) {
                let current = self.snapshot();
                let item = current.item(id)?;
                let media = self.resolve_item(&current, item.clone()).await?;
                if watch.generation != self.0.next_generation.load(Ordering::Acquire)
                    || !snap.same_play_order(&self.snapshot())
                {
                    return Ok(None);
                }
                if media["cached"] == true { return Ok(Some(media)); }
                // The scan may have seen a file which disappeared or failed
                // its probe. Never spin on that stale ready bit.
                watch.ignore_ready = true;
                if renew {
                    self.arm_next(watch.generation, &item, &media, ready);
                    return Ok(Some(media));
                }
            }
            tokio::select! {
                _ = self.0.cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep_until(watch.after.into()) => {}
                result = events.recv() => {
                    if matches!(result, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    pub(super) fn stop_prefetch(&self) {
        let mut stop = self.0.warm_stop.lock().unwrap();
        self.0.warm_generation.fetch_add(1, Ordering::Relaxed);
        stop.cancel();
        *stop = self.0.cancel.child_token();
    }

    pub(super) fn refresh_storage(&self, clear: bool) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        // Keep only the newest automatic scan, not one retained full queue
        // per pending event. An explicit clear always targets its own root.
        let cancelled = {
            let mut active = self.0.scan_stop.lock().unwrap();
            active.cancel();
            *active = self.0.cancel.child_token();
            if clear { self.0.cancel.clone() } else { active.clone() }
        };
        let expected = clear.then(|| self.0.layout.cache(&self.snapshot().config));
        let weak = Arc::downgrade(&self.0);
        let scan = self.0.scan.clone();
        async move {
            let slot = tokio::select! {
                biased;
                _ = cancelled.cancelled() => return Ok(()),
                permit = scan.lock_owned() => permit,
            };
            let Some(shared) = weak.upgrade() else { return Ok(()); };
            let snap = shared.snapshot.read().unwrap().clone();
            let root = shared.layout.cache(&snap.config);
            anyhow::ensure!(expected.is_none_or(|path| path == root), "Папка кеша изменилась. Повторите очистку.");
            let state = shared.cache.clone();
            drop(shared);
            let stop = cancelled.clone();
            let (_slot, disk) = tokio::task::spawn_blocking(move || {
                let disk = cache::scan_active(root, &snap.config, &snap.queue,
                    |key| state.lock().unwrap().protected(key), clear, || stop.is_cancelled());
                (slot, disk)
            }).await?;
            if cancelled.is_cancelled() { return Ok(()); }
            let Some(shared) = weak.upgrade() else { return Ok(()); };
            let snapshot = shared.snapshot.read().unwrap().clone();
            if shared.layout.cache(&snapshot.config) == disk.root {
                shared.cache.lock().unwrap().set_disk(disk);
                let _ = shared.events.send(());
            }
            Ok(())
        }
    }

    pub(super) fn scan_storage(&self, clear: bool) {
        if tokio::runtime::Handle::try_current().is_err() { return; }
        let task = self.refresh_storage(clear);
        tokio::spawn(async move { let _ = task.await; });
    }

    pub(super) fn warm_queue(&self) {
        self.warm_queue_after_add(&[]);
    }

    pub(super) fn warm_queue_after_add(&self, added: &[Value]) {
        if std::env::var_os("VRCAST_NO_PREFETCH").is_some()
            || std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1")
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        self.schedule_prefetch(added);
    }

    pub(super) fn schedule_prefetch(&self, added:&[Value]) {
        let generation = self.0.warm_generation.clone();
        let state = self.0.cache.clone();
        let (snap, candidates, user_action, stop) = {
            let mut stop = self.0.warm_stop.lock().unwrap();
            let user_action = generation.fetch_add(1, Ordering::Relaxed) + 1;
            let snap = self.snapshot();
            let cache = state.lock().unwrap();
            let idle = cache.playing.is_none() && !self.0.broadcasting.load(Ordering::Acquire);
            // A concurrent edit can remove an item after it was appended.
            let candidates = if let Some((id, _)) = &cache.playing {
                prefetch(&snap.queue, id, &snap.config["loopMode"])
            } else if idle {
                let new_ids: HashSet<_> = added.iter().filter_map(|row| row["id"].as_str()).collect();
                let preferred = if new_ids.is_empty() { &[][..] } else { snap.queue.as_slice() };
                let preferred = preferred.iter().filter(|row| row["id"].as_str().is_some_and(|id| new_ids.contains(id)));
                idle_prefetch(preferred.chain(snap.queue.iter()), &cache)
            } else {
                Vec::new()
            };
            let stale = cache.downloading.keys().any(|key| {
                if idle {
                    // Finish an earlier download if its URL is still in this queue.
                    !snap.keys.iter().any(|(_, in_queue)| in_queue.as_ref() == Some(key))
                } else {
                    !candidates.iter().any(|row| cache::key(row["sourceUrl"].as_str().unwrap_or_default()) == *key)
                }
            });
            if stale {
                stop.cancel();
                *stop = self.0.cancel.child_token();
            }
            (snap, candidates, user_action, stop.clone())
        };
        if candidates.is_empty() { return; }
        let weak = Arc::downgrade(&self.0);
        let layout = self.0.layout.clone();
        let client = self.0.client.clone();
        let events = self.0.events.clone();
        let download = self.0.download.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = sleep(Duration::from_millis(1500)) => {}
            }
            for item in candidates {
                if generation.load(Ordering::Relaxed) != user_action || stop.is_cancelled() { break; }
                let key = cache::key(item["sourceUrl"].as_str().unwrap_or_default());
                let _slot = tokio::select! {
                    _ = stop.cancelled() => return,
                    permit = download.lock() => permit
                };
                if generation.load(Ordering::Relaxed) != user_action || stop.is_cancelled() { break; }
                let playing = {
                    let mut cache = state.lock().unwrap();
                    if !download_due(&cache, &key, Instant::now())
                        || cache.disk.free.is_some_and(|free| free < 3 * cache::GIB)
                        || cache.disk.size >= cache::limit(&snap.config, cache.disk.size, cache.disk.free)
                    {
                        continue;
                    }
                    cache.begin(&key, item["id"].as_str().unwrap_or_default().to_owned());
                    cache.playing.is_some()
                };
                let job = cache::Job { key: key.clone(), state: state.clone(), events: events.clone() };
                let _ = events.send(());
                let prepared = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    result = cache::prepare_download(&layout, &client, &item, &snap.config, playing) => result
                };
                if stop.is_cancelled() { return; }
                // Cache clear waits on this same slot. A pending atomic rename
                // must finish before the slot can be released by cancellation.
                let result = match prepared {
                    Ok(prepared) => prepared.commit().await,
                    Err(error) => Err(error),
                };
                drop(job);
                match result {
                    Ok((path, stamp, info, start)) => {
                        if let Some(shared) = weak.upgrade() {
                            Library(shared).save_metadata(snap.active(), &item, &info);
                        }
                        let mut cache = state.lock().unwrap();
                        cache.backoff.remove(&key);
                        if let Some(stamp) = stamp {
                            cache.store_inspection(path, stamp, info, Some(start));
                        }
                    }
                    Err(_) => {
                        state.lock().unwrap().failed(&key);
                        continue;
                    }
                }
                let Some(task) = weak.upgrade().map(|shared| Library(shared).refresh_storage(false)) else { return };
                let _ = task.await;
            }
        });
    }

    pub(super) async fn commit_repairs(&self, active: String, changed: Vec<Value>) -> Result<()> {
        self.change(move |store| {
            if active != store.lists.active { return Ok(()); }
            let data = store.layout.data.clone();
            let rows = changed.iter().filter_map(|row| row["id"].as_str().map(|id| (id, row))).collect::<HashMap<_, _>>();
            store.edit_queue(|items| {
                for item in items {
                    let Some(fresh) = item["id"].as_str().and_then(|id| rows.get(id)) else { continue };
                    if item["sourceUrl"] != fresh["sourceUrl"] { continue; }
                    for key in ["hasVideo", "hasAudio", "hasPicture", "missing", "unavailable", "probed", "duration",
                        "videoCodec", "audioCodec", "audioTracks", "subTracks"]
                    {
                        if let Some(value) = fresh.get(key) { item[key] = value.clone(); }
                    }
                    if fresh["thumbnail"].is_string() && (!fresh["thumbnail"].as_str().unwrap_or_default().is_empty()
                        || !queue::valid_thumb(&data, item["thumbnail"].as_str().unwrap_or_default()))
                    {
                        item["thumbnail"] = fresh["thumbnail"].clone();
                    }
                }
                Ok(())
            })
        }).await
    }

    pub(super) fn schedule_repair(&self) {
        let stop = {
            let mut current = self.0.repair_stop.lock().unwrap();
            current.cancel();
            if self.0.broadcasting.load(Ordering::Acquire) || tokio::runtime::Handle::try_current().is_err() {
                return;
            }
            *current = self.0.cancel.child_token();
            current.clone()
        };
        let snap = self.snapshot();
        if !snap.queue.iter().any(|row| row["local"] == true || row["search"].is_string()) { return; }
        let weak = Arc::downgrade(&self.0);
        let slot = self.0.probe.clone();
        let layout = self.0.layout.clone();
        let client = self.0.client.clone();
        let state = self.0.cache.clone();
        let can_probe = self.0.tools.lock().unwrap()["ffprobe"] == true;
        let can_preview = self.0.tools.lock().unwrap()["ffmpeg"] == true;
        tokio::spawn(async move {
            // Avoid competing with startup and with repeated import/activate
            // actions. A broadcast cancels even this initial delay.
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = sleep(Duration::from_millis(450)) => {}
            }
            let mut changed = Vec::new();
            let mut drives = storage::DriveKinds::default();
            let thumbs = existing_thumbs(&layout.data, &snap.queue, &stop).await;
            let mut last_commit = Instant::now();
            for row in snap.queue.iter() {
                if stop.is_cancelled() { return; }
                let Some(source) = row["sourceUrl"].as_str() else { continue };
                let thumb = row["thumbnail"].as_str().unwrap_or_default();
                let id = row["id"].as_str().unwrap_or_default();
                let mut item;
                if row["local"] == true {
                    if drives.network(Path::new(source)) { continue; }
                    let valid_thumb = if let Some(file) = queue::thumb_file(&layout.data, thumb) {
                        match &thumbs {
                            Some(existing) => existing.contains(&file),
                            None => tokio::fs::symlink_metadata(file).await.is_ok_and(|m| m.is_file()),
                        }
                    } else { queue::web_url(thumb).is_some() };
                    let probe = can_probe && (row["unavailable"] == true || row["duration"].is_null() || row["probed"] != true);
                    let preview = !valid_thumb && can_preview && possible_picture(row);
                    if !probe && !preview && (valid_thumb || thumb.is_empty()) { continue; }
                    if state.lock().unwrap().preview_retry.get(id).is_some_and(|until| *until > Instant::now()) { continue; }
                    item = row.clone();
                    if !valid_thumb { item["thumbnail"] = json!(""); }
                    if item["missing"] != true && (probe || preview) {
                        let _permit = tokio::select! {
                            _ = stop.cancelled() => return,
                            permit = slot.lock() => permit
                        };
                        if probe {
                            let info = tokio::select! {
                                _ = stop.cancelled() => return,
                                info = async {
                                    let path = Path::new(source);
                                    let stamp = media::file_stamp(path).await?;
                                    media::inspect_cached(&layout, &state, path, stamp, false).await
                                } => info
                            };
                            match info {
                                Ok((info, _)) => {
                                    media::update_info(&mut item, &info);
                                    if item["duration"].is_null() || item["unavailable"] == true {
                                        state.lock().unwrap().preview_failed(id);
                                    }
                                }
                                Err(_) => {
                                    state.lock().unwrap().preview_failed(id);
                                    item["unavailable"] = json!(true);
                                    item["probed"] = json!(true);
                                }
                            }
                        }
                        if !valid_thumb && can_preview && possible_picture(&item) && item["unavailable"] != true {
                            let result = tokio::select! {
                                _ = stop.cancelled() => return,
                                thumb = media::thumbnail(&layout, &item, Path::new(source)) => thumb
                            };
                            match result {
                                Ok(thumb) => item["thumbnail"] = json!(thumb),
                                Err(_) => state.lock().unwrap().preview_failed(id),
                            }
                        }
                    }
                } else if row["search"].is_string() && thumb.is_empty()
                    && std::env::var_os("VRCAST_NO_PREFETCH").is_none()
                    && std::env::var("VRCAST_OFFLINE").as_deref() != Ok("1")
                {
                    if state.lock().unwrap().preview_retry.get(id).is_some_and(|until| *until > Instant::now()) { continue; }
                    let cover = tokio::select! {
                        _ = stop.cancelled() => return,
                        cover = sources::spotify_cover(&client, source) => cover
                    };
                    let Some(cover) = cover else {
                        state.lock().unwrap().preview_failed(id);
                        continue;
                    };
                    item = row.clone();
                    item["thumbnail"] = json!(cover);
                } else { continue; }
                if &item != row { changed.push(item); }
                if repair_due(snap.queue.len(), changed.len(), last_commit.elapsed()) {
                    if stop.is_cancelled() { return; }
                    let Some(shared) = weak.upgrade() else { return };
                    let _ = Library(shared).commit_repairs(snap.active().to_owned(), std::mem::take(&mut changed)).await;
                    last_commit = Instant::now();
                }
            }
            if !changed.is_empty() && !stop.is_cancelled() && let Some(shared) = weak.upgrade() {
                let _ = Library(shared).commit_repairs(snap.active().to_owned(), changed).await;
            }
        });
    }

    pub(super) async fn drop_uploads(&self, items: &[Value]) {
        let dir = self.0.layout.data.join("uploads");
        let mut pending = items.iter().filter(|row| row["local"] == true)
            .filter_map(|row| row["sourceUrl"].as_str().map(PathBuf::from))
            .filter(|file| is_upload(&dir, file)).collect::<HashSet<_>>();
        // A removed item can still have an open decoder. Defer deletion until
        // set_playing observes the handoff, even on Unix where unlink succeeds.
        if let Some(path) = self.0.cache.lock().unwrap().playing_item.as_ref()
            .and_then(|row| row["sourceUrl"].as_str())
        {
            let playing = queue::reference_key(path);
            pending.retain(|file| storage::file_key(file) != playing);
        }
        if pending.is_empty() { return; }
        for delay in [0, 60, 150, 300, 600] {
            if delay != 0 { sleep(Duration::from_millis(delay)).await; }
            let result = self.change(move |store| {
                store.lists.recovery.protect_uploads(&mut pending)?;
                if pending.is_empty() { return Ok(pending); }
                let mut references = pending.iter()
                    .map(|file| storage::file_key(file)).collect::<HashSet<_>>();
                store.lists.visit_sources(|row| {
                    if !references.is_empty() && row["local"] == true && let Some(path) = row["sourceUrl"].as_str() {
                        references.remove(&queue::reference_key(path));
                    }
                })?;
                pending.retain(|file| references.contains(&storage::file_key(file)));
                let folder = store.layout.data.join("uploads");
                if storage::ordinary_dir(&folder) {
                    pending.retain(|file| {
                        file.symlink_metadata().is_ok_and(|m| m.is_file()) && std::fs::remove_file(file).is_err()
                    });
                } else {
                    pending.clear();
                }
                Ok(pending)
            }).await;
            match result {
                Ok(files) if !files.is_empty() => pending = files,
                _ => return,
            }
        }
    }
}

fn is_upload(dir: &Path, file: &Path) -> bool {
    if file.parent() != Some(dir) || !queue::media_file(file) { return false; }
    file.file_name().and_then(|n| n.to_str()).and_then(|s| s.split_once('-'))
        .is_some_and(|(prefix, rest)| prefix.len() == 8 && prefix.bytes().all(|n| n.is_ascii_hexdigit()) && !rest.is_empty())
}

fn possible_picture(item: &Value) -> bool {
    item["hasVideo"] != false || item["hasPicture"] != false
}

fn download_due(cache: &cache::State, key: &str, now: Instant) -> bool {
    !cache.disk.ready.contains(key) && !cache.downloading.contains_key(key)
        && cache.backoff.get(key).is_none_or(|(_, until)| *until <= now)
}

fn idle_prefetch<'a>(items: impl Iterator<Item = &'a Value>, cache: &cache::State) -> Vec<Value> {
    let now = Instant::now();
    let mut keys = HashSet::new();
    items.filter(|item| cache::eligible(item)).filter(|item| {
        let key = cache::key(item["sourceUrl"].as_str().unwrap_or_default());
        download_due(cache, &key, now) && keys.insert(key)
    }).take(4).cloned().collect()
}

fn prefetch(queue: &[Value], id: &str, mode: &Value) -> Vec<Value> {
    let next = queue::successors(queue, id, mode).find(|item| item["unavailable"] != true);
    let current = queue::position(queue, id).ok().map(|i| &queue[i]["sourceUrl"]);
    next.filter(|item| cache::eligible(item) && Some(&item["sourceUrl"]) != current)
        .cloned().into_iter().collect()
}

/// Rewriting a full 10k-entry profile once per twelve repaired covers can
/// amplify a single fast scan into 834 JSON writes. Group bursts by size,
/// while still showing slow probes within the usual three-second interval.
fn repair_due(rows: usize, changed: usize, since: Duration) -> bool {
    changed > 0 && (changed >= rows.div_ceil(8).clamp(12, 2048) || since >= Duration::from_secs(3))
}

/// One directory pass instead of thousands of Tokio filesystem tasks.
/// A large queue may also repeat just a few covers: check those paths once.
async fn existing_thumbs(
    data: &Path, queue: &Arc<Vec<Value>>, stop: &tokio_util::sync::CancellationToken,
) -> Option<HashSet<PathBuf>> {
    if queue.len() < 32 || stop.is_cancelled() { return None; }
    let (data, rows, stop) = (data.to_owned(), queue.clone(), stop.clone());
    tokio::task::spawn_blocking(move || {
        let mut wanted = HashSet::new();
        for row in rows.iter().filter(|row| row["local"] == true) {
            if stop.is_cancelled() { return None; }
            if let Some(path) = row["thumbnail"].as_str().and_then(|url| queue::thumb_file(&data, url)) {
                wanted.insert(path);
            }
        }
        let dir = data.join("thumbs");
        if !storage::ordinary_dir(&dir) { return Some(HashSet::new()); }
        if wanted.len() < 32 {
            wanted.retain(|path| !stop.is_cancelled() && path.symlink_metadata().is_ok_and(|m| m.is_file()));
            return Some(wanted);
        }
        let mut existing = HashSet::new();
        for entry in std::fs::read_dir(dir).ok()? {
            if stop.is_cancelled() { return None; }
            let entry = entry.ok()?;
            let path = entry.path();
            if wanted.contains(&path) && entry.file_type().ok()?.is_file() {
                existing.insert(path);
                if existing.len() == wanted.len() { break; }
            }
        }
        Some(existing)
    }).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online_queue() -> (tempfile::TempDir, Library, String) {
        let dir = tempfile::tempdir().unwrap();
        let source = "https://example.invalid/fixture";
        let rows = json!([{"id":"online","sourceUrl":source,"duration":600}]);
        std::fs::write(dir.path().join("queue.json"), rows.to_string()).unwrap();
        let lib = Library::open(dir.path().to_owned(), dir.path().join("tools")).unwrap();
        let key = cache::key(source);
        lib.0.cache.lock().unwrap().remember(key.clone(), json!({
            "combinedUrl":"https://example.invalid/fixture.mp4",
            "cached":false, "live":false, "duration":600
        }));
        (dir, lib, key)
    }

    #[tokio::test]
    async fn quality_switch_preserves_original_media_and_never_uses_an_inferior_online_copy() {
        let (dir, lib, key) = online_queue();
        let folder = dir.path().join("media-cache").join(&key);
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("source.mp4");
        let original = [9u8; 2048];
        std::fs::write(&file, original).unwrap();
        let stamp = cache::FileStamp::from(&file.metadata().unwrap()).unwrap();
        let local = media::parse_info(&json!({"streams":[
            {"codec_type":"video","height":480,"avg_frame_rate":"0/0","r_frame_rate":"30000/1001"},
            {"codec_type":"audio","codec_name":"aac"}
        ],"format":{"duration":600}}));
        let alternate = sources::format_media(&json!({"requested_formats":[
            {"url":"https://example.invalid/video","vcodec":"avc1","acodec":"none","height":1080,"fps":60},
            {"url":"https://example.invalid/audio","vcodec":"none","acodec":"aac"}
        ],"duration":600}), &lib.queue()[0]).unwrap();
        assert_eq!(alternate["height"], 1080);
        assert!((local["fps"].as_f64().unwrap() - 29.97003).abs() < 0.001);
        let select = |value: &Value| {
            let mut state = lib.0.cache.lock().unwrap();
            state.store_inspection(file.clone(), stamp, local.clone(), Some(0.75));
            state.remember(key.clone(), value.clone());
        };
        lib.configure(json!({"mediaQuality":"480p","mediaFps":30})).await.unwrap();
        select(&alternate);
        let small = lib.resolve("online").await.unwrap();
        assert_eq!(small["cached"], true);
        assert_eq!(small["startAt"], 0.75);
        lib.configure(json!({"mediaQuality":"1080p","mediaFps":60})).await.unwrap();
        assert!(!lib.0.cache.lock().unwrap().resolved.contains_key(&key));
        select(&alternate);
        let large = lib.resolve_next("previous").await.unwrap().unwrap().1;
        assert_eq!(large["cached"], false);
        assert_eq!(large["videoUrl"], alternate["videoUrl"]);
        assert!(lib.0.next_watch.lock().unwrap().as_ref().unwrap().ignore_ready);
        lib.0.cache.lock().unwrap().offline_until = Some(Instant::now() + Duration::from_secs(60));
        assert_eq!(lib.resolve("online").await.unwrap()["combinedUrl"], json!(file));
        lib.0.cache.lock().unwrap().offline_until = None;
        let mut worse = alternate;
        worse["hasAudio"] = json!(false);
        select(&worse);
        assert_eq!(lib.resolve("online").await.unwrap()["cached"], true);
        assert!(lib.0.cache.lock().unwrap().upgrade_retry.contains_key(&key));
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }

    #[tokio::test]
    async fn pending_online_successor_is_replaced_once_when_the_cache_arrives() {
        let (dir, lib, key) = online_queue();
        let (id, media) = lib.resolve_next("previous").await.unwrap().unwrap();
        assert_eq!(media["cached"], false);
        let watch = lib.watch_next(&id);
        tokio::pin!(watch);
        tokio::select! {
            biased;
            _ = &mut watch => panic!("a cache miss must sleep"),
            _ = tokio::task::yield_now() => {}
        }
        // A second listener cannot busy-loop or steal an in-flight handoff.
        assert!(lib.watch_next(&id).await.unwrap().is_none());
        let cache_dir = dir.path().join("media-cache").join(&key);
        std::fs::create_dir(&cache_dir).unwrap();
        let path = cache_dir.join("source.mp4");
        std::fs::write(&path, [42u8; 2048]).unwrap();
        let stamp = cache::FileStamp::from(&path.metadata().unwrap()).unwrap();
        lib.0.cache.lock().unwrap().store_inspection(
            path.clone(), stamp, json!({"duration":600, "hasVideo":true,"hasAudio":true}), Some(2.2));
        lib.refresh_storage(false).await.unwrap();
        let updated = tokio::time::timeout(Duration::from_secs(5), watch).await.unwrap().unwrap().unwrap();
        assert_eq!(updated["combinedUrl"], json!(path));
        assert_eq!(updated["cached"], true);
        assert_eq!(updated["startAt"], 2.2);
        assert!(lib.watch_next(&id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn successor_renewal_arms_a_future_deadline_and_a_reorder_cancels_the_wait() {
        let (_dir, lib, _) = online_queue();
        let (id, _) = lib.resolve_next("previous").await.unwrap().unwrap();
        lib.0.next_watch.lock().unwrap().as_mut().unwrap().after = Instant::now();
        assert_eq!(lib.watch_next(&id).await.unwrap().unwrap()["cached"], false);
        assert!(lib.0.next_watch.lock().unwrap().as_ref().unwrap().after > Instant::now() + Duration::from_secs(25));
        let watch = lib.watch_next(&id);
        tokio::pin!(watch);
        tokio::select! {
            biased;
            _ = &mut watch => panic!("renewal must not loop"),
            _ = tokio::task::yield_now() => {}
        }
        lib.request("DELETE", "/api/queue", Value::Null).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), watch).await.unwrap().unwrap().is_none());
    }

    #[test]
    fn idle_prefetch_prioritizes_new_uncached_urls_and_fills_available_slots() {
        let queue = (0..10).map(|id| json!({"id": id.to_string(),
            "sourceUrl": format!("https://example.invalid/{id}"), "duration": 30,
            "direct": id == 0})).collect::<Vec<_>>();
        let mut state = cache::State::default();
        let key = |id: usize| cache::key(queue[id]["sourceUrl"].as_str().unwrap());
        state.disk.ready.extend([key(1), key(2)]);
        state.failed(&key(3));
        state.begin(&key(9), "9".into());
        let added = [queue[8].clone(), queue[9].clone(), queue[8].clone()];
        let candidates = idle_prefetch(added.iter().chain(&queue), &state);
        assert_eq!(candidates, [queue[8].clone(), queue[4].clone(), queue[5].clone(), queue[6].clone()]);
    }

    #[test]
    fn prefetch_never_duplicates_the_active_stream_and_wraps_only_in_repeat_all() {
        let queue = (0..5).map(|id| json!({"id":id.to_string(),
            "sourceUrl":format!("https://example.invalid/{id}"),"duration":30}))
            .collect::<Vec<_>>();
        let once = json!("once");
        assert_eq!(prefetch(&queue,"1",&once), queue[2..3]);
        assert!(prefetch(&queue,"1",&json!("one")).is_empty());
        assert!(prefetch(&queue,"4",&once).is_empty());
        assert_eq!(prefetch(&queue,"4",&json!("all")), queue[..1]);
        assert!(prefetch(&queue[..1],"0",&json!("all")).is_empty());
        assert_eq!(prefetch(&queue,"old",&once), queue[..1]);
    }

    #[test]
    fn repair_bursts_are_bounded_by_collection_size_and_elapsed_time() {
        assert!(!repair_due(10000, 0, Duration::from_secs(10)));
        assert!(!repair_due(10000, 12, Duration::from_secs(1)));
        assert!(repair_due(10000, 1, Duration::from_secs(3)));
        assert!(repair_due(50, 12, Duration::ZERO));
        for count in [1000usize, 2000, 10000] {
            let mut pending = 0;
            let mut writes = 0;
            for _ in 0..count {
                pending += 1;
                if repair_due(count, pending, Duration::ZERO) {
                    pending = 0;
                    writes += 1;
                }
            }
            assert_eq!(writes, 8);
            assert_eq!(pending, 0);
        }
    }

    #[tokio::test]
    async fn preview_index_excludes_missing_files_and_directories() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("thumbs");
        std::fs::create_dir(&dir).unwrap();
        let rows = (0..64).map(|i| json!({"local":true,"thumbnail":format!("/thumbs/{i}.jpg?v=12")}))
            .collect::<Vec<_>>();
        std::fs::write(dir.join("1.jpg"), b"fixture").unwrap();
        std::fs::write(dir.join("unrelated.jpg"), b"fixture").unwrap();
        std::fs::create_dir(dir.join("2.jpg")).unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let tiny = Arc::new(rows[..2].to_vec());
        let repeated = Arc::new(vec![rows[1].clone(); 1000]);
        let large = Arc::new(rows);
        assert!(existing_thumbs(root.path(), &tiny, &stop).await.is_none());
        for list in [&large, &repeated] {
            assert_eq!(existing_thumbs(root.path(), list, &stop).await, Some(HashSet::from([dir.join("1.jpg")])));
        }
        stop.cancel();
        assert!(existing_thumbs(root.path(), &large, &stop).await.is_none());
        assert!(possible_picture(&json!({"hasVideo":false, "hasPicture":true})));
        let audio = media::parse_info(&json!({"streams":[{"codec_type":"audio","codec_name":"flac"}]}));
        assert!(!possible_picture(&audio));
    }
}
