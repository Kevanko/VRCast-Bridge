//! Disposable LAN integration fixtures. All traffic and synthetic media stay
//! on an ephemeral loopback listener in the build guest.
use super::*;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use reqwest::{Client, Response as ClientResponse};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Clone)]
struct Mock {
    library: Library,
    events: broadcast::Sender<()>,
    revision: Arc<AtomicU64>,
    snapshots: Arc<AtomicU64>,
    calls: Arc<StdMutex<Vec<(String, Value)>>>,
}

impl Control for Mock {
    fn status(&self) -> Value {
        self.snapshots.fetch_add(1, Ordering::AcqRel);
        let mut state = self.library.status();
        state["playback"] = json!({"revision":self.revision.load(Ordering::Acquire)});
        state["logs"] = json!(["private-local-diagnostic"]);
        state["rtsp"] = json!({"lanUrls":["rtspt://192.168.9.9:8554/live"]});
        state["playbackUrl"] = "rtsp://127.0.0.1:8554/live".into();
        state
    }

    fn subscribe(&self) -> broadcast::Receiver<()> { self.events.subscribe() }

    async fn execute(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        self.calls.lock().unwrap().push((path.to_owned(), body.clone()));
        if path == "/api/config" { self.library.configure(body.clone()).await?; }
        if method == "DELETE" && path.starts_with("/api/queue/") {
            self.library.request(method, path, body).await?;
        }
        self.revision.fetch_add(1, Ordering::AcqRel);
        let _ = self.events.send(());
        Ok(json!({"ok":true,"private":"internal-only"}))
    }

    async fn capture(&self) -> Result<Vec<u8>> {
        self.calls.lock().unwrap().push(("/api/capture-preview".into(), Value::Null));
        Ok(b"\x89PNG".to_vec())
    }
}

struct Fixture {
    _profile: TempDir,
    phone: Phone,
    mock: Mock,
    client: Client,
    origin: String,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) { self.server.abort(); }
}

impl Fixture {
    async fn open() -> Self {
        let profile = tempfile::tempdir().unwrap();
        let data = profile.path().to_owned();
        let library = Library::open(data.clone(), data.join("tools")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        library.configure(json!({
            "lanAccess":true, "deviceName":"Synthetic bridge", "deviceId":"private-device",
            "servers":[{"name":"Server","host":"private.invalid","publishKey":"private-publish"}],
            "theme":"midnight",
        })).await.unwrap();
        let mut phone = Phone::new(library.clone(), addr.port());
        Arc::get_mut(&mut phone.0).unwrap().offline = true;
        let mock = Mock {
            library, events:broadcast::channel(16).0,
            revision:Arc::new(AtomicU64::new(1)),
            snapshots:Arc::new(AtomicU64::new(0)),
            calls:Arc::new(StdMutex::new(vec![])),
        };
        let merged = phone.with_control(mock.clone())
            .route("/stream/live.m3u8", get(|| async { "#EXTM3U\n" }));
        let router = phone.protect(merged);
        let server = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
        });
        let client = Client::builder().no_proxy().timeout(Duration::from_secs(8)).build().unwrap();
        Self { _profile:profile, phone, mock, client, origin:format!("http://{addr}"), server }
    }

    fn url(&self, path: &str) -> String { format!("{}{path}", self.origin) }

    async fn get(&self, path: &str, token: &str) -> ClientResponse {
        self.client.get(self.url(path)).header("x-vrcast-token", token).send().await.unwrap()
    }

    async fn post(&self, path: &str, body: Value, token: &str) -> ClientResponse {
        self.client.post(self.url(path)).header("origin",&self.origin).header("x-vrcast-token",token)
            .json(&body).send().await.unwrap()
    }

    async fn pin(&self) -> String {
        self.phone.request("GET", "/api/pair/pin", json!({})).await.unwrap()["pin"].as_str().unwrap().to_owned()
    }

    async fn pair(&self) -> String {
        let pin = self.pin().await;
        let r = self.post("/api/pair", json!({"name":"Synthetic phone","kind":"web","code":pin}), "").await;
        assert_eq!(r.status(), 200);
        let reply: Value = r.json().await.unwrap();
        string(&reply["token"]).to_owned()
    }
}

async fn event(response: &mut ClientResponse) -> Value {
    let mut bytes = vec![];
    while !bytes.ends_with(b"\n\n") {
        let block = timeout(Duration::from_secs(3), response.chunk()).await.unwrap().unwrap().unwrap();
        bytes.extend_from_slice(&block);
    }
    let text = std::str::from_utf8(&bytes).unwrap();
    let data = text.lines().find_map(|line| line.strip_prefix("data:")).unwrap();
    serde_json::from_str(data.trim()).unwrap()
}

#[tokio::test]
async fn browser_assets_discovery_and_stream_are_read_only() {
    let fixture = Fixture::open().await;
    let before = fixture.mock.library.config();
    for path in ["/m", "/m/", "/m/index.html", "/m/logo.svg", "/m/m.css", "/m/themes.css",
        "/m/en.js", "/m/i18n.js", "/m/m.js", "/m/quality.js", "/watch", "/vendor/hls.min.js",
        "/stream/live.m3u8"] {
        let response = fixture.get(path, "").await;
        assert_eq!(response.status(), 200, "{path}");
        let bytes = response.bytes().await.unwrap();
        assert!(!bytes.is_empty());
        if path == "/m/" {
            let html = std::str::from_utf8(&bytes).unwrap();
            assert!(html.contains("/m/m.js?v="));
            assert!(!html.contains("__V__"));
        }
    }
    let info: Value = fixture.get("/api/lan-info","").await.json().await.unwrap();
    assert_eq!(info["name"], "Synthetic bridge");
    for key in ["id","addresses","playbackUrl","rtspLanUrls","accessPin"] { assert!(info.get(key).is_none()); }
    let trusted = fixture.phone.request("GET","/api/lan-info",json!({})).await.unwrap();
    assert_eq!(trusted["id"], "private-device");
    assert_eq!(before, fixture.mock.library.config());
    assert!(fixture.mock.calls.lock().unwrap().is_empty());
    assert_eq!(fixture.get("/m/unknown.js","").await.status(),404);
    for path in ["/api/status","/api/events","/api/pair/pin","/api/servers/a/key","/thumbs/cover.jpg"] {
        assert_eq!(fixture.get(path,"").await.status(),401,"{path}");
    }
    assert_eq!(fixture.client.get(fixture.url("/api/lan-info")).header("origin","http://example.invalid")
        .send().await.unwrap().status(),403);
    assert_eq!(fixture.client.get(fixture.url("/stream/live.m3u8")).header("host","example.invalid:99")
        .send().await.unwrap().status(),403);
    fixture.phone.set_port(0);
    assert_eq!(fixture.get("/m/","").await.status(),403);
}

#[tokio::test]
async fn pairing_persists_the_pc_id_once_without_writing_on_discovery() {
    let fixture = Fixture::open().await;
    fixture.mock.library.configure(json!({"deviceId":""})).await.unwrap();
    let info: Value = fixture.get("/api/lan-info","").await.json().await.unwrap();
    assert!(info.get("id").is_none());
    assert_eq!(fixture.mock.library.config()["deviceId"], "");
    let token = fixture.pair().await;
    let id = fixture.mock.library.config()["deviceId"].clone();
    assert!(Uuid::parse_str(string(&id)).is_ok());
    let info: Value = fixture.get("/api/lan-info",&token).await.json().await.unwrap();
    assert_eq!(info["id"],id);
    let status: Value = fixture.get("/api/status",&token).await.json().await.unwrap();
    assert!(!status.to_string().contains(string(&id)));
    let restored = Phone::new(fixture.mock.library.clone(),fixture.phone.port());
    assert_eq!(restored.lan_info(true, Some(fixture.mock.status())).await["id"],id);
    assert_eq!(fixture.post("/api/pair/forget",json!({}),&token).await.status(), 200);
    let info: Value = fixture.get("/api/lan-info",&token).await.json().await.unwrap();
    assert!(info.get("id").is_none());
    assert_ne!(fixture.pair().await, token);
    assert_eq!(fixture.mock.library.config()["deviceId"],id);
}

#[tokio::test]
async fn successful_pairing_resets_consecutive_errors_but_not_the_shared_budget() {
    let fixture = Fixture::open().await;
    for batch in [4, 4, 4, 3] {
        let valid = fixture.pin().await;
        // A four-digit value cannot equal a rotating six-digit code.
        for _ in 0..batch {
            assert_eq!(fixture.post("/api/pair", json!({"code":"1234"}), "").await.status(), 403);
        }
        let status = fixture.post("/api/pair", json!({"code":valid}), "").await.status();
        assert_eq!(status.as_u16(), if batch == 3 { 429 } else { 200 });
    }
}

fn luminance(theme: &str, variable: &str) -> f64 {
    let value = theme.split_once(&format!("--{variable}:#")).unwrap().1.split(';').next().unwrap();
    let hex = match value.len() {
        3 => value.chars().flat_map(|c| [c,c]).collect::<String>(),
        6 => value.to_owned(),
        _ => panic!("missing navigation color"),
    };
    let linear = |i: usize| {
        let v = f64::from(u8::from_str_radix(&hex[i..i+2],16).unwrap()) / 255.0;
        if v <= 0.04045 { v/12.92 } else { ((v+0.055)/1.055).powf(2.4) }
    };
    0.2126*linear(0) + 0.7152*linear(2) + 0.0722*linear(4)
}

#[tokio::test]
async fn served_navigation_and_theme_changes_reach_an_already_paired_browser() {
    let fixture = Fixture::open().await;
    let token = fixture.pair().await;
    let before = fixture.mock.library.config();
    let html = fixture.get("/m/", "").await.text().await.unwrap();
    let script = fixture.get("/m/m.js", "").await.text().await.unwrap();
    let css = fixture.get("/m/m.css", "").await.text().await.unwrap();
    let palette = fixture.get("/m/themes.css", "").await.text().await.unwrap();
    assert_eq!(html.matches("data-tab=").count(), 4);
    for tab in ["Now","Queue","Links","More"] {
        let (button, hidden) = if tab == "Now" { (" class=\"on\"", "") } else { ("", " hidden") };
        assert!(html.contains(&format!("<button data-tab=\"{tab}\"{button}>")));
        assert!(html.contains(&format!("<section id=\"tab{tab}\" class=\"tab\"{hidden}>")));
    }
    assert!(script.contains("t.hidden = t.id !== 'tab' + name"));
    assert!(script.contains("b.classList.toggle('on', b.dataset.tab === name)"));
    assert!(script.contains("applyTheme(cfg.theme)"));
    assert!(css.contains("nav button.on{color:var(--text)}"));
    assert!(css.contains("nav button.on .ic{color:var(--accent-strong)}"));
    let mut themes = 0;
    for rule in palette.split(":root").skip(1) {
        let theme = rule.split('}').next().unwrap();
        if !theme.contains("--bg:#") { continue; }
        themes += 1;
        let bg = luminance(theme, "bg");
        let contrast = |color: &str| {
            let fg = luminance(theme, color);
            (fg.max(bg)+0.05)/(fg.min(bg)+0.05)
        };
        assert!(contrast("text") >= 4.5 && contrast("text") > contrast("faint"));
        assert!(contrast("accent-strong") >= 3.0 && contrast("faint") >= 4.5);
    }
    assert_eq!(themes, 9);
    assert_eq!(before, fixture.mock.library.config());
    assert!(fixture.mock.calls.lock().unwrap().is_empty());
    let mut stream = fixture.get("/api/events", &token).await;
    assert_eq!(event(&mut stream).await["config"]["theme"], "midnight");
    fixture.mock.library.configure(json!({"theme":"minimal-light","uiLang":"en"})).await.unwrap();
    let _ = fixture.mock.events.send(());
    let changed = event(&mut stream).await;
    assert_eq!(changed["config"]["theme"], "minimal-light");
    assert_eq!(changed["config"]["uiLang"], "en");
}

#[tokio::test]
async fn one_time_pairing_sanitized_controls_revocation_and_sse() {
    let fixture = Fixture::open().await;
    let pin = fixture.pin().await;
    let token = fixture.pair().await;
    assert_eq!(token.len(),32);
    assert_ne!(fixture.pin().await, pin);
    let config = fixture.mock.library.config();
    assert!(!config.to_string().contains(&token));
    assert_eq!(string(&config["pairedPhones"][0]["hash"]).len(),64);
    assert_eq!(fixture.post("/api/pair",json!({"code":pin}),"").await.status(),403);
    let check: Value = fixture.get("/api/pair/check",&token).await.json().await.unwrap();
    let id = string(&check["id"]);
    assert!(!id.is_empty());
    for path in ["/api/shutdown", "/api/servers", "/api/servers/attach", "/api/pair/clear",
        "/api/pair/pin/rotate", "/api/queue/local", "/api/update/apply", "/api/collections/open-folder"] {
        assert_eq!(fixture.post(path,json!({}),&token).await.status(),403,"{path}");
    }
    assert_eq!(fixture.get("/api/servers/one/key",&token).await.status(),403);
    assert_eq!(fixture.post("/api/queue",json!({"url":"http://127.0.0.1/file"}),&token).await.status(),403);
    assert!(fixture.mock.calls.lock().unwrap().is_empty());
    let mut stream = fixture.get("/api/events",&token).await;
    assert_eq!(stream.status(), 200);
    let first = event(&mut stream).await;
    assert_eq!(first["playback"]["revision"],1);
    assert!(!first.to_string().contains("private"));
    assert!(first["config"].get("pairedPhones").is_none());
    let response: Value = fixture.post("/api/config",
        json!({"quality":"720p", "mediaQuality":"720p", "fps":30, "mediaFps":30, "videoBitrate":2500,
            "accessPin":"1234","servers":[],"lanAccess":false, "applyLive":true}), &token).await.json().await.unwrap();
    assert_eq!(response["config"]["fps"],30);
    assert_eq!(response["config"]["videoBitrate"],2500);
    assert!(!response.to_string().contains("internal-only"));
    let cfg = fixture.mock.library.config();
    assert_eq!(cfg["lanAccess"],true);
    assert_eq!(cfg["servers"][0]["publishKey"],"private-publish");
    assert_eq!(cfg["accessPin"],"");
    let changed = event(&mut stream).await;
    assert_eq!(changed["playback"]["revision"],2);
    fixture.phone.request("POST","/api/pair/rename",json!({"id":id,"name":"Viewer"})).await.unwrap();
    assert_eq!(fixture.mock.library.config()["pairedPhones"][0]["name"],"Viewer");
    fixture.phone.request("POST","/api/pair/remove",json!({"id":id})).await.unwrap();
    let end = timeout(Duration::from_secs(3), stream.chunk()).await.unwrap();
    assert!(matches!(end, Ok(None) | Err(_)));
    assert_eq!(fixture.get("/api/status",&token).await.status(),401);
    assert_eq!(fixture.post("/api/start/screen",json!({}),&token).await.status(),401);
}

#[tokio::test]
async fn queue_clear_does_not_require_a_new_video_url() {
    let fixture = Fixture::open().await;
    let token = fixture.pair().await;
    assert_eq!(fixture.client.delete(fixture.url("/api/queue"))
        .header("x-vrcast-token",&token).send().await.unwrap().status(), 200);
    assert_eq!(fixture.client.delete(fixture.url("/api/queue"))
        .send().await.unwrap().status(), 401);
    assert_eq!(fixture.post("/api/queue", json!({}), &token).await.status(), 403);
    let calls = fixture.mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "/api/queue");
}

#[tokio::test]
async fn metadata_probes_never_start_capture_or_feed_workers() {
    let fixture = Fixture::open().await;
    let token = fixture.pair().await;
    for path in ["/api/events", "/api/capture-preview"] {
        let response = fixture.client.head(fixture.url(path)).header("x-vrcast-token", &token)
            .send().await.unwrap();
        assert_eq!(response.status(), 204);
    }
    assert!(fixture.mock.calls.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.events.receiver_count(), 0);
    assert_eq!(fixture.get("/api/capture-preview", &token).await.status(), 200);
    assert_eq!(fixture.mock.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn simultaneous_pairing_uses_the_code_once_and_static_pin_is_optional() {
    let fixture = Fixture::open().await;
    let pin = fixture.pin().await;
    let (a,b) = tokio::join!(
        fixture.post("/api/pair",json!({"code":pin}),""),
        fixture.post("/api/pair",json!({"code":pin}),"")
    );
    let mut statuses = [a.status().as_u16(),b.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses,[200,403]);
    fixture.mock.library.configure(json!({"accessPin":"4567"})).await.unwrap();
    assert_eq!(fixture.get("/api/status","").await.json::<Value>().await.unwrap()["code"],"pin");
    let paired: Value = fixture.post("/api/pair",json!({"code":"4567"}),"").await.json().await.unwrap();
    let token = string(&paired["token"]);
    assert_eq!(fixture.get("/api/status",token).await.status(),200);
    assert_eq!(fixture.post("/api/pair/forget",json!({}),token).await.status(),200);
    assert_eq!(fixture.get("/api/status",token).await.status(),401);
    fixture.mock.library.configure(json!({"lanAccess":false})).await.unwrap();
    assert_eq!(fixture.get("/api/lan-info","").await.status(),403);
    assert_eq!(fixture.get("/stream/live.m3u8","").await.status(),200);
    assert_eq!(fixture.get("/watch","").await.status(),200);
    assert_eq!(fixture.get("/api/status",token).await.status(),403);
}

#[tokio::test]
async fn pairing_limit_evicts_the_oldest_device_and_closes_its_stream() {
    let fixture = Fixture::open().await;
    let oldest = fixture.pair().await;
    let mut entries = vec![];
    for index in 1..20 {
        entries.push(json!({"id":format!("old{index}"),"hash":format!("dummy{index}")}));
    }
    entries.push(fixture.mock.library.config()["pairedPhones"][0].clone());
    fixture.mock.library.configure(json!({"pairedPhones":entries})).await.unwrap();
    let mut stream = fixture.get("/api/events",&oldest).await;
    let _ = event(&mut stream).await;
    let latest = fixture.pair().await;
    let end = timeout(Duration::from_secs(3), stream.chunk()).await.unwrap();
    assert!(matches!(end, Ok(None) | Err(_)));
    assert_eq!(fixture.mock.library.config()["pairedPhones"].as_array().unwrap().len(),20);
    assert_eq!(fixture.get("/api/status",&oldest).await.status(),401);
    assert_eq!(fixture.get("/api/status",&latest).await.status(),200);
    fixture.phone.request("POST","/api/pair/clear",json!({})).await.unwrap();
    assert_eq!(fixture.get("/api/status",&latest).await.status(),401);
}

#[tokio::test]
async fn two_browsers_share_one_snapshot_and_disconnect_without_losing_pairing() {
    let fixture = Fixture::open().await;
    let token = fixture.pair().await;
    let mut one = fixture.get("/api/events",&token).await;
    let initial = event(&mut one).await;
    let mut two = fixture.get("/api/events",&token).await;
    assert_eq!(initial, event(&mut two).await);
    assert_eq!(fixture.mock.snapshots.load(Ordering::Acquire), 1);
    for rev in 2..=100 {
        fixture.mock.revision.store(rev, Ordering::Release);
        let _ = fixture.mock.events.send(());
    }
    let first = event(&mut one).await;
    assert_eq!(first["playback"]["revision"], 100);
    assert_eq!(first, event(&mut two).await);
    assert_eq!(fixture.mock.snapshots.load(Ordering::Acquire), 2);
    fixture.phone.disconnect();
    for mut response in [one, two] {
        let end = timeout(Duration::from_secs(2), response.chunk()).await.unwrap();
        assert!(matches!(end, Ok(None) | Err(_)));
    }
    assert_eq!(fixture.get("/api/pair/check", &token).await.status(), 200);
}

#[test]
fn large_playlists_preserve_every_track_and_the_current_cover_in_one_bounded_event() {
    let tracks: Vec<_> = (0..2000).map(|id| json!({
        "id":format!("track-{id}"),"title":"Тестовый трек".repeat(40),
        "thumbnail":format!("https://example.invalid/{}.jpg","x".repeat(500)),
        "duration":150,"unavailable":false,
    })).collect();
    let bytes = frame(json!({"currentId":"track-3","queue":tracks})).unwrap();
    assert!(bytes.len() <= EVENT_LIMIT);
    let snapshot: Value = serde_json::from_slice(&bytes[6..]).unwrap();
    assert_eq!(snapshot["queue"].as_array().unwrap().len(),2000);
    assert!(snapshot["queue"][3]["thumbnail"].is_string());
    assert_eq!(snapshot["queue"][1999]["id"],"track-1999");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn generated_silent_wav_upload_and_bounded_media_read() {
    let fixture = Fixture::open().await;
    let token = fixture.pair().await;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(16000u32 + 36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes());
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.resize(16044,0);
    let upload = fixture.client.post(fixture.url("/api/queue/upload?name=synthetic.wav"))
        .header("x-vrcast-token",&token).body(wav.clone()).send().await.unwrap();
    assert_eq!(upload.status(),201);
    let response: Value = upload.json().await.unwrap();
    let row = &response["added"][0];
    assert!(row.get("sourceUrl").is_none());
    assert_eq!(row["title"],"synthetic.wav");
    let id = string(&row["id"]);
    let path = fixture.url(&format!("/api/local-media/{id}"));
    let preview = fixture.client.get(&path).header("x-vrcast-token",&token).header("Range","bytes=0-43")
        .send().await.unwrap();
    assert_eq!(preview.status(),206);
    assert_eq!(preview.bytes().await.unwrap().as_ref(), &wav[..44]);
    assert_eq!(fixture.client.get(&path).header("Range","bytes=0-43").send().await.unwrap().status(),401);
    let delete = fixture.client.delete(fixture.url(&format!("/api/queue/{id}"))).header("x-vrcast-token",&token)
        .send().await.unwrap();
    assert_eq!(delete.status(),200);
    assert!(fixture.mock.library.queue().is_empty());
}
