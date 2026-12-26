//! The LAN listener is never an administrator, even on loopback. Keep the
//! control surface and request fields explicit and independent of desktop APIs.
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::http::{HeaderMap, Uri, header, uri::Authority};
use serde_json::{Value, json};
use tokio::time::timeout;
use url::{Host, Url};

use super::string;

pub(super) fn private_ip(addr: IpAddr) -> bool {
    match addr.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn allowed_host(raw: &str, port: u16) -> bool {
    let Ok(value) = raw.parse::<Authority>() else { return false };
    if raw.contains('@') || value.port_u16().unwrap_or(80) != port { return false; }
    let host = value.host().trim_matches(['[', ']']);
    if let Ok(ip) = host.parse::<IpAddr>() { return private_ip(ip); }
    if host == "localhost" { return true; }
    let Some(name) = host.strip_suffix(".local") else { return false };
    !name.is_empty() && name.len() <= 63 && !name.starts_with('-') && !name.ends_with('-')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

pub(super) fn local_origin(headers: &HeaderMap, uri: &Uri, ip: IpAddr, port: u16) -> bool {
    if !private_ip(ip) || uri.scheme().is_some() || uri.authority().is_some() { return false; }
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else { return false };
    let host = host.to_ascii_lowercase();
    if !allowed_host(&host, port) || headers.get_all(header::HOST).iter().count() != 1
        || headers.get_all(header::ORIGIN).iter().count() > 1 {
        return false;
    }
    if let Some(origin) = headers.get(header::ORIGIN)
        && !origin.as_bytes().eq_ignore_ascii_case(format!("http://{host}").as_bytes()) {
        return false;
    }
    if uri.path().starts_with("/api/")
        && headers.get("sec-fetch-site").is_some_and(|v| v.as_bytes() == b"cross-site") {
        return false;
    }
    true
}

fn public_ip(addr: IpAddr) -> bool {
    if private_ip(addr) { return false; }
    match addr.to_canonical() {
        IpAddr::V4(ip) => {
            !matches!(ip.octets(), [0, ..] | [100, 64..=127, ..] | [224..=255, ..])
                && !ip.is_documentation()
        }
        IpAddr::V6(ip) => !ip.is_multicast() && !ip.is_unspecified()
            && ip.segments()[..6] != [0; 6] && ip.segments()[..2] != [0x2001, 0x0db8],
    }
}

fn public_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.contains('.') && !["localhost", "local", "internal", "home.arpa", "lan"]
        .iter().any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

pub(super) async fn public_media(input: &str, offline: bool) -> bool {
    let Ok(url) = Url::parse(input) else { return false };
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty()
        || url.password().is_some() || url.port_or_known_default().is_none() {
        return false;
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => public_ip(ip.into()),
        Some(Host::Ipv6(ip)) => public_ip(ip.into()),
        Some(Host::Domain(host)) if !offline && public_host(host) => {
            let Ok(Ok(addrs)) = timeout(Duration::from_secs(5), tokio::net::lookup_host((host, 0))).await
                else { return false };
            only_public(addrs.map(|addr| addr.ip()))
        }
        _ => false,
    }
}

fn only_public(addrs: impl IntoIterator<Item = IpAddr>) -> bool {
    let mut found = false;
    for ip in addrs {
        if !public_ip(ip) { return false; }
        found = true;
    }
    found
}

fn id(part: &str) -> bool {
    !part.is_empty() && part.len() <= 128
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(super) fn allowed(method: &str, path: &str) -> bool {
    match (method, path) {
        ("GET", "/api/status" | "/api/events" | "/api/pair/check" | "/api/capture-preview"
            | "/api/collections" | "/api/collections/folder") => true,
        ("POST", "/api/pair/forget" | "/api/playback" | "/api/stop" | "/api/skip" | "/api/start/queue"
            | "/api/start/screen" | "/api/queue" | "/api/queue/inspect" | "/api/queue/move"
            | "/api/queue/upload" | "/api/config" | "/api/tunnels/test" | "/api/servers/speedtest"
            | "/api/collections") => true,
        ("DELETE", "/api/queue") => true,
        ("DELETE", rest) if rest.starts_with("/api/queue/") => id(&rest["/api/queue/".len()..]),
        ("GET", rest) if rest.starts_with("/api/local-media/") => id(&rest["/api/local-media/".len()..]),
        (_, rest) if rest.starts_with("/api/collections/") => {
            let rest = &rest["/api/collections/".len()..];
            match (method, rest.split_once('/')) {
                ("PATCH" | "DELETE", None) => id(rest),
                ("POST", Some((key, "activate" | "duplicate" | "clear"))) => id(key),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn fields(value: &Value, names: &[&str]) -> Value {
    let mut out = json!({});
    for &key in names {
        if let Some(item) = value.get(key)
            && !item.is_array() && !item.is_object() {
            out[key] = item.clone();
        }
    }
    out
}

pub(super) fn body(path: &str, input: &Value) -> Option<Value> {
    let selected = match path {
        "/api/config" => fields(input, &["outputMode", "activeServerId", "tunnelProvider",
            "quality", "fps", "mediaQuality", "mediaFps", "videoBitrate", "encoderMode", "applyLive"]),
        "/api/playback" => {
            if !matches!(string(&input["action"]), "pause" | "resume" | "toggle" | "seek" | "next"
                | "previous" | "jump" | "loop" | "speed" | "volume") { return None; }
            fields(input, &["action", "id", "position", "speed", "volume", "mode", "revision"])
        }
        "/api/queue" | "/api/queue/inspect" => {
            let mut selected = fields(input, &["url", "confirm"]);
            if input["anime"].is_object() {
                selected["anime"] = fields(&input["anime"], &["episode", "team", "translation", "scope",
                    "quality", "translationId", "season", "from", "to", "all"]);
            }
            selected
        }
        "/api/start/queue" => fields(input, &["id", "index"]),
        "/api/queue/move" => fields(input, &["id", "to"]),
        path if path.starts_with("/api/collections") => fields(input, &["name"]),
        _ => json!({}),
    };
    Some(selected)
}

pub(super) fn local_addresses() -> Vec<Ipv4Addr> {
    let mut result = vec![];
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for nic in interfaces {
            let IpAddr::V4(ip) = nic.ip() else { continue };
            if !ip.is_private() || result.contains(&ip) { continue; }
            let name = nic.name.to_ascii_lowercase();
            if ["virtualbox", "vmware", "vethernet", "hyper-v", "docker", "vbox", "wsl", "wintun", "mihomo", "clash"]
                .iter().any(|name_fragment| name.contains(name_fragment)) { continue; }
            result.push(ip);
        }
    }
    result.sort_by_key(|ip| !matches!(ip.octets(), [192, 168, ..] | [10, ..]));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn restrict_host_origin_and_source_even_if_remote_supplies_a_forwarded_address() {
        for raw in ["192.168.1.5:4717", "my-pc.local:4717", "[::1]:4717", "127.0.0.1:4717"] {
            assert!(allowed_host(raw, 4717), "{raw}");
        }
        for raw in ["192.168.1.5:80","evil.example:4717","192.168.1.2.evil:4717","user@localhost:4717",""] {
            assert!(!allowed_host(raw, 4717), "{raw}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4717"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        let uri = "/api/status".parse().unwrap();
        assert!(!local_origin(&headers, &uri, IpAddr::from([8,8,8,8]), 4717));
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://example.invalid"));
        assert!(!local_origin(&headers, &uri, IpAddr::from([127,0,0,1]), 4717));
    }

    #[tokio::test]
    async fn local_sources_and_mixed_dns_answers_are_rejected_without_network_access() {
        for raw in ["http://localhost.", "http://127.1/", "http://[::1]/", "http://[::ffff:127.0.0.1]/",
            "https://169.254.169.254", "http://[fd01::1]/", "file:///C:/test.mp4", "https://user:pw@example.invalid"] {
            assert!(!public_media(raw, true).await);
        }
        assert!(!only_public([IpAddr::from([1,1,1,1]), IpAddr::from([192,168,0,2])]));
        assert!(only_public([IpAddr::from([1,1,1,1])]));
        assert!(!only_public([]));
    }

    #[test]
    fn administrative_routes_and_privileged_fields_are_not_in_the_phone_contract() {
        for (verb, path) in [("POST", "/api/shutdown"), ("GET","/api/servers/a/key"),
            ("POST","/api/collections/open-folder"), ("POST","/api/queue/local"), ("GET","/api/pair/pin"),
            ("POST","/api/update/apply"), ("POST", "/api/pair/remove"), ("DELETE","/api/queue/a%2Fb")] {
            assert!(!allowed(verb, path));
        }
        for (verb, path) in [("GET","/api/status"), ("POST","/api/config"), ("GET","/api/events"),
            ("POST","/api/start/queue"), ("POST","/api/start/screen"), ("POST","/api/collections/aa/activate")] {
            assert!(allowed(verb, path));
        }
        let patch = body("/api/config", &json!({"quality":"720p", "accessPin":"0000",
            "servers":[{"host":"internal"}],"deviceId":"private","cacheRoot":"file","lanAccess":false})).unwrap();
        assert_eq!(patch, json!({"quality":"720p"}));
    }
}
