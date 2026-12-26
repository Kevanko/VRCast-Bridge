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

fn numeric(value: &Value, names: &[&str]) -> Value {
    let mut out = fields(value, names);
    if let Some(fields) = out.as_object_mut() {
        fields.retain(|_, v| v.is_number() || v.is_boolean() || v.is_null());
    }
    out
}

fn measurement(test: &Value) -> Value {
    if !test.is_object() { return Value::Null; }
    let mut out = numeric(test, &["running","kbps","ttfbMs","at"]);
    if !string(&test["error"]).is_empty() {
        // Native errors may carry an address or a tool path.
        out["error"] = "Не удалось измерить скорость.".into();
    }
    out
}

fn tunnel(tunnel: &Value) -> Value {
    let mut view = fields(tunnel, &["state","provider","serves","verifying","expiresInMinutes"]);
    view["url"] = url(&tunnel["url"], false).into();
    view["ready"] = (tunnel["ready"] == true).into();
    let providers = ["cloudflare","serveo","pinggy"];
    view["speeds"] = numeric(&tunnel["speeds"], &providers);
    let test = &tunnel["test"];
    let mut results = json!({});
    for key in providers {
        if test["results"][key].is_object() {
            results[key] = measurement(&test["results"][key]);
        }
    }
    let current = string(&test["current"]);
    let current = if current == "all" || providers.contains(&current) { current } else { "" };
    view["test"] = json!({"running":test["running"] == true,"current":current,"results":results});
    view["metrics"] = if tunnel["metrics"].is_object() {
        numeric(&tunnel["metrics"], &["checkedAt","segmentMs","throughputMbps","durationSec",
            "audienceLatencySec","audienceLatencyMaxSec"])
    } else { Value::Null };
    view
}

/// The mobile browser rewrites 127.0.0.1 to its LAN host. A desktop RTSP
/// listener restricted to loopback would become an unreachable LAN link.
/// The same phone listener already serves read-only HLS when LAN is on.
fn player(value: &Value, lan_rtsp: bool) -> String {
    let link = url(&value["playbackUrl"], false);
    if !lan_rtsp && Url::parse(&link).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "rtsp" | "rtspt") && parsed.host_str() == Some("127.0.0.1")
    }) {
        let fallback = url(&value["localPlaybackUrl"], false);
        if Url::parse(&fallback).is_ok_and(|parsed| parsed.scheme() == "http"
            && parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/stream/live.m3u8") {
            return fallback;
        }
        return String::new();
    }
    link
}

pub(super) fn status(value: &Value) -> Value {
    let mut view = fields(value, &["appVersion","port","running","activeKind","currentId","linkReady"]);
    let config = &value["config"];
    let mut settings = fields(config, &["outputMode","activeServerId","tunnelProvider","deliveryAuto",
        "quality","fps","mediaQuality","mediaFps","videoBitrate","encoderMode",
        "theme","uiLang","uiFont","mediaVolume","loopMode","playbackSpeed"]);
    settings["servers"] = Value::Array(items(&config["servers"]).iter()
        .map(|s| fields(s, &["id","name","reachable","permanentLink","owner"])).collect());
    view["config"] = settings;
    view["queue"] = rows(&value["queue"]);
    view["collections"] = collections(&value["collections"]);
    view["playback"] = fields(&value["playback"], &["paused","busy","buffering","revision","speed","loopMode","canSeek"]);
    view["progress"] = if value["progress"].is_object() {
        fields(&value["progress"], &["elapsed","duration","buffered"])
    } else { Value::Null };
    let perf = &value["performance"];
    let mut performance = numeric(perf, &["pendingProfile","bitrateLimited","targetBitrateKbps",
        "remoteBudgetKbps","remoteCapacityKbps","remoteBacklogSec"]);
    performance["remoteSpeedTest"] = measurement(&perf["remoteSpeedTest"]);
    for prop in ["outputProfile", "desiredProfile"] {
        performance[prop] = if perf[prop].is_object() { fields(&perf[prop], &["quality","fps","bitrateKbps"]) }
            else { Value::Null };
    }
    view["performance"] = performance;
    let rtsp = &value["rtsp"];
    let live = rtsp["live"] == true;
    let lan: Vec<_> = items(&rtsp["lanUrls"]).iter().map(|v| url(v, false))
        .filter(|s| live && !s.is_empty()).collect();
    view["playbackUrl"] = player(value, !lan.is_empty()).into();
    let remote = if rtsp["remote"].is_object() {
        numeric(&rtsp["remote"], &["configured","reachable","pushing","live","channelRejected"])
    } else { Value::Null };
    view["rtsp"] = json!({"lanUrls":lan,"live":live,"remote":remote});
    view["tunnel"] = tunnel(&value["tunnel"]);
    view["stream"] = fields(&value["stream"], &["ready","state","segmentCount"]);
    view["delivery"] = fields(&value["delivery"], &["mode","phase","ready","auto","friendsCanSee"]);
    view
}

pub(super) fn response(path: &str, value: &Value, mobile_snapshot: impl FnOnce() -> Value) -> Value {
    // A command may already include the service snapshot. Filter that exact
    // revision instead of cloning the whole queue again on every volume
    // event. Inspection and playlist questions need no snapshot at all.
    let snapshot = || {
        let current = value.get("status").unwrap_or(value);
        if current["queue"].is_array() && current["config"].is_object() && current["stream"].is_object() {
            status(current)
        } else { mobile_snapshot() }
    };
    if path == "/api/collections/folder" { return json!({"ok":true}); }
    if path.starts_with("/api/collections") {
        let mut result = collections(value);
        if value.get("status").is_some() { result["status"] = snapshot(); }
        return result;
    }
    if path == "/api/queue/inspect" {
        let mut metadata = fields(value, &["kind","title","count","name","id","site","episode","team","translation"]);
        if value.get("cover").is_some() { metadata["cover"] = url(&value["cover"], true).into(); }
        if let Some(choices) = value["qualities"].as_array() {
            metadata["qualities"] = Value::Array(choices.iter().filter(|v| v.is_number()).cloned().collect());
        }
        for key in ["teams","seasons","episodes","translations"] {
            if let Some(array) = value[key].as_array() {
                metadata[key] = Value::Array(array.iter().map(|v| {
                    if v.is_object() { fields(v, &["id","name","number","count","title","translation","kind"]) }
                    else if v.is_number() || v.is_string() { v.clone() } else { Value::Null }
                }).collect());
            }
        }
        return metadata;
    }
    if let Some(ask) = value.get("ask") {
        let mut safe = fields(ask, &["kind","count","title","name","total","max"]);
        if let Some(single) = ask["single"].as_bool() { safe["single"] = single.into(); }
        return json!({"ask":safe});
    }
    if let Some(added) = value.get("added") {
        let mut reply = json!({});
        reply["added"] = if added.is_number() { added.clone() } else { rows(added) };
        reply["status"] = snapshot();
        return reply;
    }
    snapshot()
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
                let id = string(&config["deviceId"]);
                // 0.62.x issued UUIDs. Keep non-UUID legacy data local.
                view["id"] = if id.is_empty() || playback.is_some() && uuid::Uuid::parse_str(id).is_err() {
                    self.0.device_id.clone()
                } else { id.to_owned() }.into();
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
    fn episode_picker_round_trips_quality_translation_and_scope_with_no_private_urls() {
        let mut source = json!({
            "kind":"anime","site":"AnimeLib","title":"Synthetic series","cover":"/thumbs/show.jpg?v=2",
            "episode":"7","team":"4","translation":"5","qualities":[1080,720,480,360,"private"],
            "episodes":[{"id":"7","number":"1","name":"Pilot","sourceUrl":"private-stream"}],
            "teams":[{"id":"4","name":"Guest","translation":"5","kind":"Voice","key":"private"}]
        });
        let page = response("/api/queue/inspect", &source, || panic!("unexpected status read"));
        assert_eq!(page["site"],"AnimeLib");
        assert_eq!(page["cover"],"/thumbs/show.jpg?v=2");
        assert_eq!(page["teams"][0]["kind"],"Voice");
        assert_eq!(page["qualities"],json!([1080,720,480,360]));
        assert!(!page.to_string().contains("private"));
        let request = policy::body("/api/queue", &json!({
            "anime":{"episode":page["episode"],"team":page["team"],"scope":"from",
                "translation":page["teams"][0]["translation"],"quality":page["qualities"][1],
                "file":"private-path"}
        })).unwrap();
        assert_eq!(request["anime"],json!({"episode":"7","team":"4","scope":"from","translation":"5","quality":720}));
        source["cover"] = "https://guest.invalid/logo.jpg?token=private".into();
        assert_eq!(response("/api/queue/inspect",&source,|| panic!("unexpected status read"))["cover"],"");
    }

    #[test]
    fn a_phone_gets_hls_instead_of_an_inaccessible_loopback_rtsp_port() {
        let mut raw = json!({
            "playbackUrl":"rtspt://127.0.0.1:8554/live",
            "localPlaybackUrl":"http://127.0.0.1:8553/stream/live.m3u8",
            "rtsp":{"live":true,"lanUrls":[]}
        });
        assert_eq!(status(&raw)["playbackUrl"], raw["localPlaybackUrl"]);
        raw["rtsp"]["lanUrls"] = json!(["rtspt://192.168.10.11:8554/live"]);
        assert_eq!(status(&raw)["playbackUrl"], raw["playbackUrl"]);
        raw["rtsp"]["live"] = false.into();
        let view = status(&raw);
        assert_eq!(view["playbackUrl"], raw["localPlaybackUrl"]);
        assert_eq!(view["rtsp"]["lanUrls"], json!([]));
        raw["localPlaybackUrl"] = "http://127.0.0.1:8553/api/status".into();
        assert_eq!(status(&raw)["playbackUrl"], "");
        for link in ["https://public.invalid/stream/live.m3u8", "rtspt://public.invalid:8554/channel"] {
            raw["playbackUrl"] = link.into();
            assert_eq!(status(&raw)["playbackUrl"], link);
        }
    }

    #[test]
    fn playlist_prompt_allows_a_single_item_without_copying_private_source_details() {
        let question = json!({"ask":{"title":"List", "count":6, "single":true,
            "url":"private", "entries":[{"token":"private"}]}});
        let public = response("/api/queue", &question, || panic!("unexpected status read"));
        assert_eq!(public, json!({"ask":{"title":"List","count":6,"single":true}}));
        let answer = policy::body("/api/queue", &json!({"url":"https://example.invalid/watch",
            "confirm":"single", "accessPin":"private"})).unwrap();
        assert_eq!(answer["confirm"], "single");
        assert!(!answer.to_string().contains("private"));
    }

    #[test]
    fn paired_diagnostics_keep_measurements_without_tool_paths_or_stream_secrets() {
        let raw = json!({
            "performance":{"remoteSpeedTest":{"running":false, "kbps":3600,"ttfbMs":77,
                "error":"private-path", "server":"private-host"},"remoteBacklogSec":0.25},
            "tunnel":{"test":{"running":true,"current":"all","results":{
                "cloudflare":{"kbps":5000,"ttfbMs":250,"path":"private-tool"},
                "serveo":{"error":"private-service"},"pinggy":{"kbps":"private-name"},
                "private-host":{"kbps":123}}},
                "speeds":{"cloudflare":7000,"private-service":123},
                "metrics":{"audienceLatencySec":2.5,"address":"private-host"}},
            "rtsp":{"remote":{"live":true,"pushing":true,"url":"rtspt://private-host/secret"}},
            "config":{"servers":[{"id":"a","owner":"Bridge","user":"private-user"}]}
        });
        let safe = status(&raw);
        assert!(!safe.to_string().contains("private"));
        assert_eq!(safe["config"]["servers"][0]["owner"], "Bridge");
        assert_eq!(safe["performance"]["remoteSpeedTest"]["kbps"], 3600);
        assert_eq!(safe["performance"]["remoteBacklogSec"], 0.25);
        assert_eq!(safe["tunnel"]["test"]["results"]["cloudflare"]["ttfbMs"], 250);
        assert!(safe["tunnel"]["test"]["results"]["serveo"]["error"].is_string());
        assert_eq!(safe["tunnel"]["speeds"]["cloudflare"], 7000);
        assert_eq!(safe["tunnel"]["metrics"]["audienceLatencySec"], 2.5);
        assert_eq!(safe["rtsp"]["remote"]["live"], true);
    }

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
        let upload = response("/api/queue/upload",&json!({"added":raw["queue"]}),|| status(&raw));
        assert!(!upload.to_string().contains("private"));
        let mut full = raw;
        full["stream"] = json!({"ready":true, "secret":"private"});
        let returned = response("/api/playback",&full,|| panic!("duplicate status read"));
        assert_eq!(returned["stream"]["ready"], true);
        assert_eq!(returned["queue"], safe["queue"]);
        assert!(!returned.to_string().contains("private"));
    }
}
