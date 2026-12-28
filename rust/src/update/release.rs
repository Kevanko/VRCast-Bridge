//! Release discovery returns a pinned native candidate only. Never expose a
//! download URL or an authorization-bearing redirect through the public UI.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Url, redirect};
use semver::Version;
use serde_json::Value;
use std::time::Duration;

pub(super) const MAX_BYTES: u64 = 512 * 1024 * 1024;
const REPO: &str = "Kevanko/VRCast-Bridge";
const MAX_INFO: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub version: String,
    pub length: u64,
    pub sha256: String,
    pub notes: String,
    pub url: Url,
}

fn numeric_version(text: &str) -> Option<Version> {
    if text.is_empty() || text.len() > 54 || !text.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let v = Version::parse(text).ok()?;
    (v.to_string() == text).then_some(v)
}

pub(super) fn version(text: &str) -> Option<Version> {
    numeric_version(text).filter(|v| *v >= Version::new(0, 63, 0))
}

#[cfg(any(windows, test))]
pub(super) fn legacy_version(text: &str) -> Option<Version> {
    numeric_version(text).filter(|v| *v < Version::new(0, 63, 0))
}

fn permitted(url: &Url) -> bool {
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        && url.port_or_known_default() == Some(443) && url.fragment().is_none()
        && matches!(url.host_str(), Some("api.github.com" | "github.com" |
            "release-assets.githubusercontent.com" | "objects.githubusercontent.com" |
            "github-releases.githubusercontent.com"))
}

pub(super) fn client() -> Result<Client> {
    Ok(Client::builder().https_only(true).user_agent("VRCast-Bridge/native")
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .redirect(redirect::Policy::custom(|redirect| {
            if redirect.previous().len() >= 5 || !permitted(redirect.url()) {
                return redirect.error("Недопустимый адрес загрузки обновления");
            }
            redirect.follow()
        })).build()?)
}

pub(super) async fn latest(http: &Client) -> Result<Option<Candidate>> {
    let mut response = http.get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15)).send().await
        .map_err(|e| e.without_url()).context("Не удалось связаться с GitHub.")?;
    ensure!(response.status() == 200, "GitHub ответил {}.", response.status().as_u16());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
        ensure!(bytes.len().saturating_add(chunk.len()) <= MAX_INFO, "Слишком большой ответ GitHub.");
        bytes.extend_from_slice(&chunk);
    }
    parse(&serde_json::from_slice(&bytes).context("Не удалось прочитать описание выпуска.")?,
        env!("CARGO_PKG_VERSION"))
}

pub(super) fn digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse(release: &Value, current: &str) -> Result<Option<Candidate>> {
    if release["draft"] == true || release["prerelease"] == true { return Ok(None); }
    let tag = release["tag_name"].as_str().context("У выпуска нет номера версии.")?;
    let plain = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let Some(next) = version(plain) else { return Ok(None) };
    if next <= Version::parse(current)? { return Ok(None); }
    let mut assets = release["assets"].as_array().into_iter().flatten().filter(|asset| {
        asset["name"].as_str().is_some_and(|name| {
            name.eq_ignore_ascii_case("VRCast.Bridge.exe") || name.eq_ignore_ascii_case("VRCast Bridge.exe")
        })
    });
    let Some(asset) = assets.next() else { return Ok(None) };
    ensure!(assets.next().is_none(), "У выпуска несколько установщиков Windows.");
    let length = asset["size"].as_u64().filter(|&n| (1..=MAX_BYTES).contains(&n))
        .context("Недопустимый размер обновления.")?;
    let sha256 = asset["digest"].as_str().and_then(|s| s.strip_prefix("sha256:")).filter(|s| digest(s))
        .context("GitHub не передал контрольную сумму SHA-256.")?.to_ascii_lowercase();
    let raw = asset["browser_download_url"].as_str().unwrap_or_default();
    let name = asset["name"].as_str().unwrap_or_default().replace(' ', "%20");
    let expected = format!("https://github.com/{REPO}/releases/download/{tag}/{name}");
    if raw != expected { bail!("Установщик опубликован по неизвестному адресу."); }
    let url = Url::parse(raw)?;
    ensure!(permitted(&url), "Недопустимый адрес загрузки.");
    let notes = release["body"].as_str().unwrap_or_default().chars()
        .filter(|c| !c.is_control() || matches!(*c, '\n' | '\r' | '\t')).take(400).collect();
    Ok(Some(Candidate { version: plain.into(), length, sha256, notes, url }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use super::*;

    fn listing(tag: &str) -> Value {
        json!({"tag_name":tag, "body":"a".repeat(900), "assets":[
            {"name":"some-helper.exe"},
            {"name":"VRCast.Bridge.exe","digest":format!("sha256:{}","AB".repeat(32)),
            "size":999,"browser_download_url":format!("https://github.com/{REPO}/releases/download/{tag}/VRCast.Bridge.exe")}
        ]})
    }

    #[test]
    fn only_a_newer_stable_native_release_can_be_selected() {
        for tag in ["v0.62.6","0.62.99","v0.63.1","0.63.2-rc.1","0.63.2+preview",
            "v.63.3","v00.64.0","../1.0.0","v1.0.0/dir","1.2"] {
            assert!(parse(&listing(tag), "0.63.1").unwrap().is_none());
        }
        let release = listing("v0.64.0");
        let candidate = parse(&release, "0.63.1").unwrap().unwrap();
        assert_eq!(candidate.length, 999);
        assert_eq!(candidate.sha256, "ab".repeat(32));
        assert_eq!(candidate.notes.len(), 400);
        for key in ["draft", "prerelease"] {
            let mut item = release.clone();
            item[key] = true.into();
            assert!(parse(&item,"0.63.1").unwrap().is_none());
        }
        for (key, bad) in [
            ("size", json!(0)),("size",json!(MAX_BYTES + 1)), ("digest", Value::Null),
            ("digest", json!("sha1:abc")), ("digest",json!(format!("sha256:{}","xy".repeat(32)))),
            ("browser_download_url",json!("https://github.com/unrelated/repo/releases/download/v0.64.0/VRCast.Bridge.exe")),
        ] {
            let mut item = release.clone();
            item["assets"][1][key] = bad;
            assert!(parse(&item, "0.63.1").is_err());
        }
    }

    #[test]
    fn only_https_release_redirects_are_accepted() {
        for raw in ["https://github.com.invalid/file", "https://github.com:555/file", "http://github.com/file",
            "https://test@github.com/file", "https://127.0.0.1/x", "https://a.githubusercontent.com/file"] {
            assert!(!permitted(&Url::parse(raw).unwrap()));
        }
        assert!(permitted(&Url::parse("https://release-assets.githubusercontent.com/blob?token=example").unwrap()));
    }
}
