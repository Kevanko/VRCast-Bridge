//! Server profiles remain compatible with the 0.62.x profile. Keep the
//! secret-bearing records internal; the UI receives explicit public fields.
use super::{Options, Snapshot, network::{self, Probe, Reach, Route},
    now_ms, number, ssh, string};
use anyhow::{Result, anyhow, bail, ensure};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

const DEFAULT_PORT: u16 = 8554;
const MAX_SERVERS: usize = 20;

pub(super) fn list(config: &Value) -> &[Value] {
    config["servers"].as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn find<'a>(config: &'a Value, id: &str) -> Option<&'a Value> {
    list(config).iter().find(|s| !id.is_empty() && s["id"] == id)
}

pub(super) fn host(server: &Value) -> &str { string(&server["host"]) }

pub(super) fn port(server: &Value) -> u16 {
    u16::try_from(number(&server["rtspPort"])).ok().filter(|n| *n != 0).unwrap_or(DEFAULT_PORT)
}

fn parse_port(value: &Value, fallback: u16) -> Result<u16> {
    if value.is_null() || value == 0 || value.as_str().is_some_and(|s| s.trim().is_empty() || s == "0") {
        return Ok(fallback);
    }
    u16::try_from(number(value)).ok().filter(|p| *p != 0)
        .ok_or_else(|| anyhow!("Порт сервера должен быть целым числом от 1 до 65535."))
}

fn address(raw: &str) -> Result<(&str, Option<u16>)> {
    let raw = raw.trim();
    let raw = raw.split_once("://").map_or(raw, |(_, address)| address);
    let name = raw.split('/').next().unwrap_or_default();
    let (name, port) = match name.split_once(':') {
        Some((host, digits)) => (host, Some(digits.parse::<u16>().ok().filter(|p| *p != 0)
            .ok_or_else(|| anyhow!("Порт сервера должен быть целым числом от 1 до 65535."))?)),
        None => (name, None),
    };
    ensure!(!name.is_empty(), "Укажите адрес сервера.");
    ensure!(network::valid_host(name), "Адрес сервера может содержать только буквы, цифры, точки и дефис.");
    Ok((name, port))
}

fn sanitize_channel(value: &str) -> String {
    let name: String = value.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')).collect();
    if name.is_empty() { "live".into() } else { name }
}

fn requested_channel(value: &Value) -> String {
    // Older, already imported profiles may have longer shared paths. The
    // 0.62.x editor and installer limit newly selected channels to 40.
    channel(value).chars().take(40).collect()
}

pub(super) fn channel(server: &Value) -> String { sanitize_channel(string(&server["channel"])) }

pub(super) fn play_url(server: &Value) -> String {
    if !network::valid_host(host(server)) { return String::new(); }
    format!("rtspt://{}:{}/{}", host(server), port(server), channel(server))
}

pub(super) fn push_url(server: &Value, bridge: Option<u16>) -> String {
    let key = string(&server["publishKey"]);
    if key.is_empty() || !network::valid_host(host(server)) { return String::new(); }
    let (host, port) = if let Some(port) = bridge { ("127.0.0.1", port) } else { (host(server), port(server)) };
    let key = utf8_percent_encode(key, NON_ALPHANUMERIC);
    format!("rtsp://vrcast:{key}@{host}:{port}/{}", channel(server))
}

fn public(server: &Value, reach: &Reach) -> Value {
    let id = string(&server["id"]);
    json!({
        "id":id, "name":string(&server["name"]), "host":host(server),
        "owner":string(&server["owner"]), "rtspPort":port(server), "addedAt":server["addedAt"],
        "reachable":reach.get(id).map(|p| p.reachable),
        "permanentLink":server["permanentLink"] != false, "channel":channel(server),
    })
}

pub(super) fn public_list(config: &Value, reach: &Reach) -> Value {
    Value::Array(list(config).iter().map(|s| public(s, reach)).collect())
}

pub(super) async fn probe_all(config: &Value, routes: &[Route], prior: Reach, confirmed: Option<&str>) -> Reach {
    let mut tasks = JoinSet::new();
    let mut result = Reach::new();
    for server in list(config).iter().take(MAX_SERVERS) {
        let id = string(&server["id"]).to_owned();
        if confirmed == Some(id.as_str()) && let Some(live) = prior.get(&id) {
            result.insert(id, live.clone());
            continue;
        }
        let host = host(server).to_owned();
        let port = port(server);
        let previous = prior.get(&id).cloned();
        let routes = routes.to_vec();
        tasks.spawn(async move {
            let probe = if network::valid_host(&host) {
                network::probe_routes(&host, port, &routes, previous.as_ref()).await
            } else { Probe::default() };
            (id, probe)
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok((id, probe)) = joined { result.insert(id, probe); }
    }
    result
}

fn next_name(servers: &[Value]) -> String {
    let options = ["Барсик", "Мурзик", "Рыжик", "Васька", "Тишка", "Пушок", "Дымок", "Персик",
        "Бублик", "Тимофей", "Маркиз", "Захар", "Тихон", "Филя", "Сёма", "Кузя", "Матвей", "Борис",
        "Степан", "Гоша", "Яша", "Тюбик", "Батон", "Компот"];
    let free: Vec<_> = options.into_iter().filter(|name| !servers.iter()
        .any(|s| string(&s["name"]).to_lowercase() == name.to_lowercase())).collect();
    if free.is_empty() { format!("Сервер {}", servers.len() + 1) }
    else { free[rand::random_range(0..free.len())].to_string() }
}

fn link_mode(server: &mut Value, permanent: Option<bool>, regenerate: bool) {
    if let Some(permanent) = permanent { server["permanentLink"] = permanent.into(); }
    if server["permanentLink"] != false {
        server["channel"] = "live".into();
    } else if regenerate || channel(server) == "live" {
        server["channel"] = format!("s{:010x}", rand::random::<u64>() & 0x00ff_ffff_ffff).into();
    }
}

fn title(value: &Value) -> String { string(value).trim().chars().take(60).collect() }

/// A successful attach has already validated this exact RTSP peer. The
/// result belongs to one configuration revision, never to the saved file.
pub(super) struct Attachment {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub revision: u64,
    pub probe: Probe,
    pub checked: Instant,
}

impl Attachment {
    pub fn applies(&self, config: &Value, revision: u64, routes: &[Route]) -> bool {
        self.revision == revision && self.checked.elapsed().as_secs() < 15
            && self.probe.reachable && routes.contains(&self.probe.bound)
            && config["activeServerId"] == self.id
            && find(config, &self.id).is_some_and(|s| host(s) == self.host && port(s) == self.port)
    }
}

pub(super) async fn attach(opts: &Options, view: &Snapshot, body: &Value, install: bool) -> Result<(Value, Option<Attachment>)> {
    ensure!(!opts.offline, super::DISABLED);
    let (host_name, supplied_port) = address(string(&body["host"]))?;
    let records = list(&view.config);
    let prior = records.iter().find(|item| host(item).eq_ignore_ascii_case(host_name));
    ensure!(prior.is_some() || records.len() < MAX_SERVERS, "Сохранено 20 серверов. Удалите ненужный перед добавлением.");
    let mut item = prior.cloned().unwrap_or_else(|| json!({
        "id":Uuid::new_v4().to_string(), "permanentLink":true, "sshPort":22, "user":"root",
        "hostKey":"", "hlsPort":0, "addedAt":chrono::Utc::now().to_rfc3339(),
    }));
    let name = title(&body["name"]);
    item["host"] = host_name.into();
    item["publicIp"] = host_name.into();
    if !name.is_empty() { item["name"] = name.into(); }
    if string(&item["name"]).is_empty() { item["name"] = next_name(records).into(); }
    if body.get("channel").is_some() || item.get("channel").is_none() {
        item["channel"] = if install { requested_channel(body) } else { channel(body) }.into();
    }
    ensure!(network::valid_channel(&channel(&item)), "Слишком длинный путь канала.");
    let rtsp = parse_port(&body["rtspPort"], if install { port(&item) } else { supplied_port.unwrap_or_else(|| port(&item)) })?;
    item["rtspPort"] = rtsp.into();
    let mut verified = None;
    if install {
        let password = string(&body["password"]);
        ensure!(!password.is_empty(), "Укажите пароль root.");
        let user = string(&body["user"]).trim();
        if !user.is_empty() { item["user"] = user.into(); }
        if let Some(port) = supplied_port { item["sshPort"] = port.into(); }
        ssh::install(opts, &mut item, password).await?;
    } else {
        let key = string(&body["key"]).trim();
        ensure!(!key.is_empty() && key.len() <= 4096 && !key.chars().any(char::is_control),
            "Укажите ключ публикации, который выдал сервер при установке.");
        let probe = network::probe_routes(host_name, rtsp, &view.routes,
            view.reach.get(string(&item["id"]))).await;
        ensure!(probe.reachable, "{host_name}:{rtsp} не отвечает на RTSP. Проверьте адрес и порт сервера.");
        item["publishKey"] = key.into();
        verified = Some(Attachment {
            id:string(&item["id"]).to_owned(), host:host_name.to_owned(), port:rtsp,
            revision:view.revision, checked:Instant::now(), probe,
        });
    }
    let mut updated: Vec<_> = records.iter().filter(|s| s["id"] != item["id"]).cloned().collect();
    updated.push(item.clone());
    let mut summary = public(&item, &view.reach);
    if verified.is_some() { summary["reachable"] = true.into(); }
    Ok((json!({
        "server":summary,
        "configPatch":{"servers":updated, "activeServerId":item["id"]},
    }), verified))
}

pub(super) async fn request(opts: &Options, view: &Snapshot, method: &str, path: &str, body: Value) -> Result<Value> {
    let (id, action) = path.strip_prefix("/api/servers/").and_then(|s| s.split_once('/'))
        .ok_or_else(|| anyhow!("Неизвестная команда сервера"))?;
    let mut servers = list(&view.config).to_vec();
    let at = servers.iter().position(|s| !id.is_empty() && s["id"] == id)
        .ok_or_else(|| anyhow!("Сервер не найден."))?;
    let server = &mut servers[at];
    match (method, action) {
        ("GET", "key") => {
            return Ok(json!({"key":string(&server["publishKey"]), "host":host(server), "rtspPort":port(server)}));
        }
        ("POST", "activate") => {
            if view.engine["outputMode"] == "remote" && view.engine["activeServerId"] == id {
                return Ok(json!({"configPatch":{}}));
            }
            return Ok(json!({"configPatch":{"activeServerId":id, "outputMode":"remote", "deliveryAuto":false}}));
        }
        ("POST", "edit") => {
            let name = title(&body["name"]);
            if !name.is_empty() { server["name"] = name.into(); }
            if body.get("host").is_some() {
                let (next, new_port) = address(string(&body["host"]))?;
                if !host(server).eq_ignore_ascii_case(next) {
                    // A new name for the same machine must still authenticate
                    // with its saved SSH identity. Never auto-enrol a replacement
                    // by dropping that identity during a display-address edit.
                    server["host"] = next.into();
                    server["publicIp"] = next.into();
                }
                if let Some(p) = new_port { server["rtspPort"] = p.into(); }
            }
            if let Some(permanent) = body["permanentLink"].as_bool() {
                link_mode(server, Some(permanent), false);
            }
        }
        ("POST", "channel") => { server["channel"] = requested_channel(&body).into(); }
        ("POST", "linkmode") => {
            link_mode(server, body["permanent"].as_bool(), body["regenerate"] == true);
        }
        ("POST", "remove") => {
            let password = string(&body["password"]);
            let cleaned = if password.is_empty() { false } else {
                ensure!(!opts.offline, super::DISABLED);
                ssh::remove(opts, server, password).await?;
                true
            };
            servers.remove(at);
            let mut patch = json!({"servers":servers});
            if view.config["activeServerId"] == id {
                patch["activeServerId"] = servers.first().map_or("", |s| string(&s["id"])).into();
            }
            if servers.is_empty() && view.engine["outputMode"] == "remote" {
                patch["outputMode"] = "local".into();
            }
            return Ok(json!({"cleaned":cleaned,"reason":"","configPatch":patch}));
        }
        _ => bail!("Неизвестная команда сервера"),
    }
    let changed = public(server, &view.reach);
    Ok(json!({"server":changed,"configPatch":{"servers":servers}}))
}

#[derive(Default)]
pub(super) struct Capacity {
    current: u32,
    vpn: bool,
    at: i64,
    error: String,
    running: bool,
}

impl Capacity {
    pub fn begin(&mut self) { self.running = true; self.error.clear(); }

    pub fn cancel(&mut self) { self.running = false; }

    pub fn finish(&mut self, result: Result<u32>, vpn: bool) {
        self.running = false;
        self.at = now_ms();
        match result {
            Ok(kbps) => {
                self.current = kbps;
                self.vpn = vpn;
                self.error.clear();
            }
            Err(err) => self.error = err.to_string(),
        }
    }

    fn capacity(&self, server: &Value, vpn: bool) -> u32 {
        if self.current != 0 && self.vpn == vpn { self.current }
        else { number(&server["channelKbps"][if vpn { "vpn" } else { "direct" }]) }
    }

    pub fn budget(&self, server: Option<&Value>, vpn: bool) -> u32 {
        let Some(server) = server else { return 0 };
        // The engine alone responds to live RTSP queue pressure. A second
        // controller here would lower the bitrate twice on the same event.
        let line = self.capacity(server, vpn);
        if line == 0 { 0 } else { (line as f64 * 0.78 - 160.0).round().max(800.0) as u32 }
    }

    pub fn public(&self, server: Option<&Value>, vpn: bool) -> Value {
        let kbps = server.map_or(0, |item| self.capacity(item, vpn));
        let test = if server.is_some() {
            let current = if self.vpn == vpn { self.current } else { 0 };
            json!({"running":self.running, "kbps":current, "at":self.at, "error":self.error})
        } else { Value::Null };
        json!({"remoteCapacityKbps":kbps, "remoteBudgetKbps":self.budget(server, vpn), "remoteSpeedTest":test})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn standby_probe_does_not_duplicate_a_confirmed_publishers_watchdog() -> Result<()> {
        use tokio::{net::TcpListener, io::{AsyncReadExt,AsyncWriteExt}};
        let active = TcpListener::bind("127.0.0.1:0").await?;
        let spare = TcpListener::bind("127.0.0.1:0").await?;
        let config = json!({"servers":[
            {"id":"live","host":"127.0.0.1","rtspPort":active.local_addr()?.port()},
            {"id":"spare","host":"127.0.0.1","rtspPort":spare.local_addr()?.port()},
        ]});
        let responder = tokio::spawn(async move {
            let (mut socket,_) = spare.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") && header.len() < 1024 {
                header.push(socket.read_u8().await.unwrap());
            }
            assert!(header.starts_with(b"OPTIONS "));
            socket.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n").await.unwrap();
        });
        let mut cache = Reach::new();
        cache.insert("live".into(), Probe {reachable:true,..Default::default()});
        let state = probe_all(&config,&[None],cache,Some("live")).await;
        assert!(state["live"].reachable && state["spare"].reachable);
        responder.await?;
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), active.accept()).await.is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_host_and_port_and_preserves_channel_constraints() {
        assert_eq!(address("rtsp://example.invalid:8555/live").unwrap(), ("example.invalid", Some(8555)));
        for host in ["-bad", "name:99999", "user@host", "host;echo", "host:0", "127.0.0.1\r\ninside"] {
            assert!(address(host).is_err());
        }
        assert!(parse_port(&json!("2;\nX"), DEFAULT_PORT).is_err());
        assert_eq!(parse_port(&json!(""), DEFAULT_PORT).unwrap(), DEFAULT_PORT);
        assert_eq!(sanitize_channel("cam/../_À-4"), "cam_-4");
        let legacy="studio-".repeat(45);
        let profile=json!({"host":"relay.invalid","channel":legacy,"publishKey":"fixture"});
        assert_eq!(play_url(&profile),format!("rtspt://relay.invalid:8554/{legacy}"));
        assert!(push_url(&profile,None).ends_with(&format!("/{legacy}")));
        assert_eq!(requested_channel(&profile),legacy[..40]);
    }

    #[test]
    fn public_views_exclude_authentication_fields_and_internal_bridge() {
        let mut server = json!({"id":"a","host":"relay.invalid","publishKey":"secret@x@",
            "hostKey":"fingerprint","channel":"live","password":"ignored"});
        assert_eq!(play_url(&server), "rtspt://relay.invalid:8554/live");
        assert_eq!(push_url(&server, Some(9999)), "rtsp://vrcast:secret%40x%40@127.0.0.1:9999/live");
        let preview = public(&server, &Reach::default()).to_string();
        for field in ["secret", "fingerprint", "hostKey", "publishKey", "password"] {
            assert!(!preview.contains(field));
        }
        link_mode(&mut server, Some(false), false);
        let first = channel(&server);
        assert!(first.starts_with('s'));
        link_mode(&mut server, None, false);
        assert_eq!(channel(&server), first);
        link_mode(&mut server, Some(true), true);
        assert_eq!(channel(&server), "live");
    }

    #[test]
    fn different_start_budgets_for_vpn_and_direct() {
        let s = json!({"channelKbps":{"direct":10000,"vpn":2000}});
        let c = Capacity::default();
        assert_eq!(c.budget(Some(&s), true), 1400);
        assert_eq!(c.budget(Some(&s), false), 7640);
        assert_eq!(c.budget(None, true), 0);
    }
}
