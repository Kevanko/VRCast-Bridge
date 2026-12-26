//! Stream only explicitly selected queue items and validated thumbnails.
//! Never map a caller-supplied path to the host filesystem.
use std::io;
use std::path::Path;
use std::time::Duration;

use axum::{
    Json, body::Body, extract::Request, http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, TryStreamExt};
use tokio::{fs::File, io::{AsyncReadExt, AsyncSeekExt}};
use tokio_util::io::{ReaderStream, StreamReader};

use super::{Control, Device, Phone, error, not_found, view};

fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 { return None; }
    let raw = value.strip_prefix("bytes=")?;
    let (a, b) = raw.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        if n == 0 { return None; }
        return Some((size.saturating_sub(n), size - 1));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() { size - 1 } else { b.parse::<u64>().ok()?.min(size - 1) };
    (start < size && start <= end).then_some((start, end))
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|v| v.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

pub(super) async fn local(phone: &Phone, device: &Device, id: &str, headers: &HeaderMap) -> Response {
    let path = match phone.0.library.local_media_path(id).await {
        Ok(path) => path,
        Err(415) => return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Этот файл нельзя открыть в браузере."),
        Err(_) => return not_found(),
    };
    let Ok(mut file) = File::open(&path).await else { return not_found() };
    let Ok(metadata) = file.metadata().await else { return not_found() };
    let size = metadata.len();
    if !metadata.is_file() || size == 0 { return not_found(); }
    let request = headers.get(header::RANGE);
    let (start, end) = if let Some(raw) = request {
        let Some(pair) = raw.to_str().ok().and_then(|s| range(s, size)) else {
            return (StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE,format!("bytes */{size}"))]).into_response();
        };
        pair
    } else { (0, size - 1) };
    if file.seek(io::SeekFrom::Start(start)).await.is_err() { return not_found(); }
    if !phone.valid(device) { return phone.unauthenticated(); }
    let length = end - start + 1;
    let (client, token, port) = (phone.clone(), device.clone(), phone.port());
    let stream = ReaderStream::with_capacity(file.take(length), 64 * 1024)
        .take_while(move |_| std::future::ready(client.port() == port && client.valid(&token)));
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime(&path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length);
    if request.is_some() {
        builder = builder.status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| not_found())
}

pub(super) async fn thumbnail(phone: &Phone, device: &Device, path: &str) -> Response {
    let Some(path) = phone.0.library.thumbnail_path(path) else { return not_found() };
    let Ok(file) = File::open(&path).await else { return not_found() };
    let Ok(meta) = file.metadata().await else { return not_found() };
    if !meta.is_file() || meta.len() > 5 * 1024 * 1024 { return not_found(); }
    if !phone.valid(device) { return phone.unauthenticated(); }
    ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, no-store")],
        Body::from_stream(ReaderStream::new(file))).into_response()
}

pub(super) async fn upload<S: Control>(phone: &Phone, device: Device, request: Request, service: &S) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let Some(name) = url::form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
        (key == "name" && value.len() <= 1024).then(|| value.into_owned())
    }) else { return error(StatusCode::BAD_REQUEST, "Укажите имя файла.") };
    let length = request.headers().get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
    let mut changes = phone.0.changed.subscribe();
    let port = phone.port();
    let valid = || phone.port() == port && phone.valid(&device);
    if !valid() { return phone.unauthenticated(); }
    let input = request.into_body().into_data_stream().map_err(io::Error::other);
    let reader = StreamReader::new(input);
    // The response uses the service's complete status below. Avoid building
    // a second library snapshot for every upload, especially on long queues.
    let write = phone.0.library.upload_for_service(&name, length, reader);
    tokio::pin!(write);
    loop {
        tokio::select! {
            biased;
            _ = changes.recv() => { if !valid() { return phone.unauthenticated(); } }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                if !valid() { return phone.unauthenticated(); }
            }
            result = &mut write => {
                if !valid() { return phone.unauthenticated(); }
                return match result {
                    Ok(value) => (StatusCode::CREATED,
                        Json(view::response("/api/queue/upload", &value, || service.snapshot()))).into_response(),
                    Err(_) => error(StatusCode::BAD_REQUEST, "Не удалось загрузить файл. Проверьте формат и свободное место."),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_media_types_match_the_phone_player() {
        for (file, kind) in [("clip.AAC","audio/aac"), ("clip.opus","audio/ogg"),
            ("clip.M4A","audio/mp4"), ("clip.mp4","video/mp4"), ("clip.webm","video/webm")] {
            assert_eq!(mime(Path::new(file)), kind);
        }
    }

    #[test]
    fn bounded_single_media_ranges() {
        assert_eq!(range("bytes=10-20", 100), Some((10,20)));
        assert_eq!(range("bytes=0-1000", 100), Some((0,99)));
        assert_eq!(range("bytes=80-", 100), Some((80,99)));
        assert_eq!(range("bytes=-12", 100), Some((88,99)));
        assert_eq!(range("bytes=-120", 100), Some((0,99)));
        for bad in ["bytes=100-","bytes=100-20","bytes=80-40","bytes=-0","bytes=1-3,5-9","rows=1-3"] {
            assert!(range(bad, 100).is_none());
        }
    }
}
