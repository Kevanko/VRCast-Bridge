//! Settings shared with 0.62.x. Unknown saved fields survive partial updates.

use super::{recovery::Recovery, storage::Layout};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::Path;

const LANGUAGES: &[&str] = &["auto", "ru", "en"];
const FONTS: &[&str] = &["", "unbounded", "exo", "rubik", "comfortaa", "serif", "lora", "mono", "pixel"];
const THEMES: &[&str] = &[
    "midnight", "minimal", "minimal-light", "stage", "terminal", "matrix", "night", "broadcast", "projector",
];

#[derive(Debug, PartialEq)]
pub struct LegacyAppearance {
    pub theme: String,
    pub lang: String,
    pub font: String,
    pub scale: f32,
}

fn choice<'a>(value: &'a Value, allowed: &[&str], default: &'a str) -> &'a str {
    value.as_str().filter(|s| allowed.contains(s)).unwrap_or(default)
}

/// Bootstrap a first native window from only the four persisted UI choices.
/// Never inspect or export WebView browser data. The service remains the
/// authority if a very large or temporarily unavailable profile is skipped.
pub fn legacy_appearance(data: &Path) -> Option<LegacyAppearance> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default, rename_all = "camelCase")]
    struct AppearanceFields {
        theme: Value,
        ui_lang: Value,
        ui_font: Value,
        ui_scale: Value,
    }

    let bytes = super::storage::profile_hint(&data.join("config.json"), 256 * 1024)?;
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') { return None; }
    let fields = serde_json::from_slice::<AppearanceFields>(bytes).ok()?;
    Some(LegacyAppearance {
        theme: choice(&fields.theme, THEMES, "midnight").to_owned(),
        lang: choice(&fields.ui_lang, LANGUAGES, "auto").to_owned(),
        font: choice(&fields.ui_font, FONTS, "").to_owned(),
        scale: ui_scale(&fields.ui_scale).and_then(|n| n.as_f64()).unwrap_or(1.) as f32,
    })
}

pub(super) fn defaults() -> Value {
    let mut defaults = json!({
        "outputMode": "local", "servers": [], "activeServerId": "", "quality": "720p", "fps": 60,
        "captureMode": "monitor", "captureMonitorId": "", "captureWindowHandle": "",
        "regionX": 0, "regionY": 0, "regionWidth": 1280, "regionHeight": 720,
        "audioMode": "system", "captureAudioDevice": "", "audioOutputId": "", "audioProcessId": "",
        "loopMode": "once", "playbackSpeed": 1, "captureVolume": 1.5, "mediaVolume": 1,
        "mediaQuality": "720p", "mediaFps": 60, "localAppVolume": 1, "muteLocalApp": false
    });
    let other = json!({
        "routeAuto": true, "remoteBindAddress": "", "remoteBindName": "",
        "muteDevice": "", "cacheRoot": "", "videoBitrate": 0, "autoQuality": true,
        "cacheLimitGb": 0, "encoderMode": "auto", "whiteIp": "", "tunnelProvider": "auto",
        "closeToTray": true, "lanAccess": false, "deviceName": "", "deviceId": "",
        "accessPin": "", "pairedPhones": [], "port": 4717,
        "theme": "midnight", "uiLang": "auto", "uiFont": "", "uiScale": 1, "directAccess": false
    });
    defaults.as_object_mut().unwrap().extend(other.as_object().unwrap().clone());
    defaults
}

pub(super) fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
}

fn numeric(n: f64) -> Value {
    if n.fract() == 0.0 { json!(n as i64) } else { json!(n) }
}

fn ui_scale(value: &Value) -> Option<Value> {
    let raw = number(value)?;
    // GPUI stores the scale as f32. serde_json widens that value, so a
    // 110% button can arrive as 1.100000023841858 instead of 1.1.
    [0.9, 1., 1.1, 1.2].into_iter()
        .find(|&n| raw == n || raw == f64::from(n as f32))
        .map(numeric)
}

fn valid_pin(text: &str) -> bool {
    (4..=8).contains(&text.len()) && text.bytes().all(|n| n.is_ascii_digit())
}

pub(super) fn truncate(value: &str, max: usize) -> String {
    // The 0.62.x UI limits strings in UTF-16 code units.
    let mut units = 0;
    value.chars().take_while(|ch| {
        units += ch.len_utf16();
        units <= max
    }).collect()
}

fn closest_bitrate(n: f64) -> Value {
    if n == 0.0 {
        return json!(0);
    }
    let nearest = [1500, 2500, 4500, 8000].into_iter().min_by(|a, b| {
        (n - f64::from(*a)).abs().total_cmp(&(n - f64::from(*b)).abs())
    });
    json!(nearest.unwrap_or(0))
}

pub(super) fn load(layout: &Layout, recovery: &Recovery) -> Result<(Value, bool)> {
    let path = layout.data.join("config.json");
    let mut config = defaults();
    let mut stored_loop = false;
    let mut saved = recovery.read(&path)?;
    if saved.as_ref().is_some_and(|v| !v.is_object()) {
        recovery.quarantine(&path)?;
        saved = None;
    }
    if saved.is_none() {
        saved = recovery.pending(&path, 4 << 20, |v| {
            matches!(v["outputMode"].as_str(), Some("local" | "tunnel" | "remote"))
                && v["servers"].is_array() && v["quality"].is_string()
                && super::queue::valid_loop(&v["loopMode"])
        })?;
    }
    if let Some(saved) = saved {
        if let Some(values) = saved.as_object() {
            config["routeAuto"] = json!(false);
            config.as_object_mut().unwrap().extend(values.clone());
            stored_loop = super::queue::valid_loop(&saved["loopMode"]);
            if !stored_loop { config["loopMode"] = json!("once"); }
            config["videoBitrate"] = closest_bitrate(number(&saved["videoBitrate"]).unwrap_or(0.0));
            // Legacy renderer used Number(config.uiScale). Older imports can
            // contain a decimal string, whereas GPUI consumes a JSON number.
            if let Some(scale) = ui_scale(&saved["uiScale"]) {
                config["uiScale"] = scale;
            }
            // String(config.accessPin) in 0.62.x also accepted integer PINs
            // from imported profiles. Never parse an actual string as a
            // number: it can contain meaningful leading zeroes.
            if let Some(pin) = saved["accessPin"].as_f64()
                .filter(|n| n.fract() == 0. && (1000.0..=99999999.0).contains(n))
            {
                config["accessPin"] = json!(pin.to_string());
            }
            if saved["theme"] == "" {
                config["theme"] = json!("midnight");
            }
            for field in ["servers", "pairedPhones"] {
                if !config[field].is_array() {
                    config[field] = json!([]);
                }
            }
        }
    }
    if !config["deliveryAuto"].is_boolean() {
        config["deliveryAuto"] = json!(config["outputMode"] == "local");
    }
    Ok((config, stored_loop))
}

pub(super) fn only_measurements(current: &Value, changes: &Value) -> bool {
    fn rates(before: &Value, after: &Value, keys: &[&str]) -> bool {
        let Some(fields) = after.as_object() else { return false; };
        let mut allowed = if before.is_object() { before.clone() } else { json!({}) };
        for &key in keys {
            if let Some(new) = fields.get(key) && new != &before[key] {
                if !new.as_u64().is_some_and(|v| v > 0 && v <= u32::MAX as u64) { return false; }
                allowed[key] = new.clone();
            }
        }
        &allowed == after
    }
    let Some(fields) = changes.as_object() else { return false; };
    fields.iter().all(|(name, value)| match name.as_str() {
        "tunnelSpeeds" => rates(&current[name], value, &["cloudflare", "serveo", "pinggy"]),
        "servers" => {
            let (Some(before), Some(after)) = (current[name].as_array(), value.as_array()) else { return false; };
            before.len() == after.len() && before.iter().zip(after).all(|(a, b)| {
                if a == b { return true; }
                if !a.is_object() || !b.is_object()
                    || !rates(&a["channelKbps"], &b["channelKbps"], &["direct", "vpn"])
                { return false; }
                let mut allowed = a.clone();
                allowed["channelKbps"] = b["channelKbps"].clone();
                &allowed == b
            })
        }
        _ => false,
    })
}

pub(super) fn patch(current: &Value, incoming: &Value) -> Result<Value> {
    let patch = incoming.as_object().ok_or_else(|| anyhow::anyhow!("Нужен объект настроек."))?;
    let mut next = current.clone();
    for (field, value) in patch {
        let key = field.as_str();
        let text = value.as_str().unwrap_or("");
        let allowed: &[&str] = match key {
            "outputMode" => &["local", "tunnel", "remote"],
            "quality" | "mediaQuality" => &["480p", "720p", "1080p"],
            "captureMode" => &["desktop", "monitor", "window", "region"],
            "audioMode" => &["none", "system", "output", "process", "device"],
            "encoderMode" => &["auto", "gpu", "cpu"],
            "tunnelProvider" => &["auto", "cloudflare", "serveo", "pinggy"],
            "loopMode" => &["once", "one", "all"],
            "uiLang" => LANGUAGES,
            "uiFont" => FONTS,
            _ => &[],
        };
        if !allowed.is_empty() {
            if value.is_string() && allowed.contains(&text) {
                next[key] = value.clone();
            }
            continue;
        }
        let range = match key {
            "regionX" | "regionY" => Some((-16384.0, 16384.0)),
            "regionWidth" => Some((64.0, 7680.0)),
            "regionHeight" => Some((64.0, 4320.0)),
            "captureVolume" => Some((0.0, 6.0)),
            "localAppVolume" => Some((0.02, 1.0)),
            "mediaVolume" => Some((0.0, 4.0)),
            "cacheLimitGb" => Some((0.0, 200.0)),
            _ => None,
        };
        if let Some((min, max)) = range {
            if let Some(n) = number(value) {
                next[key] = numeric(n.clamp(min, max));
            }
            continue;
        }
        let options: &[f64] = match key {
            "fps" | "mediaFps" => &[30., 60.],
            "playbackSpeed" => &[0.5, 0.75, 1., 1.25, 1.5, 2.],
            _ => &[],
        };
        if !options.is_empty() {
            if let Some(n) = number(value).filter(|n| options.contains(n)) {
                next[key] = numeric(n);
            }
            continue;
        }
        match key {
            "uiScale" => {
                if let Some(scale) = ui_scale(value) { next[key] = scale; }
            }
            "port" => {
                if let Some(port) = number(value).filter(|n| n.fract() == 0. && (1024.0..=65400.0).contains(n)) {
                    next[key] = numeric(port);
                }
            }
            "videoBitrate" => {
                if let Some(n) = number(value) {
                    next[key] = closest_bitrate(n);
                }
            }
            "deliveryAuto" | "autoQuality" | "muteLocalApp" | "closeToTray" | "lanAccess"
            | "routeAuto" | "directAccess" if value.is_boolean() => next[key] = value.clone(),
            "cacheRoot" if value.is_string() => {
                let root = text.trim();
                ensure!(root.is_empty() || (Path::new(root).is_absolute() && root.encode_utf16().count() <= 300),
                    "Укажите полный путь к папке кеша.");
                next[key] = json!(root);
            }
            "accessPin" if value.is_string() && (text.is_empty() || valid_pin(text)) => next[key] = value.clone(),
            "theme" if (1..=24).contains(&text.len())
                && text.bytes().all(|n| n.is_ascii_lowercase() || n == b'-') => next[key] = value.clone(),
            "whiteIp" if value.is_string() => {
                let host = text.trim().split_once("://").map_or(text.trim(), |(_, rest)| rest);
                let host = host.split('/').next().unwrap_or_default();
                let host = if host.parse::<IpAddr>().is_ok() { host } else { host.split(':').next().unwrap_or_default() };
                next[key] = json!(host.chars().filter(|ch| ch.is_ascii_alphanumeric() || ".:-".contains(*ch)).take(60).collect::<String>());
            }
            "remoteBindAddress" if value.is_string() => {
                if text == "__auto" || text.is_empty() || text.parse::<IpAddr>().is_ok() {
                    next[key] = json!(if text == "__auto" { "" } else { text });
                    if !incoming["routeAuto"].is_boolean() {
                        next["routeAuto"] = json!(text == "__auto");
                    }
                    if !incoming["remoteBindName"].is_string() {
                        next["remoteBindName"] = json!("");
                    }
                }
            }
            "deviceName" if value.is_string() => {
                let plain: String = text.chars().filter(|ch| !ch.is_control()).collect();
                next[key] = json!(truncate(plain.trim(), 40));
            }
            "captureWindowHandle" | "audioProcessId" if value.is_string() || value.is_u64() => {
                let digits: String = value.to_string().chars().filter(char::is_ascii_digit).collect();
                next[key] = json!(truncate(&digits, if key == "captureWindowHandle" { 24 } else { 16 }));
            }
            "captureMonitorId" | "captureAudioDevice" | "remoteBindName" | "audioOutputId" | "muteDevice"
            | "activeServerId" | "deviceId" if value.is_string() => {
                let limit = match key { "audioOutputId" => 500, "muteDevice" => 300, _ => 180 };
                next[key] = json!(truncate(text, limit));
            }
            // Internal writes. Network callers are restricted to the controls allowlist upstream.
            "servers" | "pairedPhones" if value.is_array() => next[key] = value.clone(),
            "tunnelSpeeds" if value.is_object() => next[key] = value.clone(),
            _ => {}
        }
    }
    if next["outputMode"] != current["outputMode"] && !incoming["deliveryAuto"].is_boolean() {
        next["deliveryAuto"] = json!(false);
    }
    Ok(next)
}

pub(super) fn public(config: &Value) -> Value {
    // Allow known public fields, so extensions in later versions cannot expose credentials.
    let mut view = defaults();
    for (key, value) in view.as_object_mut().unwrap() {
        if let Some(saved) = config.get(key) {
            *value = saved.clone();
        }
    }
    view.as_object_mut().unwrap().remove("accessPin");
    view.as_object_mut().unwrap().remove("deviceId");
    view["accessPinSet"] = json!(config["accessPin"].as_str().is_some_and(valid_pin));
    // Invalid and future appearance options stay on disk but cannot break
    // the current renderer or leave all buttons in a group unselected.
    for (field, allowed, default) in [
        ("uiLang", LANGUAGES, "auto"), ("uiFont", FONTS, ""), ("theme", THEMES, "midnight"),
    ] {
        view[field] = json!(choice(&config[field], allowed, default));
    }
    view["uiScale"] = ui_scale(&config["uiScale"]).unwrap_or_else(|| json!(1));
    view["deliveryAuto"] = config["deliveryAuto"].clone();
    view["servers"] = Value::Array(config["servers"].as_array().into_iter().flatten().map(|server| {
        json!({
            "id": server["id"], "name": server["name"], "host": server["host"],
            "owner": server["owner"].as_str().unwrap_or(""), "rtspPort": server["rtspPort"],
            "addedAt": server["addedAt"], "reachable": server["reachable"].as_bool(),
            "permanentLink": server["permanentLink"] != false,
            "channel": server["channel"].as_str().filter(|s| !s.is_empty()).unwrap_or("live")
        })
    }).collect());
    view["pairedPhones"] = Value::Array(config["pairedPhones"].as_array().into_iter().flatten().map(|phone| {
        json!({"id": phone["id"], "name": phone["name"], "at": phone["at"], "kind": phone["kind"].as_str().unwrap_or("phone")})
    }).collect());
    view
}
