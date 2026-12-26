//! Event-driven disk accounting. Only recognised media files inside cache keys
//! are removable. Never traverse links or recurse into unrelated directories.

use super::config::number;
use super::media;
use super::queue::{media_file, web_url};
use super::sources;
use super::storage::Layout;
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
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
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    name.starts_with("source.") && media_file(path)
}

fn ordinary_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

pub(super) fn media_path(root: &Path, key: &str) -> Option<PathBuf> {
    let dir = root.join(key);
    if !valid_key(key) || !ordinary_dir(root) || !ordinary_dir(&dir) { return None; }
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
    pub resolved: HashMap<String, (Instant, Value)>,
    pub preview_retry: HashMap<String, Instant>,
}

impl State {
    pub fn protected(&self) -> HashSet<String> {
        let mut keys = self.downloading.keys().cloned().collect::<HashSet<_>>();
        if let Some((_, key)) = &self.playing { keys.insert(key.clone()); }
        keys
    }

    pub fn status(&self, layout: &Layout, config: &Value, queue: &[(String, Option<String>)]) -> Value {
        let mut local = 0;
        let mut ready = Vec::new();
        for (id, key) in queue {
            match key {
                None => local += 1,
                Some(key) if self.disk.ready.contains(key) && !self.downloading.contains_key(key) => ready.push(id),
                _ => {}
            }
        }
        json!({
            "root": config["cacheRoot"], "path": layout.cache(config), "drives": self.disk.drives,
            "sizeMb": self.disk.size.div_ceil(MIB), "limitGb": config["cacheLimitGb"],
            "ready": ready.len() + local, "readyIds": ready, "total": queue.len(),
            "downloading": self.downloading.values().collect::<Vec<_>>()
        })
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

    pub fn preview_failed(&mut self, id: &str) {
        let now = Instant::now();
        if self.preview_retry.len() >= 4096 { self.preview_retry.retain(|_, until| *until > now); }
        if self.preview_retry.len() < 4096 {
            self.preview_retry.insert(id.to_owned(), now + Duration::from_secs(600));
        }
    }

    pub fn remember(&mut self, key: String, value: Value) {
        self.resolved.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(720));
        if self.resolved.len() >= 12
            && let Some(oldest) = self.resolved.iter().min_by_key(|(_, (time, _))| time).map(|(key, _)| key.clone())
        {
            self.resolved.remove(&oldest);
        }
        self.resolved.insert(key, (Instant::now(), value));
    }
}

pub(super) fn limit(config: &Value, size: u64, free: Option<u64>) -> u64 {
    match number(&config["cacheLimitGb"]).filter(|n| *n > 0.) {
        Some(gb) => (gb.min(200.) * GIB as f64) as u64,
        None => free.map_or(4 * GIB, |free| size.saturating_add(free.saturating_sub(15 * GIB)).clamp(GIB, 100 * GIB)),
    }
}

fn migrate_uuid_dirs(root: &Path, queue: &[Value]) {
    for item in queue.iter().filter(|v| v["local"] != true) {
        let Some(id) = item["id"].as_str().filter(|s| uuid::Uuid::parse_str(s).is_ok()) else { continue };
        let Some(source) = item["sourceUrl"].as_str() else { continue };
        let from = root.join(id);
        let to = root.join(key(source));
        if ordinary_dir(&from) && !to.exists() {
            let _ = fs::rename(from, to);
        }
    }
}

pub(super) fn scan(root: PathBuf, config: &Value, queue: &[Value], protected: &HashSet<String>, clear: bool) -> Disk {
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
    let mut disk = Disk {
        free: fs2::available_space(&root).ok(), total: fs2::total_space(&root).ok(),
        root, drives, ..Default::default()
    };
    if !ordinary_dir(&disk.root) { return disk; }
    migrate_uuid_dirs(&disk.root, queue);
    let Ok(dirs) = fs::read_dir(&disk.root) else { return disk };
    let mut files = Vec::new();
    for dir in dirs.flatten() {
        let Some(key) = dir.file_name().to_str().map(str::to_owned) else { continue };
        let Some(path) = media_path(&disk.root, &key) else { continue };
        let Ok(meta) = path.symlink_metadata() else { continue };
        disk.size = disk.size.saturating_add(meta.len());
        disk.ready.insert(key.clone());
        files.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), key, path, meta.len()));
    }
    let capacity = limit(config, disk.size, disk.free);
    if clear || disk.size > capacity {
        files.sort_by_key(|row| row.0);
        for (_, key, path, bytes) in files {
            if !clear && disk.size <= capacity { break; }
            if protected.contains(&key) { continue; }
            if ordinary_dir(&disk.root.join(&key)) && fs::remove_file(path).is_ok() {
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
        && item["unavailable"] != true && item["search"].is_null()
        && !item["sourceUrl"].as_str().is_some_and(|s| s.starts_with("https://open.spotify.com/"))
        && number(&item["duration"]).is_none_or(|n| n <= 25. * 60.)
}

pub(super) async fn download(
    layout: &Layout, client: &Client, item: &Value, config: &Value, playing: bool,
) -> Result<()> {
    ensure!(eligible(item), "Этот источник не кешируется.");
    let root = layout.cache(config);
    let key = key(item["sourceUrl"].as_str().context("Источник не найден.")?);
    let dir = root.join(&key);
    tokio::fs::create_dir_all(&dir).await?;
    ensure!(ordinary_dir(&root) && ordinary_dir(&dir), "Некорректная папка кеша.");
    let free = fs2::available_space(&dir)?;
    let allowed = limit(config, 0, Some(free)).min(free.saturating_sub(2 * GIB));
    ensure!(allowed >= 16 * MIB, "Недостаточно места для кеша.");
    let source = sources::address(client, item).await?;
    ensure!(web_url(&source).is_some(), "Некорректный адрес видео.");
    let stage = tempfile::Builder::new().prefix(".download-").tempdir_in(&dir)?;
    let ffmpeg = layout.tool("ffmpeg")?;
    let height = sources::height(config);
    let format = format!("bv*[vcodec^=avc1][height<=?{height}]+ba[ext=m4a]/b[ext=mp4][height<=?{height}]/best[height<=?{height}]");
    let mut cmd = layout.command("yt-dlp")?;
    cmd.args(["--ignore-config", "--no-warnings", "--no-playlist", "--no-progress",
        "--retries", "3", "--fragment-retries", "3", "--socket-timeout", "20",
        "--concurrent-fragments", if playing { "1" } else { "2" }, "--max-filesize"])
        .arg(allowed.to_string()).arg("--ffmpeg-location").arg(ffmpeg);
    if playing { cmd.args(["--limit-rate", "4M"]); }
    cmd.args(["-f", &format, "--merge-output-format", "mp4", "--remux-video", "mp4", "-o"])
        .arg(stage.path().join("source.%(ext)s")).arg("--").arg(source);
    media::output(&mut cmd, 900, 512 * 1024, "Не удалось сохранить видео в кеше.").await?;
    let file = stage.path().join("source.mp4");
    let meta = tokio::fs::symlink_metadata(&file).await?;
    ensure!(meta.is_file() && (1025..=allowed).contains(&meta.len()), "Некорректный размер видео.");
    let info = media::probe(layout, file.to_str().context("Неверный путь к файлу.")?, false).await?;
    ensure!(info["hasAudio"] == true || info["hasVideo"] == true, "Нет звука и видео.");
    tokio::fs::rename(file, dir.join("source.mp4")).await?;
    Ok(())
}

pub(super) struct Job {
    pub state: std::sync::Arc<std::sync::Mutex<State>>,
    pub events: broadcast::Sender<()>,
    pub key: String,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.state.lock().unwrap().downloading.remove(&self.key);
        let _ = self.events.send(());
    }
}
