//! Deferred image loading for visible queue rows and collection covers.
//! Disk entries contain only re-encoded pixels and a digest, never source
//! URLs, credentials, EXIF data or arbitrary downloaded files.

use super::{Library, queue};
use anyhow::{Context, Result, ensure};
use image::{ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage, codecs::png::PngEncoder};
use reqwest::{Client, dns, redirect};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering}};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::spawn_blocking;
use url::Url;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_PIXELS: u64 = 8 * 1024 * 1024;
const BUDGET: u64 = 64 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(14 * 86400);
const RETRY_AFTER: Duration = Duration::from_secs(90);

pub(super) struct Thumbnails {
    client: OnceLock<Client>,
    transfer: Semaphore,
    decode: Arc<Semaphore>,
    loading: [AsyncMutex<()>; 32],
    failed: Mutex<HashMap<String, Instant>>,
    writes: AtomicUsize,
}

impl Default for Thumbnails {
    fn default() -> Self {
        Self {
            client: OnceLock::new(),
            transfer: Semaphore::new(2),
            // A single large 8 MP image can need 32 MiB for pixels. Overlap
            // network I/O, but never allocate two such decode buffers.
            decode: Arc::new(Semaphore::new(1)),
            loading: std::array::from_fn(|_| AsyncMutex::new(())),
            failed: Mutex::new(HashMap::new()),
            writes: AtomicUsize::new(0),
        }
    }
}

struct PublicDns;

fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => !v.is_loopback() && !v.is_private() && !v.is_link_local()
            && v.octets()[0] != 0 && v.octets()[0] < 224
            && !matches!(v.octets(), [100, 64..=127, _, _]),
        IpAddr::V6(v) => !v.is_loopback() && !v.is_unspecified() && !v.is_multicast()
            && !v.is_unique_local() && !v.is_unicast_link_local(),
    }
}

impl dns::Resolve for PublicDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?
                .filter(|address| public(address.ip())).collect::<Vec<_>>();
            Ok(Box::new(addresses.into_iter()) as dns::Addrs)
        })
    }
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https" && url.port().is_none()
        && url.username().is_empty() && url.password().is_none()
        && url.domain().is_some_and(|host| {
            let host = host.trim_end_matches('.');
            host.contains('.') && ![".localhost", ".local", ".invalid", ".internal", ".lan"]
                .iter().any(|suffix| host.ends_with(suffix))
        })
}

fn remote_uri(raw: &str) -> Result<Url> {
    let mut url = queue::web_url(raw).context("Некорректная ссылка обложки.")?;
    if url.scheme() == "http" {
        let _ = url.set_scheme("https");
    }
    ensure!(allowed(&url), "Недопустимый адрес обложки.");
    url.set_fragment(None);
    Ok(url)
}

impl Thumbnails {
    fn client(&self) -> Result<&Client> {
        if let Some(client) = self.client.get() { return Ok(client); }
        let client = Client::builder()
            .user_agent("VRCast-Bridge")
            .https_only(true)
            .dns_resolver(Arc::new(PublicDns))
            .connect_timeout(Duration::from_secs(4))
            .read_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(8))
            .pool_idle_timeout(Duration::from_secs(25))
            .referer(false)
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 4 && allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            })).build()?;
        Ok(self.client.get_or_init(|| client))
    }

    fn throttled(&self, key: &str) -> bool {
        self.failed.lock().unwrap().get(key).is_some_and(|last| last.elapsed() < RETRY_AFTER)
    }

    fn failed(&self, key: String) {
        let mut failed = self.failed.lock().unwrap();
        if failed.len() >= 512 {
            failed.retain(|_, last| last.elapsed() < RETRY_AFTER);
            if failed.len() >= 512 && let Some(oldest) = failed.iter()
                .min_by_key(|(_, when)| **when).map(|(key, _)| key.clone())
            {
                failed.remove(&oldest);
            }
        }
        failed.insert(key, Instant::now());
    }
}

async fn download(client: &Client, url: Url) -> Result<Vec<u8>> {
    let mut response = client.get(url).header("Accept", "image/jpeg,image/png,image/webp")
        .send().await.map_err(reqwest::Error::without_url)?;
    ensure!(response.status().is_success(), "Обложка недоступна ({}).", response.status());
    let length = response.content_length().unwrap_or(0);
    ensure!(length <= MAX_BYTES as u64, "Обложка больше 4 МиБ.");
    let mut bytes = Vec::with_capacity(length as usize);
    while let Some(chunk) = response.chunk().await.map_err(reqwest::Error::without_url)? {
        ensure!(bytes.len() + chunk.len() <= MAX_BYTES, "Обложка больше 4 МиБ.");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<RgbaImage> {
    ensure!(bytes.len() <= MAX_BYTES, "Обложка больше 4 МиБ.");
    let format = image::guess_format(bytes)?;
    ensure!(matches!(format, ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP),
        "Формат обложки не поддерживается.");
    let reader = || {
        let mut limits = Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(32 * 1024 * 1024);
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        reader.limits(limits);
        reader
    };
    let (w, h) = reader().into_dimensions()?;
    ensure!(w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_PIXELS,
        "Слишком большое разрешение обложки.");
    let image = reader().decode()?;
    let image = if w > 320 || h > 180 { image.thumbnail(320, 180) } else { image };
    Ok(image.into_rgba8())
}

fn read(path: &Path) -> Result<RgbaImage> {
    let metadata = path.symlink_metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_BYTES as u64, "Неверный файл обложки.");
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    decode(&bytes)
}

fn cache_dir(data: &Path, create: bool) -> Result<PathBuf> {
    let thumbs = data.join("thumbs");
    ensure!(super::storage::ordinary_dir(&thumbs), "Неверный каталог обложек.");
    let dir = thumbs.join("remote");
    if create && let Err(error) = fs::create_dir(&dir)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    ensure!(super::storage::ordinary_dir(&dir), "Неверный каталог кэша обложек.");
    Ok(dir)
}

fn cached(data: &Path, key: &str) -> Option<(RgbaImage, bool)> {
    let path = cache_dir(data, false).ok()?.join(format!("{key}.png"));
    let modified = path.symlink_metadata().ok()?.modified().ok()?;
    Some((read(&path).ok()?, modified.elapsed().is_ok_and(|age| age < MAX_AGE)))
}

fn save(data: &Path, key: &str, image: &RgbaImage, clean: bool) -> Result<()> {
    let dir = cache_dir(data, true)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    PngEncoder::new(file.as_file_mut()).write_image(image.as_raw(), image.width(),
        image.height(), image::ExtendedColorType::Rgba8)?;
    file.persist(dir.join(format!("{key}.png")))?;
    if clean { prune(&dir, BUDGET); }
    Ok(())
}

fn prune(dir: &Path, budget: u64) {
    let Ok(items) = fs::read_dir(dir) else { return };
    let mut bytes = 0u64;
    let mut files = Vec::new();
    for item in items.flatten() {
        if !item.file_name().to_str().and_then(|name| name.strip_suffix(".png"))
            .is_some_and(|key| key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            continue;
        }
        let Ok(metadata) = item.path().symlink_metadata() else { continue };
        if !metadata.is_file() { continue; }
        bytes = bytes.saturating_add(metadata.len());
        files.push((metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            metadata.len(), item.path()));
    }
    if bytes <= budget { return; }
    files.sort_unstable_by_key(|entry| entry.0);
    for (_, size, path) in files {
        if fs::remove_file(path).is_ok() { bytes = bytes.saturating_sub(size); }
        if bytes <= budget { break; }
    }
}

impl Library {
    /// Fetch only visible artwork. No profile writes, no alpha premultiplication,
    /// RGBA order and original aspect ratio inside 320×180, never enlarged.
    pub async fn load_thumbnail(&self, uri: &str) -> Result<RgbaImage> {
        self.while_open(self.load_picture(uri)).await
    }

    async fn load_picture(&self, uri: &str) -> Result<RgbaImage> {
        let art = &self.0.thumbnails;
        ensure!(!uri.is_empty() && uri.len() <= 8192, "Неверная ссылка обложки.");
        if uri.starts_with("/thumbs/") {
            let permit = art.decode.clone().acquire_owned().await?;
            let (lib, uri) = (self.clone(), uri.to_owned());
            return spawn_blocking(move || {
                let _permit = permit;
                read(&lib.thumbnail_path(&uri).context("Обложка ещё не создана.")?)
            }).await?;
        }
        let url = remote_uri(uri)?;
        let digest = Sha256::digest(url.as_str().as_bytes());
        let key = format!("{digest:x}");
        let _key = art.loading[digest[0] as usize % art.loading.len()].lock().await;
        let offline = std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1");
        let retry = art.throttled(&key);
        let stale = {
            let permit = art.decode.clone().acquire_owned().await?;
            let (data, hash) = (self.0.layout.data.clone(), key.clone());
            match spawn_blocking(move || {
                let _permit = permit;
                cached(&data, &hash)
            }).await? {
                Some((image, fresh)) if fresh || offline || retry => return Ok(image),
                Some((image, _)) => Some(image),
                None => None,
            }
        };
        ensure!(!offline && !retry, "Обложка временно недоступна.");
        let result = async {
            // Hold the permit until the input buffer is freed. Otherwise
            // a burst of completed requests could queue many 4 MiB buffers.
            let _request = art.transfer.acquire().await?;
            let bytes = download(art.client()?, url).await?;
            let permit = art.decode.clone().acquire_owned().await?;
            let (data, hash) = (self.0.layout.data.clone(), key.clone());
            let clean = art.writes.fetch_add(1, Ordering::Relaxed) % 32 == 0;
            spawn_blocking(move || -> Result<RgbaImage> {
                // spawn_blocking cannot be stopped mid-decode. The worker
                // owns the permit, even if its requesting row scrolls away.
                let _permit = permit;
                let image = decode(&bytes)?;
                let _ = save(&data, &hash, &image, clean);
                Ok(image)
            }).await?
        }.await;
        if result.is_err() {
            art.failed(key);
            if let Some(image) = stale { return Ok(image); }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, codecs::webp::WebPEncoder};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn shutdown_releases_thumbnail_waiters_with_a_saturated_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().into(), dir.path().join("tools")).unwrap();
        let images = &lib.0.thumbnails;
        assert_eq!(images.transfer.available_permits(), 2);
        let permit = images.decode.clone().acquire_owned().await.unwrap();
        assert_eq!(images.decode.available_permits(), 0);
        let mut next = Box::pin(lib.load_thumbnail("/thumbs/fixture.png"));
        assert!(futures_util::poll!(&mut next).is_pending());
        lib.shutdown();
        assert!(tokio::time::timeout(Duration::from_secs(1), next).await.unwrap().is_err());
        drop(permit);
        assert_eq!(images.decode.available_permits(), 1);
    }
    fn image_bytes(w: u32, h: u32, webp: bool) -> Vec<u8> {
        let pixels = RgbaImage::from_pixel(w, h, Rgba([200, 150, 100, 145]));
        let mut bytes = vec![];
        let color = image::ExtendedColorType::Rgba8;
        if webp {
            WebPEncoder::new_lossless(&mut bytes).write_image(pixels.as_raw(), w, h, color).unwrap();
        } else {
            PngEncoder::new(&mut bytes).write_image(pixels.as_raw(), w, h, color).unwrap();
        }
        bytes
    }

    #[tokio::test]
    async fn local_cover_is_deferred_scales_once_and_retains_alpha() {
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open(root.path().to_owned(), root.path().join("tools")).unwrap();
        let uri = "/thumbs/cover.webp?v=2";
        assert!(lib.load_thumbnail(uri).await.is_err());
        let path = root.path().join("thumbs/cover.webp");
        fs::write(&path, image_bytes(640, 360, true)).unwrap();
        let scaled = lib.load_thumbnail(uri).await.unwrap();
        assert_eq!(scaled.dimensions(), (320, 180));
        fs::write(&path, image_bytes(10, 8, true)).unwrap();
        let original = lib.load_thumbnail("/thumbs/cover.webp?v=3").await.unwrap();
        assert_eq!(original.dimensions(), (10, 8));
        assert_eq!(original.get_pixel(4, 4).0, [200, 150, 100, 145]);
        assert!(lib.load_thumbnail("/thumbs/%2e%2e%2fother.png").await.is_err());
        File::create(path).unwrap().set_len(MAX_BYTES as u64 + 1).unwrap();
        assert!(lib.load_thumbnail(uri).await.is_err());
    }

    #[test]
    fn malformed_giant_and_nonimage_inputs_are_rejected_before_render() {
        assert!(decode(b"<!doctype html>").is_err());
        assert!(decode(&image_bytes(4097, 1, false)).is_err());
        assert!(decode(&image_bytes(12, 12, false)[..12]).is_err());
        assert_eq!(decode(&image_bytes(320, 320, false)).unwrap().dimensions(), (180, 180));
    }

    #[tokio::test]
    async fn disk_hit_preserves_pixels_without_persisting_source_queries() {
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open(root.path().to_owned(), root.path().join("tools")).unwrap();
        let uri = "https://images.example.org/fixture.png?expires=synthetic";
        let digest = format!("{:x}", Sha256::digest(uri.as_bytes()));
        let image = decode(&image_bytes(48, 36, false)).unwrap();
        save(root.path(), &digest, &image, true).unwrap();
        // Deny any actual network attempt even on a regression in the cache.
        lib.0.thumbnails.failed(digest.clone());
        assert_eq!(lib.load_thumbnail(uri).await.unwrap(), image);
        let dir = cache_dir(root.path(), false).unwrap();
        let file = dir.join(format!("{digest}.png"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(!fs::read(&file).unwrap().windows(9).any(|s| s == b"synthetic"));
        fs::write(dir.join("user.png"), b"keep").unwrap();
        prune(&dir, 0);
        assert!(!file.exists());
        assert_eq!(fs::read(dir.join("user.png")).unwrap(), b"keep");
    }

    #[test]
    fn local_automatic_targets_are_rejected_and_retries_are_bounded() {
        for uri in [
            "http://localhost/preview.jpg", "https://127.0.0.1/preview.jpg",
            "https://[::1]/preview.jpg", "https://host.local/a.png",
            "https://user@example.org/a", "file:///a", "https://example.org:8080/a",
        ] {
            assert!(remote_uri(uri).is_err());
        }
        for target in ["::1", "fc00::1", "::ffff:192.168.10.1", "127.0.0.1", "100.64.0.10", "169.254.1.1"] {
            assert!(!public(target.parse().unwrap()));
        }
        let art = Thumbnails::default();
        for i in 0..768 { art.failed(i.to_string()); }
        assert_eq!(art.failed.lock().unwrap().len(), 512);
        assert!(art.throttled("767"));
        art.failed.lock().unwrap().insert("767".into(), Instant::now() - RETRY_AFTER);
        assert!(!art.throttled("767"));
    }

    #[tokio::test]
    async fn transfer_limits_apply_to_headers_and_chunked_bodies() {
        async fn fixture(response: Vec<u8>) -> Result<Vec<u8>> {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = Url::parse(&format!("http://{}/fixture", socket.local_addr()?))?;
            let serve = tokio::spawn(async move {
                let (mut stream, _) = socket.accept().await.unwrap();
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(&response).await;
            });
            let client = Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
            let result = download(&client, url).await;
            serve.await?;
            result
        }
        let bytes = fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nxyz".to_vec()).await.unwrap();
        assert_eq!(bytes, b"xyz");
        let oversized = b"HTTP/1.1 200 OK\r\nContent-Length: 4194305\r\n\r\n".to_vec();
        assert!(fixture(oversized).await.unwrap_err().to_string().contains("4 МиБ"));
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n400001\r\n".to_vec();
        chunked.resize(chunked.len() + MAX_BYTES + 1, 0);
        chunked.extend_from_slice(b"\r\n0\r\n\r\n");
        assert!(fixture(chunked).await.unwrap_err().to_string().contains("4 МиБ"));
    }
}
