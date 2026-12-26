//! Fetch pinned GitHub release assets, resume only the same strong ETag and
//! install only the selected binaries after validating the published digest.

use super::media::output;
use super::sources::page;
use super::storage::{Layout, check_file, command, default_data_dir, executable, ordinary_dir, profile_hint, read_json, suffixed, write_json};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use url::Url;

const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
const MAX_BINARY: u64 = 512 * 1024 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_millis(201);
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Meter {
    label: &'static str,
    done: u64,
    total: u64,
    percent: u64,
}

/// One throttle covers all components, retries and final notifications. Keep
/// the working counters in bytes so partial downloads resume at their offset.
struct Progress<'a> {
    report: &'a (dyn Fn(Value) + Send + Sync),
    current: Meter,
    last: Option<(Instant, Meter)>,
}

impl<'a> Progress<'a> {
    fn new(report: &'a (dyn Fn(Value) + Send + Sync)) -> Self {
        Self { report, current: Meter::default(), last: None }
    }

    fn begin(&mut self, label: &'static str) {
        self.current = Meter { label, ..Meter::default() };
        self.emit(Instant::now());
    }

    fn transfer(&mut self, done: u64, total: u64, now: Instant) {
        self.current.done = done;
        self.current.total = total;
        // The last percent includes digest verification and installing the
        // selected tools. A rejected file must never be shown as complete.
        self.current.percent = if total > 0 {
            ((done * 100 + total / 2) / total).clamp(u64::from(done > 0), 99)
        } else { u64::from(done > 0) };
        self.emit(now);
    }

    fn emit(&mut self, now: Instant) {
        if self.last.is_some_and(|(at, _)| now.saturating_duration_since(at) < REPORT_INTERVAL) { return; }
        let mb = |size| (size + MIB / 2) / MIB;
        let visible = Meter {
            done: mb(self.current.done), total: mb(self.current.total), ..self.current
        };
        if self.last.is_some_and(|(_, previous)| previous == visible) { return; }
        self.last = Some((now, visible));
        (self.report)(json!({"state":"work", "label":visible.label, "percent":visible.percent,
            "doneMb":visible.done, "totalMb":visible.total}));
    }

    async fn flush(&mut self, percent: u64) {
        self.current.percent = percent;
        if let Some((at, previous)) = self.last {
            if previous.percent == percent && previous.label == self.current.label
                && previous.done == (self.current.done + MIB / 2) / MIB { return; }
            if at + REPORT_INTERVAL > Instant::now() {
                tokio::time::sleep_until(at + REPORT_INTERVAL).await;
            }
        }
        self.emit(Instant::now());
    }
}

#[derive(Clone)]
struct Component {
    label: &'static str,
    repo: &'static str,
    release: &'static str,
    asset: String,
    tools: &'static [&'static str],
    archive: bool,
}

fn components() -> Vec<Component> {
    let win = cfg!(windows);
    let arm = cfg!(target_arch = "aarch64");
    let arch = if arm && !win { "arm64" } else { "amd64" };
    let platform = if win { "windows" } else { "linux" };
    let ff = if win { "win64" } else if arm { "linuxarm64" } else { "linux64" };
    let ff_ext = if win { "zip" } else { "tar.xz" };
    let mtx_ext = if win { "zip" } else { "tar.gz" };
    vec![
        Component {
            label: "кодировщик",
            repo: "FFmpeg-Builds/FFmpeg-Builds", release: "tags/latest",
            asset: format!("ffmpeg-master-latest-{ff}-gpl.{ff_ext}"),
            tools: &["ffmpeg", "ffprobe"], archive: true,
        },
        Component {
            label: "мгновенный канал",
            repo: "bluenviron/mediamtx", release: "tags/v1.20.1",
            asset: format!("mediamtx_v1.20.1_{platform}_{arch}.{mtx_ext}"),
            tools: &["mediamtx"], archive: true,
        },
        Component {
            label: "загрузчик видео",
            repo: "yt-dlp/yt-dlp", release: "latest",
            asset: if win { "yt-dlp.exe" } else if arm { "yt-dlp_linux_aarch64" } else { "yt-dlp_linux" }.to_owned(),
            tools: &["yt-dlp"], archive: false,
        },
        Component {
            label: "публичные ссылки",
            repo: "cloudflare/cloudflared", release: "latest",
            asset: format!("cloudflared-{platform}-{arch}{}", std::env::consts::EXE_SUFFIX),
            tools: &["cloudflared"], archive: false,
        },
    ]
}

fn asset_info(component: &Component, release: &Value) -> Result<(Url, String, u64)> {
    let asset = release["assets"].as_array().into_iter().flatten().find(|row| row["name"] == component.asset)
        .context("GitHub не отдал требуемый компонент.")?;
    let digest = asset["digest"].as_str().and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|n| n.is_ascii_hexdigit()))
        .context("GitHub не отдал контрольную сумму SHA-256.")?;
    let url = Url::parse(asset["browser_download_url"].as_str().context("Нет адреса компонента.")?)?;
    let prefix = format!("/{}/releases/download/", component.repo);
    let asset_path = url.path().strip_prefix(&prefix).and_then(|path| path.split_once('/'));
    ensure!(url.scheme() == "https" && url.host_str() == Some("github.com")
        && url.username().is_empty() && url.password().is_none() && url.port().is_none()
        && url.query().is_none() && url.fragment().is_none()
        && asset_path.is_some_and(|(tag, name)| !tag.is_empty() && name == component.asset
            && component.release.strip_prefix("tags/").is_none_or(|expected| tag == expected)),
        "Не удалось проверить источник компонента.");
    let size = asset["size"].as_u64().unwrap_or_default();
    ensure!(size <= MAX_DOWNLOAD, "Размер компонента больше допустимого.");
    Ok((url, digest.to_ascii_lowercase(), size))
}

fn strong_tag(tag: &str) -> bool {
    tag.len() > 2 && tag.len() < 1024 && tag.starts_with('"') && tag.ends_with('"')
        && !tag[1..tag.len() - 1].contains(['"', '\r', '\n'])
}

fn official_host(url: &Url) -> bool {
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        && url.port_or_known_default() == Some(443) && url.fragment().is_none()
        && matches!(url.host_str(), Some("api.github.com" | "github.com" |
            "release-assets.githubusercontent.com" | "objects.githubusercontent.com" |
            "github-releases.githubusercontent.com"))
}

fn verify(path: &Path, expected: &str) -> Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let mut hash = Sha256::new();
    let mut bytes = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 { break; }
        hash.update(&bytes[..n]);
    }
    ensure!(format!("{:x}", hash.finalize()) == expected, "Контрольная сумма файла не совпадает.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    #[test]
    fn progress_is_bounded_across_many_chunks_and_contains_only_public_fields() {
        let captured = Mutex::new(Vec::new());
        let report = |event| captured.lock().unwrap().push(event);
        let mut meter = Progress::new(&report);
        meter.begin("кодировщик");
        let start = meter.last.unwrap().0;
        for ms in 1..=999 {
            meter.transfer(ms * MIB, 1000 * MIB, start + Duration::from_millis(ms));
        }
        let notes = captured.lock().unwrap();
        assert_eq!(notes.len(), 5);
        assert_eq!(notes[0], json!({
            "label":"кодировщик", "state":"work", "percent":0, "doneMb":0, "totalMb":0
        }));
        assert_eq!(notes[4], json!({
            "label":"кодировщик", "state":"work", "percent":80, "doneMb":804, "totalMb":1000
        }));
        assert!(notes.iter().all(|n| n.as_object().unwrap().len() == 5));
    }

    #[tokio::test]
    async fn chunked_download_uses_release_size_and_completes_only_after_install() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("synthetic-private-name");
        let captured = Mutex::new(Vec::new());
        let report = |event| captured.lock().unwrap().push(event);
        let mut progress = Progress::new(&report);
        progress.begin("загрузчик видео");
        let client = Client::builder().no_proxy().build().unwrap();
        let digest = format!("{:x}", Sha256::digest(b"abcdef"));
        let (url, task) = serve(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n").await;
        attempt(&client, &url, &target, &digest, 6, &mut progress).await.unwrap();
        task.await.unwrap();
        assert_eq!((progress.current.done, progress.current.total, progress.current.percent), (6, 6, 99));
        assert_eq!(std::fs::read(&target).unwrap(), b"abcdef");
        progress.flush(100).await;
        let captured = captured.lock().unwrap();
        assert_eq!(captured.last().unwrap()["percent"], 100);
        for event in captured.iter() {
            assert!(!event.to_string().contains("synthetic"));
            assert!(!event.to_string().contains("http"));
            assert_eq!(event["label"], "загрузчик видео");
        }
    }

    #[test]
    fn release_asset_must_match_the_repository_filename_tag_and_digest() {
        let ff = components().remove(0);
        let digest = "f".repeat(64);
        let url = format!("https://github.com/{}/releases/download/latest/{}", ff.repo, ff.asset);
        let mut release = json!({"assets":[{"name":ff.asset, "digest":format!("sha256:{digest}"), "browser_download_url":url}]});
        assert_eq!(asset_info(&ff, &release).unwrap().1, digest);
        for address in [url.replace("github.com", "example.invalid"), url.replace("latest/", "other/"),
            url.replace("https:", "http:"), format!("{url}.other")] {
            release["assets"][0]["browser_download_url"] = json!(address);
            assert!(asset_info(&ff, &release).is_err());
        }
        release["assets"][0]["browser_download_url"] = json!(url);
        release["assets"][0]["digest"] = json!("sha256:truncated");
        assert!(asset_info(&ff, &release).is_err());
        for location in ["http://github.com/x", "https://github.com.example.invalid/x",
            "https://github.com:4567/x", "https://name@github.com/x", "https://github.com/x#tag"]
        {
            assert!(!official_host(&Url::parse(location).unwrap()));
        }
        assert!(official_host(&Url::parse("https://release-assets.githubusercontent.com/path?synthetic=1").unwrap()));
    }

    async fn serve(response: &'static [u8]) -> (Url, tokio::task::JoinHandle<String>) {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = Url::parse(&format!("http://{}/synthetic", socket.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let (mut client, _) = socket.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let mut index = 0;
            while !request[..index].ends_with(b"\r\n\r\n") && index < request.len() {
                let read = client.read(&mut request[index..]).await.unwrap();
                if read == 0 { break; }
                index += read;
            }
            client.write_all(response).await.unwrap();
            String::from_utf8_lossy(&request[..index]).to_ascii_lowercase()
        });
        (address, task)
    }

    #[tokio::test]
    async fn legacy_install_continues_at_the_last_byte_and_reuses_verified_complete_parts() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("tool.exe.part");
        let old_meta = suffixed(&old, ".meta");
        let target = dir.path().join("release.part");
        let paths = std::slice::from_ref(&old);
        let digest = format!("{:x}", Sha256::digest(b"abcdef"));
        let (url, task) = serve(b"HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef").await;
        let key = format!("{:x}", Sha256::digest(url.as_str().as_bytes()));
        std::fs::write(&old, b"abc").unwrap();
        for state in [
            json!({"key":"other", "total":6, "tag":"\"v1\""}),
            json!({"key":key, "total":7, "tag":"\"v1\""}),
            json!({"key":key, "total":6, "tag":"W/\"v1\""}),
        ] {
            write_json(&old_meta, &state).unwrap();
            assert!(!recover_download(paths, &target, &url, &digest, 6).unwrap());
            assert!(!target.exists());
        }
        write_json(&old_meta, &json!({"key":key, "total":6, "tag":"\"v1\""})).unwrap();
        assert!(!recover_download(paths, &target, &url, &digest, 6).unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"abc");
        let mut progress = Progress::new(&|_| {});
        let client = Client::builder().no_proxy().build().unwrap();
        attempt(&client, &url, &target, &digest, 6, &mut progress).await.unwrap();
        let request = task.await.unwrap();
        assert!(request.contains("range: bytes=3-") && request.contains("if-range: \"v1\""));
        assert_eq!(std::fs::read(&old).unwrap(), b"abc");
        assert!(old_meta.is_file());
        assert!(recover_download(paths, &target, &url, &digest, 6).unwrap());
        std::fs::remove_file(&target).unwrap();
        std::fs::remove_file(&old_meta).unwrap();
        std::fs::write(&old, b"abcdef").unwrap();
        assert!(recover_download(paths, &target, &url, &digest, 6).unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"abcdef");
        std::fs::write(&target, b"aaaaaa").unwrap();
        assert!(!recover_download(paths, &target, &url, &digest, 6).unwrap());
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&old, b"xxxxxx").unwrap();
        assert!(!recover_download(paths, &target, &url, &digest, 6).unwrap());
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn interrupted_download_resumes_only_the_same_etag_and_digest() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("part");
        let meta = suffixed(&target, ".meta");
        let client = Client::builder().no_proxy().build().unwrap();
        let digest = format!("{:x}", Sha256::digest(b"abcdef"));
        let (url, task) = serve(b"HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef").await;
        let key = format!("{:x}", Sha256::digest(format!("{url}\n{digest}").as_bytes()));
        write_json(&meta, &json!({"key":key, "total":6, "tag":"\"v1\""})).unwrap();
        std::fs::write(&target, b"abc").unwrap();
        let mut progress = Progress::new(&|_| {});
        attempt(&client, &url, &target, &digest, 6, &mut progress).await.unwrap();
        assert_eq!((progress.current.done, progress.current.total), (6, 6));
        let request = task.await.unwrap();
        assert!(request.contains("range: bytes=3-"));
        assert!(request.contains("if-range: \"v1\""));
        assert_eq!(std::fs::read(&target).unwrap(), b"abcdef");
        assert!(!meta.exists());
    }

    #[tokio::test]
    async fn resumed_response_with_new_entity_is_never_appended_or_installed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("part");
        let meta = suffixed(&target, ".meta");
        let client = Client::builder().no_proxy().build().unwrap();
        let digest = format!("{:x}", Sha256::digest(b"abcdef"));
        let (url, task) = serve(b"HTTP/1.1 206 Partial Content\r\nETag: \"v2\"\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef").await;
        let key = format!("{:x}", Sha256::digest(format!("{url}\n{digest}").as_bytes()));
        write_json(&meta, &json!({"key":key, "total":6, "tag":"\"v1\""})).unwrap();
        std::fs::write(&target, b"abc").unwrap();
        let mut progress = Progress::new(&|_| {});
        assert!(attempt(&client, &url, &target, &digest, 6, &mut progress).await.is_err());
        task.await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"abc");
        assert!(!meta.exists());
        let (url, task) = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nxxxxxx").await;
        let error = attempt(&client, &url, &target, &digest, 6, &mut progress).await.unwrap_err();
        task.await.unwrap();
        assert!(error.to_string().contains("Контрольная сумма"));
        assert!(progress.current.percent < 100);
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "explicit official component installation on a disposable GitHub-hosted Windows runner"]
    async fn fresh_install_from_official_assets() -> Result<()> {
        use std::{env, fs, sync::Arc};
        const TEST: &str = "library::download::tests::fresh_install_from_official_assets";
        const REQUIRED: &[(&str, &str)] = &[
            ("GITHUB_ACTIONS", "true"), ("RUNNER_ENVIRONMENT", "github-hosted"),
            ("RUNNER_OS", "Windows"), ("GITHUB_REPOSITORY", "Kevanko/VRCast-Bridge"),
            ("GITHUB_REF", "refs/heads/codex/rust-gpui"),
            ("VRCAST_TOOL_CI", "github-hosted"), ("VRCAST_OFFLINE", "0"),
        ];
        for &(name, value) in REQUIRED {
            ensure!(env::var(name).as_deref() == Ok(value), "Missing isolated tool test flag: {name}");
        }
        ensure!(matches!(env::var("GITHUB_EVENT_NAME").as_deref(), Ok("push" | "workflow_dispatch")),
            "Unsupported tool-test event.");
        let parent = PathBuf::from(env::var_os("RUNNER_TEMP").context("Missing runner scratch directory.")?);
        ensure!(parent.is_absolute() && ordinary_dir(&parent), "Missing runner directory.");
        if env::var_os("VRCAST_TOOL_FIXTURE").is_none() {
            // Exercise the same public install path as a real launch. The
            // child has no preinstalled tools on PATH and no runner tokens.
            let tmp = tempfile::Builder::new().prefix("native-components-").tempdir_in(&parent)?;
            let root = tmp.path();
            let system = PathBuf::from(env::var_os("SystemRoot").context("Missing Windows root.")?);
            let mut worker = std::process::Command::new(env::current_exe()?);
            worker.env_clear().envs(REQUIRED.iter().copied())
                .env("GITHUB_EVENT_NAME", env::var("GITHUB_EVENT_NAME")?)
                .env("RUNNER_TEMP", &parent).env("VRCAST_TOOL_FIXTURE", root)
                .env("VRCAST_DATA_DIR", root.join("profile")).env("VRCAST_TOOLS_DIR", root.join("tools"))
                .env("SystemRoot", &system).env("windir", &system).env("PATH", system.join("System32"))
                .env("APPDATA", root).env("LOCALAPPDATA", root).env("USERPROFILE", root)
                .env("TMP", root).env("TEMP", root).current_dir(root)
                .args(["--ignored", "--exact", TEST, "--nocapture"]);
            ensure!(worker.status()?.success(), "Isolated tool installation failed.");
            ensure!(root.join("verified").is_file(), "The isolated test did not run.");
            return Ok(());
        }

        let root = PathBuf::from(env::var_os("VRCAST_TOOL_FIXTURE").unwrap());
        ensure!(root.is_absolute() && root.parent() == Some(parent.as_path()) && ordinary_dir(&root)
            && root.file_name().unwrap_or_default().to_string_lossy().starts_with("native-components-")
            && root.canonicalize()?.parent() == Some(parent.canonicalize()?.as_path())
            && default_data_dir() == root.join("profile")
            && env::var_os("VRCAST_NO_TOOL_DOWNLOAD").is_none(),
            "Unexpected installation fixture.");
        let layout = Layout::new(default_data_dir(), root.join("tools"))?;
        let specs = components();
        ensure!(!layout.tools.exists() && !layout.data.exists(), "The profile must be new.");
        ensure!(specs.iter().flat_map(|spec| spec.tools.iter()).all(|tool| layout.find_tool(tool).is_none()),
            "Runner tools would mask a missing download.");
        let notes = Arc::new(Mutex::new(Vec::new()));
        let receive = notes.clone();
        prepare_tools_with_progress(&layout.tools, move |event| {
            receive.lock().unwrap().push(event);
        }).await?;
        {
            let notes = notes.lock().unwrap();
            ensure!(notes.last().is_some_and(|v| v["percent"] == 100), "Incomplete preparation progress.");
            for spec in &specs {
                ensure!(notes.iter().any(|v| v["label"] == spec.label && v["percent"] == 99),
                    "No complete transfer observed for {}", spec.label);
            }
            println!("OFFICIAL COMPONENTS events={} checked_assets={}", notes.len(), specs.len());
        }
        let status = tools_status(&layout.data, &layout.tools);
        for tool in specs.iter().flat_map(|spec| spec.tools.iter().copied()) {
            let path = layout.tool(tool)?;
            ensure!(path == layout.tools.join(executable(tool)), "Unexpected installed tool location.");
            let size = path.symlink_metadata()?.len();
            ensure!((1024..=MAX_BINARY).contains(&size), "Unexpected tool size.");
            let mut header = [0u8; 2];
            std::io::Read::read_exact(&mut File::open(&path)?, &mut header)?;
            ensure!(&header == b"MZ", "Missing Windows executable header.");
            let mut version = layout.command(tool)?;
            match tool {
                "ffmpeg" | "ffprobe" => { version.arg("-version"); }
                "yt-dlp" => { version.args(["--ignore-config", "--no-update", "--version"]); }
                _ => { version.arg("--version"); }
            }
            let bytes = output(&mut version, 30, 128 * 1024, "Version check failed.").await?;
            ensure!(bytes.iter().any(u8::is_ascii_digit), "Missing version for {tool}");
            println!("OFFICIAL COMPONENT {tool} bytes={size} version_probe=ok");
        }
        for key in ["ffmpeg", "ffprobe", "ytdlp", "mediamtx", "cloudflared"] {
            ensure!(status[key] == true, "Missing component status for {key}");
        }
        prepare_tools_with_progress(&layout.tools, |_| panic!("Unexpected second download.")).await?;
        let profile = super::super::Library::open(layout.data, layout.tools)?;
        ensure!(profile.queue().is_empty(), "Expected an empty first-run queue.");
        fs::write(root.join("verified"), b"ok")?;
        println!("OFFICIAL COMPONENTS new_profile=ok second_prepare=offline");
        Ok(())
    }
}

pub(super) fn resume_from(meta: &Value, key: &str, size: u64) -> Option<(u64, u64, String)> {
    let total = meta["total"].as_u64()?;
    let tag = meta["tag"].as_str()?;
    (meta["key"] == key && strong_tag(tag) && size > 0 && size < total && total <= MAX_DOWNLOAD)
        .then(|| (size, total, tag.to_owned()))
}

fn transfer_key(url: &Url, digest: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{url}\n{digest}").as_bytes()))
}

/// A stopped 0.62.x installer left <tool>.part next to the executable,
/// keyed only by URL. Import at most one matching partial into our own
/// staging directory and retain the original untouched for a rollback.
/// A complete file is reusable only after checking the published digest.
fn recover_download(
    legacy: &[PathBuf], target: &Path, url: &Url, digest: &str, expected: u64,
) -> Result<bool> {
    check_file(target)?;
    let meta = suffixed(target, ".meta");
    check_file(&meta)?;
    let folder = target.parent().context("Не указана папка загрузки.")?;
    ensure!(ordinary_dir(folder), "Неверная папка загрузки компонентов.");
    if target.try_exists()? {
        let len = target.symlink_metadata()?.len();
        return Ok(len > 0 && len <= MAX_DOWNLOAD && len == expected && verify(target, digest).is_ok());
    }
    let old_key = format!("{:x}", Sha256::digest(url.as_str().as_bytes()));
    for path in legacy {
        if !path.parent().is_some_and(ordinary_dir) || check_file(path).is_err() { continue; }
        let Ok(file) = path.symlink_metadata() else { continue; };
        let len = file.len();
        if len == 0 || len > MAX_DOWNLOAD || (expected > 0 && len > expected) { continue; }
        let resume = if len == expected {
            None
        } else {
            let Some(state) = profile_hint(&suffixed(path, ".meta"), 8192)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else { continue; };
            let Some((_, total, tag)) = resume_from(&state, &old_key, len)
                .filter(|(_, total, _)| expected == 0 || *total == expected) else { continue; };
            Some(json!({"key":transfer_key(url, digest), "total":total, "tag":tag}))
        };
        let Ok(source) = File::open(path) else { continue; };
        let mut tmp = tempfile::NamedTempFile::new_in(folder)?;
        if std::io::copy(&mut source.take(len + 1), tmp.as_file_mut())? != len { continue; }
        tmp.as_file().sync_all()?;
        if resume.is_none() && verify(tmp.path(), digest).is_err() { continue; }
        if meta.try_exists()? { std::fs::remove_file(&meta)?; }
        tmp.persist_noclobber(target).map_err(|e| e.error)?;
        if let Some(state) = resume {
            write_json(&meta, &state)?;
            return Ok(false);
        }
        return Ok(true);
    }
    Ok(false)
}

async fn attempt(
    client: &Client, url: &Url, target: &Path, digest: &str, expected_size: u64,
    progress: &mut Progress<'_>,
) -> Result<()> {
    let key = transfer_key(url, digest);
    let meta = suffixed(target, ".meta");
    check_file(target)?;
    let state = read_json(&meta)?.unwrap_or(Value::Null);
    let size = match tokio::fs::symlink_metadata(target).await {
        Ok(info) => {
            ensure!(info.is_file(), "Недопустимый путь к загружаемому файлу.");
            info.len()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    let resume = resume_from(&state, &key, size)
        .filter(|(_, full, _)| expected_size == 0 || expected_size == *full);
    let mut request = client.get(url.clone()).header(header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(600));
    if let Some((offset, _, tag)) = &resume {
        request = request.header(header::RANGE, format!("bytes={offset}-")).header(header::IF_RANGE, tag);
    }
    let mut response = request.send().await.map_err(|_| anyhow::anyhow!("Не удалось скачать компонент."))?;
    let hdr = |name| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let encoding = hdr(header::CONTENT_ENCODING);
    ensure!(encoding.is_empty() || encoding.eq_ignore_ascii_case("identity"), "Неподдерживаемое сжатие компонента.");
    let tag = hdr(header::ETAG);
    let length = response.content_length().unwrap_or_default();
    let (mut received, total) = match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let (offset, full, saved_tag) = resume.context("Сервер неожиданно вернул часть файла.")?;
            let range = format!("bytes {offset}-{}/{full}", full - 1);
            if tag != saved_tag || hdr(header::CONTENT_RANGE) != range || (length != 0 && length != full - offset) {
                let _ = tokio::fs::remove_file(&meta).await;
                bail!("Сервер вернул другую версию файла или неверный диапазон.");
            }
            (offset, full)
        }
        StatusCode::OK => {
            ensure!(length <= MAX_DOWNLOAD && expected_size <= MAX_DOWNLOAD, "Размер компонента больше допустимого.");
            ensure!(length == 0 || expected_size == 0 || length == expected_size,
                "Сервер сообщил другой размер компонента.");
            let length = length.max(expected_size);
            if meta.try_exists()? { tokio::fs::remove_file(&meta).await?; }
            // Drop old bytes before persisting a strong validator for the new version.
            if target.try_exists()? { tokio::fs::remove_file(target).await?; }
            if length > 0 && strong_tag(tag) {
                write_json(&meta, &json!({"key": key, "total": length, "tag": tag}))?;
            }
            (0, length)
        }
        status => {
            if status == StatusCode::RANGE_NOT_SATISFIABLE { let _ = tokio::fs::remove_file(&meta).await; }
            bail!("GitHub ответил {}.", status.as_u16());
        }
    };
    let mut file = tokio::fs::OpenOptions::new().create_new(received == 0).append(true).open(target).await?;
    ensure!(file.metadata().await?.len() == received, "Размер частичного файла изменился.");
    progress.transfer(received, total, Instant::now());
    while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("Загрузка прервалась."))? {
        received += chunk.len() as u64;
        ensure!(received <= MAX_DOWNLOAD && (total == 0 || received <= total), "Размер файла больше ожидаемого.");
        file.write_all(&chunk).await?;
        progress.transfer(received, total, Instant::now());
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    ensure!(received > 0 && (total == 0 || received == total), "Файл скачался не полностью.");
    let _ = tokio::fs::remove_file(&meta).await;
    let path = target.to_owned();
    let expected = digest.to_owned();
    if total == 0 { progress.current.total = received; }
    let verifying = tokio::task::spawn_blocking(move || verify(&path, &expected));
    let (checked, _) = tokio::join!(verifying, progress.flush(99));
    checked?
}

fn archive_reader() -> Result<PathBuf> {
    #[cfg(windows)]
    let path = PathBuf::from(std::env::var_os("SystemRoot").context("Не найден каталог Windows.")?)
        .join("System32/tar.exe");
    #[cfg(not(windows))]
    let path = PathBuf::from("/usr/bin/tar");
    ensure!(path.is_file(), "Для распаковки компонентов требуется tar.");
    Ok(path)
}

pub(super) fn archive_entry<'a>(list: &'a str, tool: &str) -> Result<&'a str> {
    let mut names = list.lines().filter(|name| {
        !name.is_empty() && !name.starts_with(['-', '/', '\\']) && !name.contains(['\\', ':', '\0'])
            && !name.split('/').any(|p| p == "..") && name.rsplit('/').next() == Some(tool)
    });
    let entry = names.next().context("Утилита отсутствует в архиве.")?;
    ensure!(names.next().is_none(), "В архиве несколько копий утилиты.");
    Ok(entry)
}

async fn unpack(archive: &Path, entry: &str, output: &Path) -> Result<()> {
    let mut child = command(archive_reader()?).arg("-xOf").arg(archive).arg(entry)
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut pipe = child.stdout.take().context("Не удалось прочитать архив.")?.take(MAX_BINARY + 1);
    let mut file = tokio::fs::File::create(output).await?;
    let n = tokio::io::copy(&mut pipe, &mut file).await?;
    ensure!((1..=MAX_BINARY).contains(&n), "Некорректный размер распакованного компонента.");
    ensure!(child.wait().await?.success(), "Не удалось распаковать компонент.");
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}

async fn install(
    layout: &Layout, client: &Client, spec: &Component, dir: &Path, progress: &mut Progress<'_>,
) -> Result<()> {
    progress.begin(spec.label);
    let api = format!("https://api.github.com/repos/{}/releases/{}", spec.repo, spec.release);
    let release = page(client.get(api)).await?;
    let (url, digest, size) = asset_info(spec, &serde_json::from_slice(&release)?)?;
    let part = dir.join(format!("{}.part", spec.asset));
    let name = format!("{}.part", executable(spec.tools[0]));
    let mut legacy = vec![layout.tools.join(&name), layout.data.join("tools").join(&name)];
    legacy.dedup();
    let (path, address, hash) = (part.clone(), url.clone(), digest.clone());
    let complete = tokio::task::spawn_blocking(move ||
        recover_download(&legacy, &path, &address, &hash, size)).await??;
    if complete {
        progress.transfer(size, size, Instant::now());
        progress.flush(99).await;
        let _ = tokio::fs::remove_file(suffixed(&part, ".meta")).await;
    } else {
        for n in 1..=4 {
            match attempt(client, &url, &part, &digest, size, progress).await {
                Ok(()) => break,
                Err(error) if n == 4 => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_millis(n * 1500)).await,
            }
        }
    }
    let names = if spec.archive {
        let mut tar = command(archive_reader()?);
        tar.arg("-tf").arg(&part);
        let bytes = output(&mut tar, 90, 2 * 1024 * 1024, "Не удалось проверить архив.").await?;
        String::from_utf8(bytes)?
    } else { String::new() };
    let mut staged = Vec::new();
    for tool in spec.tools {
        if layout.find_tool(tool).is_some() { continue; }
        let name = executable(tool);
        let tmp = tempfile::NamedTempFile::new_in(&layout.tools)?.into_temp_path();
        if spec.archive {
            let entry = archive_entry(&names, &name)?;
            tokio::time::timeout(Duration::from_secs(120), unpack(&part, entry, &tmp))
                .await.context("Распаковка компонента заняла слишком много времени.")??;
        } else {
            tokio::fs::copy(&part, &tmp).await?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).await?;
        }
        staged.push((tmp, layout.tools.join(name)));
    }
    for (tmp, path) in staged {
        tmp.persist_noclobber(path).map_err(|e| e.error)?;
    }
    let _ = tokio::fs::remove_file(part).await;
    Ok(())
}

pub fn tools_status(data: &Path, tools: &Path) -> Value {
    let layout = Layout { data: data.to_owned(), tools: tools.to_owned() };
    let present = |name| layout.find_tool(name).is_some();
    json!({
        "ffmpeg": present("ffmpeg"), "ffprobe": present("ffprobe"), "ytdlp": present("yt-dlp"),
        "cloudflared": present("cloudflared"), "mediamtx": present("mediamtx"), "plink": present("plink")
    })
}

pub async fn prepare_tools(tools_dir: &Path) -> Result<()> {
    prepare_tools_with_progress(tools_dir, |_| {}).await
}

pub async fn prepare_tools_with_progress(
    tools_dir: &Path, on_progress: impl Fn(Value) + Send + Sync + 'static,
) -> Result<()> {
    let layout = Layout::new(default_data_dir(), tools_dir.to_owned())?;
    let missing = components().into_iter().filter(|spec| spec.tools.iter().any(|tool| layout.find_tool(tool).is_none()))
        .collect::<Vec<_>>();
    if missing.is_empty() || std::env::var_os("VRCAST_NO_TOOL_DOWNLOAD").is_some() { return Ok(()); }
    let downloads = layout.tools.join(".downloads");
    tokio::fs::create_dir_all(&layout.tools).await?;
    ensure!(ordinary_dir(&layout.tools), "Неверная папка компонентов.");
    if let Err(error) = tokio::fs::create_dir(&downloads).await
        && error.kind() != std::io::ErrorKind::AlreadyExists { return Err(error.into()); }
    ensure!(ordinary_dir(&downloads), "Неверная папка загрузки компонентов.");
    let lock = downloads.join("install.lock");
    check_file(&lock)?;
    let guard = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(lock)?;
    FileExt::try_lock_exclusive(&guard).context("Установка компонентов уже выполняется.")?;
    let client = Client::builder().user_agent("VRCast-Bridge").https_only(true)
        .connect_timeout(Duration::from_secs(10)).read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|redirect| {
            if redirect.previous().len() >= 5 || !official_host(redirect.url()) {
                return redirect.error("Адрес загрузки компонента не подтверждён.");
            }
            redirect.follow()
        })).build()?;
    let mut errors = Vec::new();
    let mut progress = Progress::new(&on_progress);
    for component in missing {
        if let Err(error) = install(&layout, &client, &component, &downloads, &mut progress).await {
            errors.push(format!("{} — {error}", component.tools.join(", ")));
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join(". "));
    progress.flush(100).await;
    Ok(())
}
