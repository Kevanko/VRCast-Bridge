//! Interrupted downloads are isolated by expected digest. Existing paths are
//! read only. Always write to a newly created file to leave linked files alone.
use super::{bundle, release::Candidate};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Response, StatusCode, header};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::{fs::File, io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt}, time::sleep};

fn partial(data: &Path, item: &Candidate) -> PathBuf {
    data.join("update").join(format!("native-{}.part.exe", item.sha256))
}

async fn header_check(http: &Client, item: &Candidate, position: u64) -> Result<(Response, bool)> {
    let get = || http.get(item.url.clone()).header(header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(600));
    let mut response = if position == 0 { get() }
        else { get().header(header::RANGE, format!("bytes={position}-")) }
        .send().await.map_err(|e| e.without_url())?;
    if response.status() == StatusCode::RANGE_NOT_SATISFIABLE && position > 0 {
        response = get().send().await.map_err(|e| e.without_url())?;
    }
    let append = match response.status() {
        StatusCode::OK => false,
        StatusCode::PARTIAL_CONTENT if position > 0 => {
            let expected = format!("bytes {position}-{}/{}", item.length - 1, item.length);
            ensure!(response.headers().get(header::CONTENT_RANGE)
                .is_some_and(|v| v.as_bytes() == expected.as_bytes()), "Сервер вернул другой диапазон обновления.");
            true
        }
        code => bail!("Сервер обновлений ответил {}.", code.as_u16()),
    };
    let expected = if append { item.length - position } else { item.length };
    ensure!(response.content_length().is_none_or(|v| v == expected), "Размер обновления изменился.");
    Ok((response, append))
}

async fn stream(http: &Client, path: &Path, item: &Candidate, progress: &impl Fn(u64)) -> Result<()> {
    let dir = path.parent().context("Нет папки обновлений.")?;
    let temp = tempfile::Builder::new().prefix("native-").suffix(".part.exe").tempfile_in(dir)?;
    let (writer, temporary) = temp.into_parts();
    let mut file = File::from_std(writer);
    let mut hash = Sha256::new();
    let mut offset = 0u64;
    if path.try_exists()? {
        let mut old = File::from_std(bundle::open_file(path)?);
        if old.metadata().await?.len() <= item.length {
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let read = old.read(&mut chunk).await?;
                if read == 0 { break; }
                offset += read as u64;
                ensure!(offset <= item.length, "Размер файла изменился.");
                hash.update(&chunk[..read]);
                file.write_all(&chunk[..read]).await?;
            }
        }
    }
    // A close or crash can leave a complete but invalid partial file.
    if offset == item.length && format!("{:x}", hash.clone().finalize()) != item.sha256 {
        file.set_len(0).await?;
        file.rewind().await?;
        hash = Sha256::new();
        offset = 0;
    }
    file.flush().await?;
    temporary.persist(path).map_err(|e| e.error)?;
    progress(offset);
    if offset < item.length {
        let (mut response, append) = header_check(http, item, offset).await?;
        if !append && offset != 0 {
            file.set_len(0).await?;
            file.rewind().await?;
            hash = Sha256::new();
            offset = 0;
            progress(0);
        }
        while let Some(bytes) = response.chunk().await.map_err(|e| e.without_url())? {
            offset = offset.checked_add(bytes.len() as u64).context("Неверный размер обновления.")?;
            ensure!(offset <= item.length, "Обновление больше объявленного размера.");
            file.write_all(&bytes).await?;
            hash.update(&bytes);
            progress(offset);
        }
    }
    file.flush().await?;
    ensure!(offset == item.length, "Файл скачался не полностью.");
    ensure!(format!("{:x}", hash.finalize()) == item.sha256, "Контрольная сумма SHA-256 не совпадает.");
    file.sync_all().await?;
    Ok(())
}

pub(super) async fn receive(http: &Client, data: &Path, item: &Candidate, progress: impl Fn(u64)) -> Result<PathBuf> {
    let dir = data.join("update");
    bundle::ensure_dir(&dir)?;
    let path = partial(data, item);
    for retries in 0..3 {
        match stream(http, &path, item, &progress).await {
            Ok(()) => return Ok(path),
            Err(err) if retries < 2 && err.downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.is_timeout() || e.is_body() || e.is_connect() || e.is_decode()) => {
                sleep(Duration::from_millis(350 << retries)).await;
            }
            Err(err) => return Err(err),
        }
    }
    Err(anyhow!("Не удалось получить обновление."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::HeaderMap, routing::get};
    use std::{fs, sync::{Arc, Mutex}};

    #[tokio::test]
    async fn resume_full_fallback_wrong_ranges_and_digest_mismatch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = b"synthetic unsigned update";
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let router = Router::new().route("/file", get(move |headers: HeaderMap| {
            let log = log.clone();
            async move {
                let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).unwrap_or_default();
                log.lock().unwrap().push(range.to_owned());
                let (status, content_range, bytes) = match range {
                    "bytes=3-" => (StatusCode::PARTIAL_CONTENT, format!("bytes 3-{}/{}", data.len()-1,data.len()), &data[3..]),
                    "bytes=5-" => (StatusCode::PARTIAL_CONTENT, "bytes 0-5/6".to_owned(), &data[..6]),
                    _ => (StatusCode::OK, String::new(), &data[..]),
                };
                (status, [(header::CONTENT_RANGE, content_range)], bytes)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file", listener.local_addr()?).parse()?;
        let task = tokio::spawn(async move { axum::serve(listener, router).await });
        let http = Client::builder().no_proxy().build()?;
        let mut item = Candidate { url, version: "0.64.0".into(),length:data.len() as u64,
            notes:String::new(), sha256:format!("{:x}", Sha256::digest(data)) };
        fs::create_dir(dir.path().join("update"))?;
        let part = partial(dir.path(), &item);
        for prefix in [3, 4, 5] {
            fs::write(&part, &data[..prefix])?;
            let result = receive(&http, dir.path(), &item, |_| {}).await;
            if prefix == 5 {
                assert!(result.is_err());
                assert_eq!(fs::read(&part)?, &data[..prefix]);
            } else {
                assert_eq!(fs::read(result?)?, data);
            }
        }
        let app = super::super::Updater::new(dir.path().to_owned());
        app.publish_listing(Some(item.clone()));
        for stale in [None, Some("0.63.1")] {
            let err = app.request("POST", "/api/update/apply", stale).await.unwrap_err();
            assert!(err.to_string().contains("Список обновлений изменился"));
            assert_eq!(app.status()["installing"], false);
        }
        fs::write(&part, &data[..3])?;
        assert_eq!(fs::read(app.download(&http, &item).await?)?,data);
        let status = app.status();
        assert_eq!(status["installing"],true);
        assert_eq!(status["percent"],100);
        assert_eq!(status["ready"],false);
        assert_eq!(status["swapReady"],false);
        app.shutdown();
        item.sha256 = "11".repeat(32);
        assert!(receive(&http, dir.path(), &item, |_| {}).await.is_err());
        assert_eq!(*requests.lock().unwrap(), ["bytes=3-", "bytes=4-", "bytes=5-", "bytes=3-", ""]);
        task.abort();
        Ok(())
    }
}
