//! Explicit phone projections. Do not copy the full desktop status and then
//! attempt to redact unknown future fields.
use super::{Phone, pairing, policy::{self, fields}, string};
use serde_json::{Value, json};
use url::Url;

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn url(input: &Value, thumbnail: bool) -> String {
    let source = string(input);
    if thumbnail && source.starts_with("/thumbs/") && !source.contains("..")
        && !source.contains(['\\', '#', '\r', '\n']) && source.len() <= 240 {
        return source.to_owned();
    }
    let Ok(value) = Url::parse(source) else { return String::new() };
    if value.host_str().is_none() || !value.username().is_empty() || value.password().is_some()
        || value.fragment().is_some() || source.len() > 2048 {
        return String::new();
    }
    if thumbnail {
        if !matches!(value.scheme(), "https" | "http") { return String::new(); }
        if value.query_pairs().any(|(key, _)| {
            let key = key.to_ascii_lowercase();
            ["key","apikey","token","signature","sig","auth","access_token","password"].contains(&key.as_str())
        }) { return String::new(); }
    } else if !matches!(value.scheme(), "http" | "https" | "rtsp" | "rtspt") || value.query().is_some() {
        return String::new();
    }
    source.to_owned()
}

fn row(item: &Value) -> Value {
    let mut out = fields(item, &["id","title","duration","unavailable","hasVideo","hasAudio","live","local"]);
    out["thumbnail"] = url(&item["thumbnail"], true).into();
    out
}

fn rows(value: &Value) -> Value {
    queue(items(value))
}

pub(super) fn queue(rows: &[Value]) -> Value {
    Value::Array(rows.iter().map(row).collect())
}

fn collections(value: &Value) -> Value {
    let lists: Vec<_> = items(&value["collections"]).iter().map(|list| {
        let mut item = fields(list, &["id","name","active","count","durationSec","updatedAt"]);
        if list.get("cover").is_some() { item["cover"] = url(&list["cover"], true).into(); }
        item
    }).collect();
    json!({"active":string(&value["active"]), "collections":lists})
}

pub(super) fn status(value: &Value) -> Value {
    let mut view = fields(value, &["appVersion","port","running","activeKind","currentId","linkReady"]);
    let config = &value["config"];
    let mut settings = fields(config, &["outputMode","activeServerId","tunnelProvider","deliveryAuto",
        "quality","fps","mediaQuality","mediaFps","videoBitrate","encoderMode",
        "theme","uiLang","uiFont","mediaVolume","loopMode","playbackSpeed"]);
    settings["servers"] = Value::Array(items(&config["servers"]).iter()
        .map(|s| fields(s, &["id","name","reachable","permanentLink"])).collect());
    view["config"] = settings;
    view["queue"] = rows(&value["queue"]);
    view["collections"] = collections(&value["collections"]);
    view["playback"] = fields(&value["playback"], &["paused","busy","buffering","revision","speed","loopMode","canSeek"]);
    view["progress"] = if value["progress"].is_object() {
        fields(&value["progress"], &["elapsed","duration","buffered"])
    } else { Value::Null };
    let perf = &value["performance"];
    let mut performance = fields(perf, &["pendingProfile","bitrateLimited","targetBitrateKbps","remoteBudgetKbps"]);
    for prop in ["outputProfile", "desiredProfile"] {
        performance[prop] = if perf[prop].is_object() { fields(&perf[prop], &["quality","fps","bitrateKbps"]) }
            else { Value::Null };
    }
    view["performance"] = performance;
    let lan: Vec<_> = items(&value["rtsp"]["lanUrls"]).iter().map(|v| url(v, false))
        .filter(|s| !s.is_empty()).collect();
    view["rtsp"] = json!({"lanUrls":lan, "live":value["rtsp"]["live"] == true});
    view["playbackUrl"] = url(&value["playbackUrl"], false).into();
    view["tunnel"] = json!({"url":url(&value["tunnel"]["url"], false), "ready":value["tunnel"]["ready"] == true});
    view["stream"] = fields(&value["stream"], &["ready","state","segmentCount"]);
    view["delivery"] = fields(&value["delivery"], &["mode","phase","ready","auto","friendsCanSee"]);
    view
}

pub(super) fn response(path: &str, value: &Value, snapshot: &Value) -> Value {
    if path == "/api/collections/folder" { return json!({"ok":true}); }
    if path.starts_with("/api/collections") {
        let mut result = collections(value);
        if value.get("status").is_some() { result["status"] = status(snapshot); }
        return result;
    }
    if path == "/api/queue/inspect" {
        let mut metadata = fields(value, &["kind","title","count","name","id"]);
        for key in ["teams","seasons","episodes","translations"] {
            if let Some(array) = value[key].as_array() {
                metadata[key] = Value::Array(array.iter().map(|v| {
                    if v.is_object() { fields(v, &["id","name","number","count","title"]) }
                    else if v.is_number() || v.is_string() { v.clone() } else { Value::Null }
                }).collect());
            }
        }
        return metadata;
    }
    if let Some(ask) = value.get("ask") {
        return json!({"ask":fields(ask, &["kind","count","title","name","total","max"])});
    }
    if let Some(added) = value.get("added") {
        let added = if added.is_number() { added.clone() } else { rows(added) };
        return json!({"added":added,"status":status(snapshot)});
    }
    status(snapshot)
}

impl Phone {
    /// Anonymous discovery is read-only. Device identifiers, addresses, media
    /// and settings are never sent to an unpaired browser.
    pub(super) async fn lan_info(&self, trusted: bool, playback: Option<Value>) -> Value {
        let port = self.port();
        let mut info = self.0.library.with_config(|config| {
            let name = string(&config["deviceName"]).trim();
            let name = if name.is_empty() { &self.0.host_name } else { name };
            let mut view = json!({
                "name":name, "version":env!("CARGO_PKG_VERSION"), "port":port,
                "theme":string(&config["theme"]), "pinRequired":pairing::fixed_pin(config).is_some(),
            });
            if trusted {
                view["kind"] = "pc".into();
                view["rtspPort"] = port.saturating_add(1).into();
                view["lanAccess"] = (config["lanAccess"] == true).into();
                if playback.is_none() {
                    let id = string(&config["deviceId"]);
                    view["id"] = if id.is_empty() { self.0.device_id.clone() } else { id.to_owned() }.into();
                }
            }
            view
        });
        if trusted {
            let addresses = if self.0.offline { vec![] }
                else { tokio::task::spawn_blocking(policy::local_addresses).await.unwrap_or_default() };
            info["addresses"] = Value::Array(addresses.into_iter()
                .map(|address| Value::String(format!("http://{address}:{port}"))).collect());
            if let Some(playback) = playback {
                let view = status(&playback);
                info["playbackUrl"] = view["playbackUrl"].clone();
                info["rtspLanUrls"] = view["rtsp"]["lanUrls"].clone();
            }
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_paths_credentials_and_admin_settings_never_enter_a_mobile_snapshot() {
        let raw = json!({
            "queue":[{"id":"a","title":"Clip","thumbnail":"/thumbs/a.jpg?v=5",
                "sourceUrl":"file:///private/clip.mkv", "externalSubPath":"/private/subtitle.srt"}],
            "config":{"servers":[{"id":"main","host":"private.invalid","publishKey":"private-key"}],
                "accessPin":"private-pin","pairedPhones":[{"hash":"private-hash"}],"theme":"midnight"},
            "performance":{"outputProfile":{"quality":"720p","fps":60,"secret":"private-extra"}},
            "playbackUrl":"rtsp://vrcast:private-key@example.invalid:8554/live",
            "logs":["private-log"],"cache":{"path":"private-cache"},
            "tunnel":{"url":"https://demo.invalid/stream/live.m3u8"},
        });
        let safe = status(&raw);
        assert!(!safe.to_string().contains("private"));
        assert_eq!(safe["playbackUrl"], "");
        assert_eq!(safe["queue"][0]["thumbnail"], "/thumbs/a.jpg?v=5");
        assert_eq!(safe["performance"]["outputProfile"]["fps"],60);
        let upload = response("/api/queue/upload",&json!({"added":raw["queue"]}),&raw);
        assert!(!upload.to_string().contains("private"));
    }
}
