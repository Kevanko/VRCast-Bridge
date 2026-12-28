//! Event-driven disk accounting. Only recognised media files inside cache keys
//! are removable. Never traverse links or recurse into unrelated directories.

use super::config::number;
use super::media;
use super::queue::{media_file, web_url};
use super::sources;
use super::storage::{Layout, ordinary_dir};
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast;

pub(super) const MIB: u64 = 1024 * 1024;
pub(super) const GIB: u64 = MIB * 1024;

pub(super) fn key(source: &str) -> String {
    // Compatibility identifier only. File integrity uses SHA-256 separately.
    let digest = format!("{:x}", Sha1::digest(source.as_bytes()));
    format!("u{}", &digest[..24])
}

fn valid_key(key: &str) -> bool {
    key.len() == 25 && key.starts_with('u') &&
        key[1..].bytes().all(|n| n.is_ascii_digit() || (b'a'..=b'f').contains(&n))
}

fn managed(path: &Path) -> bool {
    path.file_stem().is_some_and(|s| s == "source") && media_file(path)
}

pub(super) fn media_path(root: &Path, key: &str) -> Option<PathBuf> {
    if !valid_key(key) || !ordinary_dir(root) { return None; }
    checked_media_path(root, key)
}

fn checked_media_path(root: &Path, key: &str) -> Option<PathBuf> {
    let dir = root.join(key);
    if !ordinary_dir(&dir) { return None; }
    let file = dir.join("source.mp4");
    if file.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 1024) { return Some(file); }
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path())
        .find(|path| managed(path) && path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 1024))
}

#[derive(Default)]
pub(super) struct Disk {
    pub root: PathBuf,
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub size: u64,
    pub ready: HashSet<String>,
    drives: Vec<String>,
}

impl Disk {
    pub fn free_space(&self) -> Value {
        let mb = |size| (size + MIB / 2) / MIB;
        json!({"freeMb": self.free.map(mb), "totalMb": self.total.map(mb),
            "low": self.free.is_some_and(|bytes| bytes < 3000 * MIB)})
    }
}

#[derive(Default)]
pub(super) struct State {
    pub disk: Disk,
    pub playing: Option<(String, String)>,
    pub playing_item: Option<Value>,
    pub downloading: HashMap<String, String>,
    pub backoff: HashMap<String, (u8, Instant)>,
    pub upgrade_retry: HashMap<String, Instant>,
    pub offline_until: Option<Instant>,
    pub resolved: HashMap<String, (Instant, Value)>,
    inspected: HashMap<PathBuf, Inspection>,
    pub preview_retry: HashMap<String, Instant>,
    view: Option<CacheView>,
}

pub(super) type QueueKeys = Vec<(String, Option<String>)>;

struct CacheView {
    keys: Weak<QueueKeys>,
    value: Value,
    ready: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp(u64, SystemTime);

impl FileStamp {
    pub fn from(meta: &fs::Metadata) -> Option<Self> {
        if !meta.is_file() { return None; }
        Some(Self(meta.len(), meta.modified().ok()?))
    }
}

struct Inspection {
    stamp: FileStamp,
    checked: Instant,
    info: Value,
    start: Option<f64>,
}

/// Honour a provider's shorter URL lifetime. Leave enough time for FFmpeg
/// to connect and open both independently signed audio and video streams.
fn lifetime(media: &Value, now: u64) -> Duration {
    if media["live"] == true { return Duration::ZERO; }
    let mut seconds = 720u64;
    for field in ["combinedUrl", "videoUrl", "audioUrl"] {
        let Some(url) = media[field].as_str().and_then(web_url) else { continue };
        for (name, value) in url.query_pairs() {
            if matches!(name.to_ascii_lowercase().as_str(), "expire" | "expires" | "exp")
                && let Ok(timestamp) = value.parse::<u64>()
                && timestamp > 1_000_000_000
            {
                seconds = seconds.min(timestamp.saturating_sub(now).saturating_sub(30));
            }
        }
    }
    Duration::from_secs(seconds)
}

impl State {
    pub fn protected(&self, key: &str) -> bool {
        self.downloading.contains_key(key) || self.playing.as_ref().is_some_and(|(_, active)| active == key)
    }

    pub fn set_disk(&mut self, disk: Disk) {
        self.view = None;
        self.disk = disk;
    }

    fn set_downloading(&mut self, key: &str, id: Option<String>) {
        self.view = None;
        if let Some(id) = id { self.downloading.insert(key.to_owned(), id); }
        else { self.downloading.remove(key); }
    }

    pub fn begin(&mut self, key: &str, id: String) {
        self.set_downloading(key, Some(id));
    }

    pub fn status(&mut self, layout: &Layout, config: &Value, queue: &Arc<QueueKeys>) -> Value {
        let view = self.refresh_view(layout, config, queue);
        let mut result = view.value.clone();
        result["readyIds"] = Value::Array(view.ready.iter().map(|&index| Value::String(queue[index].0.clone())).collect());
        result
    }

    pub fn display(&mut self, layout: &Layout, config: &Value, queue: &Arc<QueueKeys>) -> Value {
        self.refresh_view(layout, config, queue).value.clone()
    }

    fn refresh_view(&mut self, layout: &Layout, config: &Value, queue: &Arc<QueueKeys>) -> &CacheView {
        if self.view.as_ref().is_some_and(|view| {
            view.keys.as_ptr() == Arc::as_ptr(queue)
                && view.value["root"] == config["cacheRoot"] && view.value["limitGb"] == config["cacheLimitGb"]
        }) {
            return self.view.as_ref().unwrap();
        }
        let mut local = 0;
        let mut ready = Vec::new();
        for (index, (_, key)) in queue.iter().enumerate() {
            match key {
                None => local += 1,
                Some(key) if self.disk.ready.contains(key) && !self.downloading.contains_key(key) => ready.push(index),
                _ => {}
            }
        }
        let value = json!({
            "root": config["cacheRoot"], "path": layout.cache(config), "drives": self.disk.drives,
            "sizeMb": self.disk.size.div_ceil(MIB), "limitGb": config["cacheLimitGb"],
            "ready": ready.len() + local, "total": queue.len(),
            "downloading": self.downloading.values().collect::<Vec<_>>()
        });
        self.view.insert(CacheView { keys: Arc::downgrade(queue), value, ready })
    }

    pub fn failed(&mut self, key: &str) {
        if self.backoff.len() >= 512 {
            self.backoff.retain(|_, (_, retry)| *retry > Instant::now());
            if self.backoff.len() >= 512
                && let Some(oldest) = self.backoff.iter().min_by_key(|(_, (_, at))| *at).map(|(key, _)| key.clone())
            {
                self.backoff.remove(&oldest);
            }
        }
        let tries = self.backoff.get(key).map(|p| p.0).unwrap_or_default().saturating_add(1);
        let minutes = match tries { 1 => 5, 2 => 30, _ => 120 };
        self.backoff.insert(key.to_owned(), (tries, Instant::now() + Duration::from_secs(60 * minutes)));
    }

    pub fn defer_upgrade(&mut self, key: String, delay: Duration) {
        let now = Instant::now();
        if self.upgrade_retry.len() >= 512 {
            self.upgrade_retry.retain(|_, at| *at > now);
            if self.upgrade_retry.len() >= 512
                && let Some(oldest) = self.upgrade_retry.iter().min_by_key(|(_, at)| *at).map(|(key, _)| key.clone())
            {
                self.upgrade_retry.remove(&oldest);
            }
        }
        self.upgrade_retry.insert(key, now + delay);
    }

    pub fn preview_failed(&mut self, id: &str) {
        let now = Instant::now();
        if self.preview_retry.len() >= 4096 { self.preview_retry.retain(|_, until| *until > now); }
        if self.preview_retry.len() < 4096 {
            self.preview_retry.insert(id.to_owned(), now + Duration::from_secs(600));
        }
    }

    pub fn remember(&mut self, key: String, value: Value) {
        let now = Instant::now();
        let ttl = lifetime(&value, SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs());
        self.resolved.retain(|_, (until, _)| *until > now);
        if ttl.is_zero() {
            self.resolved.remove(&key);
            return;
        }
        if self.resolved.len() >= 12
            && let Some(oldest) = self.resolved.iter().min_by_key(|(_, (time, _))| time).map(|(key, _)| key.clone())
        {
            self.resolved.remove(&oldest);
        }
        self.resolved.insert(key, (now + ttl, value));
    }

    pub fn inspection(&mut self, path: &Path, stamp: FileStamp) -> Option<(Value, Option<f64>)> {
        let entry = self.inspected.get_mut(path)?;
        if entry.stamp != stamp { return None; }
        entry.checked = Instant::now();
        Some((entry.info.clone(), entry.start))
    }

    pub fn store_inspection(&mut self, path: PathBuf, stamp: FileStamp, info: Value, start: Option<f64>) {
        if self.inspected.len() >= 16 && !self.inspected.contains_key(&path)
            && let Some(oldest) = self.inspected.iter().min_by_key(|(_, entry)| entry.checked)
                .map(|(key, _)| key.clone())
        {
            self.inspected.remove(&oldest);
        }
        self.inspected.insert(path, Inspection { stamp, checked: Instant::now(), info, start });
    }
}

pub(super) fn limit(config: &Value, size: u64, free: Option<u64>) -> u64 {
    match number(&config["cacheLimitGb"]).filter(|n| *n > 0.) {
        Some(gb) => (gb.min(200.) * GIB as f64) as u64,
        None => free.map_or(4 * GIB, |free| size.saturating_add(free.saturating_sub(15 * GIB)).clamp(GIB, 100 * GIB)),
    }
}

fn cache_keys(root: &Path, queue: &[Value], cancelled: &impl Fn() -> bool) -> HashSet<String> {
    let mut keys = HashSet::new();
    let mut legacy = HashSet::new();
    let Ok(dirs) = fs::read_dir(root) else { return keys };
    for entry in dirs.flatten() {
        if cancelled() { return keys; }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if valid_key(&name) {
            keys.insert(name);
        } else if name.len() == 36 && uuid::Uuid::parse_str(&name).is_ok() {
            legacy.insert(name);
        }
    }
    // Modern profiles never have UUID cache directories. Avoid a stat for
    // every online row on every download and every idle transition.
    if legacy.is_empty() { return keys; }
    for item in queue.iter().filter(|v| v["local"] != true) {
        if cancelled() { return keys; }
        let Some(id) = item["id"].as_str().filter(|s| legacy.remove(*s)) else { continue };
        let Some(source) = item["sourceUrl"].as_str() else { continue };
        let name = key(source);
        let to = root.join(&name);
        // A crash between mkdir and rename leaves an empty managed
        // directory. Retry only when it is still empty and not redirected.
        let existing = keys.contains(&name);
        let available = if existing {
            ordinary_dir(&to) && fs::read_dir(&to).is_ok_and(|mut dir| dir.next().is_none())
        } else { !to.exists() };
        if available
            && let Some(file) = checked_media_path(root, id)
            && let Some(filename) = file.file_name()
            && (existing || fs::create_dir(&to).is_ok())
        {
            if fs::rename(&file, to.join(filename)).is_err() {
                if !existing { let _ = fs::remove_dir(&to); }
                continue;
            }
            // Only our media file moves. Unknown siblings in a legacy
            // directory stay where the user left them.
            let _ = fs::remove_dir(root.join(id));
            keys.insert(name);
        }
        if legacy.is_empty() { break; }
    }
    keys
}

#[cfg(test)]
pub(super) fn scan(root: PathBuf, config: &Value, queue: &[Value], protected: &HashSet<String>, clear: bool) -> Disk {
    scan_active(root, config, queue, |key| protected.contains(key), clear, || false)
}

pub(super) fn scan_active(
    root: PathBuf, config: &Value, queue: &[Value], protected: impl Fn(&str) -> bool, clear: bool,
    cancelled: impl Fn() -> bool,
) -> Disk {
    #[cfg(windows)]
    let drives = {
        // Opening every root may wake sleeping disks or block on an offline
        // network mapping. Windows already tracks assigned drive letters.
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        (b'C'..=b'Z').filter(|letter| mask & (1u32 << (*letter - b'A')) != 0)
            .map(|letter| format!("{}:", letter as char)).collect()
    };
    #[cfg(not(windows))]
    let drives = vec![];
    let mut disk = Disk { root, drives, ..Default::default() };
    if cancelled() || !ordinary_dir(&disk.root) { return disk; }
    disk.free = fs2::available_space(&disk.root).ok();
    disk.total = fs2::total_space(&disk.root).ok();
    let mut files = Vec::new();
    for key in cache_keys(&disk.root, queue, &cancelled) {
        if cancelled() { return disk; }
        let Some(path) = checked_media_path(&disk.root, &key) else { continue };
        let Ok(meta) = path.symlink_metadata() else { continue };
        disk.size = disk.size.saturating_add(meta.len());
        disk.ready.insert(key.clone());
        files.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), key, path, meta.len()));
    }
    let capacity = limit(config, disk.size, disk.free);
    if clear || disk.size > capacity {
        if !clear { files.sort_unstable_by_key(|row| row.0); }
        for (_, key, path, bytes) in files {
            if cancelled() { return disk; }
            if !clear && disk.size <= capacity { break; }
            if ordinary_dir(&disk.root) && ordinary_dir(&disk.root.join(&key))
                && !protected(&key) && fs::remove_file(path).is_ok()
            {
                let _ = fs::remove_dir(disk.root.join(&key));
                disk.size = disk.size.saturating_sub(bytes);
                disk.ready.remove(&key);
            }
        }
        disk.free = fs2::available_space(&disk.root).ok();
    }
    disk
}

pub(super) fn eligible(item: &Value) -> bool {
    item["local"] != true && item["direct"] != true && item["live"] != true
        && item["unavailable"] != true && item["missing"] != true && item["hasVideo"] != false
        && item["search"].is_null() && item["foundUrl"].is_null()
        && item["sourceUrl"].as_str().and_then(web_url).is_some_and(|url| url.host_str().is_some_and(|host|
            !matches!(host, "spotify.com" | "music.youtube.com" | "soundcloud.com")
                && !host.ends_with(".spotify.com") && !host.ends_with(".soundcloud.com")))
        && number(&item["duration"]).is_none_or(|n| n <= 25. * 60.)
}

/// 0.62.x keyed the disk cache by URL alone. Use actual measurements, not
/// the preset at the time of download, since a movie may only exist in SD.
pub(super) fn needs_upgrade(item: &Value, file: &Value, config: &Value) -> bool {
    let height = file["height"].as_u64().unwrap_or(0);
    if height == 0 || file["hasVideo"] != true || item["anime"] == true || !eligible(item)
        || item["audioTrack"].as_u64().is_some_and(|i| i > 0) || item["subtitle"]["kind"] == "embedded"
    {
        return false;
    }
    let goal = u64::from(sources::height(config));
    height < goal || (height == goal && config["mediaFps"] == 60
        && number(&file["fps"]).is_some_and(|n| (29.0..=30.5).contains(&n)))
}

pub(super) fn improves(file: &Value, candidate: &Value, config: &Value) -> bool {
    if candidate["hasVideo"] != true || candidate["live"] == true
        || (file["hasAudio"] == true && candidate["hasAudio"] != true)
        || !["combinedUrl", "videoUrl"].iter().any(|key| candidate[*key].as_str().and_then(web_url).is_some())
    {
        return false;
    }
    if let (Some(a), Some(b)) = (number(&file["duration"]), number(&candidate["duration"]))
        && (a - b).abs() > 2.0_f64.max(a * 0.02) { return false; }
    let from = file["height"].as_u64().unwrap_or(0);
    let to = candidate["height"].as_u64().unwrap_or(0);
    if to < from || to > u64::from(sources::height(config)) { return false; }
    let fps = number(&candidate["fps"]);
    let baseline = number(&file["fps"]);
    let target: f64 = if config["mediaFps"] == 30 { 30. } else { 60. };
    if let (Some(a), Some(b)) = (baseline, fps) {
        if b + 0.75 < a.min(target) { return false; }
        if from == to { return b.min(target) > a + 1.; }
    }
    to > from
}

// A format selector can succeed with just the surviving track. A cache
// hit takes priority over future online opens, so publishing it as a
// complete video would make the missing track permanent.
fn complete_transfer(item: &Value, info: &Value) -> bool {
    if info["hasVideo"] != true || (item["hasAudio"] == true && info["hasAudio"] != true) {
        return false;
    }
    if let (Some(expected), Some(actual)) = (number(&item["duration"]), number(&info["duration"]))
        && expected > 0. && actual + 2.0_f64.max(expected * 0.02) < expected {
        return false;
    }
    true
}

/// The UI uses kbit/s, yt-dlp takes KiB/s. Limit a single next-track
/// transfer to approximately twice the selected stream bitrate. The old
/// fixed 4 MiB/s could consume 33.6 Mbit/s even on the lowest preset.
fn prefetch_kib(config: &Value) -> u64 {
    let auto = match (sources::height(config), config["mediaFps"] == 30) {
        (480, true) => 1500,
        (480, false) => 2200,
        (1080, true) => 5500,
        (1080, false) => 8000,
        (_, true) => 3200,
        (_, false) => 4800,
    };
    let kbps = config["videoBitrate"].as_u64().filter(|n| *n != 0).unwrap_or(auto);
    (kbps.saturating_mul(1000) / 4096).clamp(360, 2000)
}

enum Destination {
    Existing(PathBuf),
    New(PathBuf, tempfile::TempDir, u64),
}

fn destination(root: &Path, key: &str, config: &Value) -> Result<Destination> {
    ensure!(valid_key(key), "Неверный ключ кеша.");
    let dir = root.join(key);
    fs::create_dir_all(root)?;
    ensure!(ordinary_dir(root), "Некорректная папка кеша.");
    fs::create_dir_all(&dir)?;
    ensure!(ordinary_dir(&dir), "Некорректная папка кеша.");
    // A background index can be stale during startup or a drive switch.
    // Consult the real destination before spending bandwidth or replacing
    // any bytes. Files managed by an older version stay available offline.
    if let Some(path) = checked_media_path(root, key) { return Ok(Destination::Existing(path)); }
    let out = dir.join("source.mp4");
    super::storage::check_file(&out)?;
    ensure!(!out.try_exists()?, "Файл кеша уже существует.");
    let free = fs2::available_space(&dir)?;
    // Audio, video and the remuxed file coexist during post-processing.
    let allowed = limit(config, 0, Some(free)).min(free.saturating_sub(2 * GIB) / 3);
    ensure!(allowed >= 16 * MIB, "Недостаточно места для кеша.");
    let stage = tempfile::Builder::new().prefix(".download-").tempdir_in(&dir)?;
    Ok(Destination::New(out, stage, allowed))
}

fn publish(file: PathBuf, out: PathBuf, stage: tempfile::TempDir) -> Result<PathBuf> {
    let parent = out.parent().context("Не указана папка кеша.")?;
    ensure!(parent.parent().is_some_and(ordinary_dir) && ordinary_dir(parent) && ordinary_dir(stage.path())
        && stage.path().parent() == Some(parent) && file.parent() == Some(stage.path()),
        "Папка кеша изменилась во время загрузки.");
    super::storage::check_file(&file)?;
    let source = tempfile::TempPath::try_from_path(file)?;
    source.persist_noclobber(&out).map_err(|error| error.error)?;
    drop(stage);
    Ok(out)
}

pub(super) enum PreparedDownload {
    Existing(PathBuf),
    Staged {
        file: PathBuf,
        out: PathBuf,
        stage: tempfile::TempDir,
        stamp: Option<FileStamp>,
        info: Value,
        start: f64,
    },
}

impl PreparedDownload {
    pub async fn commit(self) -> Result<(PathBuf, Option<FileStamp>, Value, f64)> {
        match self {
            Self::Existing(path) => Ok((path, None, Value::Null, 0.)),
            Self::Staged { file, out, stage, stamp, info, start } => {
                let out = tokio::task::spawn_blocking(move || publish(file, out, stage)).await??;
                Ok((out, stamp, info, start))
            }
        }
    }
}

pub(super) async fn prepare_download(
    layout: &Layout, client: &Client, item: &Value, config: &Value, playing: bool,
) -> Result<PreparedDownload> {
    ensure!(eligible(item), "Этот источник не кешируется.");
    let root = layout.cache(config);
    let key = key(item["sourceUrl"].as_str().context("Источник не найден.")?);
    let quota = json!({"cacheLimitGb":config["cacheLimitGb"]});
    let preparing = tokio::task::spawn_blocking(move || destination(&root, &key, &quota));
    let prepared = tokio::time::timeout(Duration::from_secs(4), preparing)
        .await.context("Диск кеша не ответил вовремя.")?;
    let (out, stage, allowed) = match prepared?? {
        Destination::Existing(path) => return Ok(PreparedDownload::Existing(path)),
        Destination::New(out, stage, allowed) => (out, stage, allowed),
    };
    let source = tokio::time::timeout(Duration::from_secs(23), sources::address(client, item))
        .await.context("Источник не ответил вовремя.")??;
    ensure!(web_url(&source).is_some(), "Некорректный адрес видео.");
    let ffmpeg = layout.tool("ffmpeg")?;
    let height = sources::height(config);
    let fps = if config["mediaFps"] == 30 { 30 } else { 60 };
    let cap = format!("[height<=?{height}][fps<=?{fps}]");
    let mut format = format!("bv*[vcodec^=avc1]{cap}+ba[ext=m4a]/b[ext=mp4]{cap}/bv*{cap}+ba/best{cap}/best[height<=?{height}]/worstvideo[height<=?1080]+bestaudio");
    if item["hasAudio"]==false {format.push_str(&format!("/bestvideo{cap}"));}
    let combined = format!("best[ext=mp4]{cap}/best{cap}/best[height<=?{height}]");
    let transfer=|selection:&str,stem:&str,retry:bool| -> Result<_> {
        let mut cmd=layout.command("yt-dlp")?;
        cmd.args(["--ignore-config","--no-warnings","--no-playlist","--no-progress",
            "--retries",if retry {"0"}else{"3"},"--fragment-retries",if retry {"0"}else{"3"},
            "--socket-timeout",if retry {"5"}else{"20"},
            "--concurrent-fragments",if playing {"1"}else{"2"},"--max-filesize"])
            .arg(allowed.to_string()).arg("--ffmpeg-location").arg(&ffmpeg);
        if playing {cmd.arg("--limit-rate").arg(format!("{}K",prefetch_kib(config)));}
        cmd.args(["-f",selection,"--merge-output-format","mp4","--remux-video","mp4","-o"])
            .arg(stage.path().join(format!("{stem}.%(ext)s"))).arg("--").arg(&source);
        Ok(cmd)
    };
    const FAILURE:&str="Не удалось сохранить видео в кеше.";
    let mut cmd=transfer(&format,"source",false)?;
    let file=match media::extractor_output(&mut cmd,900,512*1024,FAILURE).await {
        Ok(_)=>stage.path().join("source.mp4"),
        Err(error) if error.downcast_ref::<media::ExtractorIssue>()==Some(&media::ExtractorIssue::MediaInputDenied)
            && item["hasAudio"]!=false=>{
            // Metadata succeeded but an individual media URL was rejected.
            // Try a single combined rendition once, never a partial file
            // from the split transfer. Respect all original cache limits.
            let mut other=transfer(&combined,"combined",true)?;
            media::extractor_output(&mut other,900,512*1024,FAILURE).await?;
            stage.path().join("combined.mp4")
        }
        Err(error)=>return Err(error),
    };
    let meta = tokio::fs::symlink_metadata(&file).await?;
    ensure!(meta.is_file() && (1025..=allowed).contains(&meta.len()), "Некорректный размер видео.");
    let raw = file.to_str().context("Неверный путь к файлу.")?;
    let (info, start) = tokio::join!(media::probe(layout, raw, false), media::start_at(layout, &file));
    let info = info?;
    let start = start.context("Нет видеокадров в загруженной копии.")?;
    ensure!(complete_transfer(item,&info), "Копия ролика неполная. Воспроизведение продолжится из сети.");
    Ok(PreparedDownload::Staged { file, out, stage, stamp: FileStamp::from(&meta), info, start })
}

pub(super) struct Job {
    pub state: std::sync::Arc<std::sync::Mutex<State>>,
    pub events: broadcast::Sender<()>,
    pub key: String,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.state.lock().unwrap().set_downloading(&self.key, None);
        let _ = self.events.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_disk_indexes_never_trigger_replacement_of_an_existing_movie() {
        let dir = tempfile::tempdir().unwrap();
        let source_key = key("https://example.invalid/synthetic");
        let folder = dir.path().join(&source_key);
        fs::create_dir(&folder).unwrap();
        let existing = folder.join("source.webm");
        fs::write(&existing, [8u8; 2048]).unwrap();
        let Destination::Existing(path) = destination(dir.path(), &source_key, &json!({})).unwrap()
            else { panic!("An existing movie must be reused before making a request") };
        assert_eq!(path, existing);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        let out = folder.join("source.mp4");
        let stage = tempfile::tempdir_in(&folder).unwrap();
        let staged = stage.path().join("source.mp4");
        fs::write(&staged, [7u8; 2048]).unwrap();
        fs::write(&out, b"existing bytes").unwrap();
        assert!(publish(staged, out.clone(), stage).is_err());
        assert_eq!(fs::read(out).unwrap(), b"existing bytes");
        assert_eq!(fs::read(path).unwrap(), [8u8; 2048]);
    }

    #[tokio::test]
    async fn staged_download_is_private_until_committed_and_cleans_up_if_abandoned() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(key("https://example.invalid/synthetic"));
        fs::create_dir(&folder).unwrap();
        let out = folder.join("source.mp4");
        let prepare = || {
            let stage = tempfile::tempdir_in(&folder).unwrap();
            let file = stage.path().join("source.mp4");
            fs::write(&file, [7u8; 2048]).unwrap();
            PreparedDownload::Staged { file, out: out.clone(), stage, stamp: None, info: Value::Null, start: 0. }
        };
        let abandoned = prepare();
        assert!(!out.exists());
        drop(abandoned);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        let committed = prepare();
        assert!(!out.exists());
        assert_eq!(committed.commit().await.unwrap().0, out);
        assert_eq!(fs::read(&out).unwrap(), [7u8; 2048]);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn signed_stream_expires_before_the_first_split_url_and_never_extends_live_playback() {
        let now = 1_800_000_000;
        let signed = json!({
            "videoUrl":"https://media.example.org/stream?expire=1800000090",
            "audioUrl":"https://media.example.org/sound?Expires=1800000045"
        });
        assert_eq!(lifetime(&signed, now), Duration::from_secs(15));
        assert!(lifetime(&signed, now + 15).is_zero());
        assert_eq!(lifetime(&json!({"combinedUrl":"https://example.org/a"}), now), Duration::from_secs(720));
        let mut state = State::default();
        state.remember("film".into(), json!({"title":"Episode"}));
        assert!(state.resolved.contains_key("film"));
        state.remember("film".into(), json!({"live":true}));
        assert!(state.resolved.is_empty());
    }

    #[test]
    fn incomplete_video_never_replaces_the_online_source() {
        let item=json!({"hasVideo":true,"hasAudio":true,"duration":120});
        let mut file=json!({"hasVideo":true,"hasAudio":true,"duration":119.7});
        assert!(complete_transfer(&item,&file));
        file["duration"]=json!(52);
        assert!(!complete_transfer(&item,&file));
        file["duration"]=json!(120);
        file["hasVideo"]=json!(false);
        assert!(!complete_transfer(&item,&file));
        file["hasVideo"]=json!(true);
        file["hasAudio"]=json!(false);
        assert!(!complete_transfer(&item,&file));
        assert!(complete_transfer(&json!({"hasAudio":false}),&file));
    }

    #[test]
    fn preferred_rendition_respects_the_preset_and_excludes_unavailable_and_catalogue_entries() {
        let config = json!({"mediaQuality":"1080p", "mediaFps":60});
        let file = json!({"height":1080, "fps":29.97, "hasVideo":true,"hasAudio":true,"duration":600});
        let next = json!({"height":1080,"fps":59.94,"hasVideo":true,"hasAudio":true,"duration":600,
            "combinedUrl":"https://example.invalid/video.mp4"});
        let item = json!({"sourceUrl":"https://example.invalid/fixture","duration":600});
        assert!(needs_upgrade(&item, &file, &config));
        assert!(improves(&file, &next, &config));
        assert!(!needs_upgrade(&item, &file, &json!({"mediaQuality":"1080p","mediaFps":30})));
        for (field, value) in [
            ("local",json!(true)), ("unavailable",json!(true)), ("missing",json!(true)),
            ("direct",json!(true)), ("live",json!(true)), ("search",json!("catalogue")),
            ("hasVideo",json!(false)), ("foundUrl",json!("https://example.invalid/other")),
            ("sourceUrl",json!("https://OPEN.Spotify.COM/track/placeholder")),
        ] {
            let mut record = item.clone();
            record[field] = value;
            assert!(!eligible(&record));
            assert!(!needs_upgrade(&record, &file, &config));
        }
        for (field, value) in [
            ("duration",json!(480)), ("height",json!(720)), ("height",json!(2160)),
            ("fps",json!(24)), ("hasAudio",json!(false)), ("live",json!(true)),
        ] {
            let mut candidate = next.clone();
            candidate[field] = value;
            assert!(!improves(&file, &candidate, &config));
        }
    }

    #[test]
    fn prefetch_budget_respects_each_preset_and_the_manual_bitrate() {
        let mut previous = 0;
        for (height, fps, bitrate) in [
            ("480p", 30, 1500u64), ("480p", 60, 2200), ("720p", 30, 3200),
            ("720p", 60, 4800), ("1080p", 30, 5500), ("1080p", 60, 8000),
        ] {
            let config = json!({"mediaQuality":height, "mediaFps":fps});
            let rate = prefetch_kib(&config);
            assert!(rate > previous && rate * 8192 <= bitrate * 2000);
            previous = rate;
        }
        for bitrate in [1500u64, 2500, 4500, 8000] {
            let rate = prefetch_kib(&json!({"mediaQuality":"1080p", "mediaFps":60, "videoBitrate":bitrate}));
            assert_eq!(rate, bitrate * 1000 / 4096);
        }
    }

    #[test]
    fn cached_first_frame_is_not_reused_after_replacement_or_unbounded_growth() {
        let stamp = FileStamp(4500, SystemTime::UNIX_EPOCH);
        let mut state = State::default();
        let path = Path::new("source.mp4");
        state.store_inspection(path.into(), stamp, json!({"duration":12}), Some(2.2));
        let (data, start) = state.inspection(path, stamp).unwrap();
        assert_eq!(data["duration"], 12);
        assert_eq!(start, Some(2.2));
        assert!(state.inspection(path, FileStamp(4800, stamp.1)).is_none());
        assert!(state.inspection(path, FileStamp(4500, stamp.1 + Duration::from_secs(2))).is_none());
        for i in 0..50 {
            state.store_inspection(format!("file-{i}.mp4").into(), stamp, Value::Null, None);
        }
        assert_eq!(state.inspected.len(), 16);
    }

    #[test]
    fn cache_does_not_claim_user_files_with_similar_names() {
        assert!(managed(Path::new("source.mp4")));
        assert!(managed(Path::new("source.webm")));
        for file in ["source.holiday.mp4", "source.mp4.part", "source.json", "other.mp4"] {
            assert!(!managed(Path::new(file)));
        }
    }

    #[test]
    fn ready_status_is_reused_and_invalidated_by_disk_queue_download_or_config() {
        let layout = Layout::new("data".into(), "tools".into()).unwrap();
        let config = json!({"cacheLimitGb":1,"cacheRoot":""});
        let mut state = State::default();
        let key = key("https://example.invalid/a");
        let first = Arc::new(vec![("a".to_owned(), Some(key.clone())), ("local".to_owned(), None)]);
        let initial = state.status(&layout, &config, &first);
        assert_eq!(initial["ready"], 1);
        assert_eq!(state.status(&layout, &config, &first), initial);
        let disk = Disk { ready: HashSet::from([key.clone()]), ..Disk::default() };
        state.set_disk(disk);
        assert_eq!(state.status(&layout, &config, &first)["readyIds"], json!(["a"]));
        state.begin(&key, "a".into());
        let pending = state.status(&layout, &config, &first);
        assert_eq!(pending["ready"], 1);
        assert_eq!(pending["downloading"], json!(["a"]));
        state.set_downloading(&key, None);
        let second = Arc::new(vec![("b".to_owned(), Some(key))]);
        assert_eq!(state.status(&layout, &config, &second)["readyIds"], json!(["b"]));
        assert_eq!(state.status(&layout, &json!({"cacheLimitGb":5}), &second)["limitGb"], 5);
        drop(second);
        assert!(state.view.as_ref().unwrap().keys.upgrade().is_none());
    }
}
