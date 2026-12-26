//! Background jobs hold weak references to the profile. Closing the window or
//! changing the active collection cancels pending work without a polling loop.

use super::{Library, cache, media, queue, sources};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::time::sleep;

impl Library {
    pub(super) fn refresh_storage(&self, clear: bool) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let state = self.0.cache.clone();
        let events = self.0.events.clone();
        let snap = self.snapshot();
        let root = self.0.layout.cache(&snap.config);
        let scan = self.0.scan.clone();
        let cancelled = self.0.cancel.clone();
        async move {
            let _slot = scan.lock().await;
            if cancelled.is_cancelled() { return Ok(()); }
            let protected = state.lock().unwrap().protected();
            let disk = tokio::task::spawn_blocking(move ||
                cache::scan(root, &snap.config, &snap.queue, &protected, clear)).await?;
            state.lock().unwrap().disk = disk;
            let _ = events.send(());
            Ok(())
        }
    }

    pub(super) fn scan_storage(&self, clear: bool) {
        if tokio::runtime::Handle::try_current().is_err() { return; }
        let task = self.refresh_storage(clear);
        tokio::spawn(async move { let _ = task.await; });
    }

    pub(super) fn warm_queue(&self) {
        let generation = self.0.warm_generation.clone();
        let user_action = generation.fetch_add(1, Ordering::Relaxed) + 1;
        if std::env::var_os("VRCAST_NO_PREFETCH").is_some()
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        let snap = self.snapshot();
        let state = self.0.cache.clone();
        let playing = state.lock().unwrap().playing.as_ref().map(|p| p.0.clone());
        let index = playing.as_deref().and_then(|id| queue::position(&snap.queue, id).ok()).unwrap_or_default();
        let candidates = snap.queue.iter().skip(index).take(4).filter(|v| cache::eligible(v)).cloned().collect::<Vec<_>>();
        if candidates.is_empty() { return; }
        let weak = Arc::downgrade(&self.0);
        let layout = self.0.layout.clone();
        let client = self.0.client.clone();
        let events = self.0.events.clone();
        let download = self.0.download.clone();
        let stop = self.0.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = sleep(Duration::from_millis(1500)) => {}
            }
            for item in candidates {
                if generation.load(Ordering::Relaxed) != user_action || stop.is_cancelled() { break; }
                let key = cache::key(item["sourceUrl"].as_str().unwrap_or_default());
                let _slot = download.lock().await;
                if generation.load(Ordering::Relaxed) != user_action || stop.is_cancelled() { break; }
                let playing = {
                    let mut cache = state.lock().unwrap();
                    if cache.disk.ready.contains(&key) || cache.downloading.contains_key(&key)
                        || cache.backoff.get(&key).is_some_and(|(_, until)| *until > Instant::now())
                        || cache.disk.free.is_some_and(|free| free < 3 * cache::GIB)
                        || cache.disk.size >= cache::limit(&snap.config, cache.disk.size, cache.disk.free)
                    {
                        continue;
                    }
                    cache.downloading.insert(key.clone(), item["id"].as_str().unwrap_or_default().to_owned());
                    cache.playing.is_some()
                };
                let job = cache::Job { key: key.clone(), state: state.clone(), events: events.clone() };
                let _ = events.send(());
                let result = tokio::select! {
                    _ = stop.cancelled() => return,
                    result = cache::download(&layout, &client, &item, &snap.config, playing) => result
                };
                drop(job);
                if result.is_err() {
                    state.lock().unwrap().failed(&key);
                    continue;
                }
                state.lock().unwrap().backoff.remove(&key);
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
                    for key in ["hasVideo", "hasAudio", "missing", "unavailable", "probed", "duration",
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
        let generation = self.0.repair_generation.clone();
        let revision = generation.fetch_add(1, Ordering::Relaxed) + 1;
        if tokio::runtime::Handle::try_current().is_err() { return; }
        let snap = self.snapshot();
        if !snap.queue.iter().any(|row| row["local"] == true || row["search"].is_string()) { return; }
        let weak = Arc::downgrade(&self.0);
        let slot = self.0.probe.clone();
        let layout = self.0.layout.clone();
        let client = self.0.client.clone();
        let stop = self.0.cancel.clone();
        let can_probe = self.0.tools.lock().unwrap()["ffprobe"] == true;
        let can_preview = self.0.tools.lock().unwrap()["ffmpeg"] == true;
        tokio::spawn(async move {
            let mut changed = Vec::new();
            for row in snap.queue.iter() {
                if generation.load(Ordering::Relaxed) != revision || stop.is_cancelled() { break; }
                let Some(source) = row["sourceUrl"].as_str() else { continue };
                let mut item = row.clone();
                let thumb = item["thumbnail"].as_str().unwrap_or_default();
                if item["local"] == true {
                    let valid_thumb = if let Some(file) = queue::thumb_file(&layout.data, thumb) {
                        tokio::fs::symlink_metadata(file).await.is_ok_and(|m| m.is_file())
                    } else { queue::web_url(thumb).is_some() };
                    if !valid_thumb { item["thumbnail"] = json!(""); }
                    if item["missing"] != true {
                        let _permit = slot.lock().await;
                        if can_probe && (item["unavailable"] == true || item["duration"].is_null() || item["probed"] != true) {
                            let info = tokio::select! {
                                _ = stop.cancelled() => return,
                                info = media::probe(&layout, source, false) => info
                            };
                            match info {
                                Ok(info) => media::update_info(&mut item, &info),
                                Err(_) => {
                                    item["unavailable"] = json!(true);
                                    item["probed"] = json!(true);
                                }
                            }
                        }
                        if !valid_thumb && can_preview && item["unavailable"] != true {
                            let result = tokio::select! {
                                _ = stop.cancelled() => return,
                                thumb = media::thumbnail(&layout, &item, Path::new(source)) => thumb
                            };
                            if let Ok(thumb) = result { item["thumbnail"] = json!(thumb); }
                        }
                    }
                } else if item["search"].is_string() && thumb.is_empty()
                    && std::env::var_os("VRCAST_NO_PREFETCH").is_none()
                {
                    let cover = tokio::select! {
                        _ = stop.cancelled() => return,
                        cover = sources::spotify_cover(&client, source) => cover
                    };
                    if let Some(cover) = cover { item["thumbnail"] = json!(cover); }
                }
                if &item != row { changed.push(item); }
                if changed.len() >= 12 {
                    let Some(shared) = weak.upgrade() else { return };
                    let _ = Library(shared).commit_repairs(snap.active().to_owned(), std::mem::take(&mut changed)).await;
                }
            }
            if !changed.is_empty() && let Some(shared) = weak.upgrade() {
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
            pending.remove(Path::new(path));
        }
        if pending.is_empty() { return; }
        for delay in [0, 60, 150, 300, 600] {
            if delay != 0 { sleep(Duration::from_millis(delay)).await; }
            let result = self.change(move |store| {
                store.lists.visit_sources(|row| {
                    if row["local"] == true && let Some(path) = row["sourceUrl"].as_str() {
                        pending.remove(Path::new(path));
                    }
                })?;
                let folder = store.layout.data.join("uploads");
                if folder.symlink_metadata().is_ok_and(|m| m.is_dir()) {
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
