//! End-to-end phone remote on an explicitly selected offline hosted guest.
//! The HTTP router, disk library, media engine and controller are production
//! code. No mock source or connection leaves the VM's loopback interface.
use super::{Phone, string};
use crate::service::Service;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{Value, json};
use std::{env, fs, net::SocketAddr, path::Path, time::Duration};
use tokio::{net::TcpListener, time::{Instant, sleep, timeout}};

struct Browser {
    client: Client,
    origin: String,
    token: String,
}

impl Browser {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, format!("{}{path}", self.origin))
            .header("origin", &self.origin).header("x-vrcast-token", &self.token)
    }

    async fn api(&self, verb: &str, path: &str, body: Value, status: u16) -> Result<Value> {
        let request = self.request(Method::from_bytes(verb.as_bytes())?, path);
        let request = if body.is_null() { request } else { request.json(&body) };
        let response = request.send().await?;
        ensure!(response.status() == status, "{verb} {path}: expected {status}, got {}", response.status());
        let reply = response.json::<Value>().await?;
        let text = reply.to_string();
        ensure!(!["sourceUrl", "publishKey", "accessPin", "pairedPhones", "file://"]
            .iter().any(|key| text.contains(key)), "unexpected desktop data in phone response");
        Ok(reply)
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.api("POST", path, body, 200).await
    }

    async fn wait(&self, what: &str, predicate: impl Fn(&Value) -> bool) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            let status = self.api("GET", "/api/status", Value::Null, 200).await?;
            if predicate(&status) { return Ok(status); }
            sleep(Duration::from_millis(100)).await;
        }
        bail!("timed out waiting for {what}")
    }

    async fn upload(&self, name: &str, body: Bytes) -> Result<String> {
        let path = format!("/api/queue/upload?name={name}");
        let response = self.request(Method::POST, &path).body(body).send().await?;
        ensure!(response.status() == 201, "phone upload HTTP {}", response.status());
        let reply = response.json::<Value>().await?;
        let item = &reply["added"][0];
        ensure!(item["title"] == name && !reply.to_string().contains("sourceUrl"));
        Ok(item["id"].as_str().context("upload id")?.to_owned())
    }
}

async fn clip(dir: &Path) -> Result<Bytes> {
    let path = dir.join("synthetic.mp4");
    let result = tokio::process::Command::new("ffmpeg").kill_on_drop(true).args([
        "-nostdin","-v","error","-f","lavfi","-i","testsrc2=size=320x180:rate=30",
        "-f","lavfi","-i","sine=frequency=427:sample_rate=48000","-t","24",
        "-c:v","libx264","-preset","ultrafast","-threads","1","-g","15","-c:a","aac","-ac","2"
    ]).arg(&path).output().await?;
    ensure!(result.status.success(), "guest could not encode synthetic test signal");
    Ok(Bytes::from(fs::read(path)?))
}

async fn exercise(phone: &Phone, service: &Service, mut browser: Browser, clip: Bytes) -> Result<()> {
    for path in ["/api/status","/api/pair/pin","/api/start/queue","/m/"] {
        let url = format!("http://127.0.0.1:{}{path}", service.origin_port());
        ensure!(browser.client.get(url).send().await?.status() == 404, "public origin unexpectedly serves {path}");
    }
    ensure!(browser.request(Method::GET,"/api/status").send().await?.status() == 401);
    let pin = phone.request("GET", "/api/pair/pin", json!({})).await?;
    let paired = browser.post("/api/pair", json!({"code":pin["pin"],"kind":"web","name":"Guest"})).await?;
    browser.token = paired["token"].as_str().context("missing guest pairing")?.to_owned();
    ensure!(browser.token.len() == 32);
    ensure!(browser.api("GET","/api/pair/check",Value::Null,200).await?["paired"] == true);
    for path in ["/api/servers/attach","/api/pair/clear","/api/update/apply","/api/shutdown"] {
        ensure!(browser.request(Method::POST,path).json(&json!({})).send().await?.status() == 403);
    }
    let initial = browser.wait("local delivery", |s| s["linkReady"] == true).await?;
    let link = format!("http://127.0.0.1:{}/stream/live.m3u8", service.port());
    ensure!(initial["playbackUrl"] == link, "local-only RTSP was offered to a phone");
    let original = initial["collections"]["active"].as_str().context("original collection")?;
    let cfg = browser.post("/api/config", json!({
        "quality":"480p","mediaQuality":"480p","fps":30,"mediaFps":30,
        "videoBitrate":1500,"applyLive":true,"lanAccess":false
    })).await?;
    ensure!(cfg["config"]["videoBitrate"] == 1500 && service.library().config()["lanAccess"] == true);
    let created = browser.api("POST","/api/collections",json!({"name":"Synthetic"}),201).await?;
    let active = created["active"].as_str().context("created collection")?;
    ensure!(active != original);
    let collection = format!("/api/collections/{active}");
    browser.api("PATCH",&collection,json!({"name":"Guest list"}),200).await?;
    let a = browser.upload("first.mp4", clip.clone()).await?;
    let b = browser.upload("second.mp4", clip.clone()).await?;
    ensure!(a != b);
    let preview = browser.request(Method::GET, &format!("/api/local-media/{a}"))
        .header("range","bytes=0-63").send().await?;
    ensure!(preview.status() == 206 && preview.bytes().await?.as_ref() == &clip[..64]);
    let reordered = browser.post("/api/queue/move", json!({"id":b,"to":0})).await?;
    ensure!(reordered["queue"][0]["id"] == b && reordered["queue"][1]["id"] == a);
    let lists = browser.api("GET","/api/collections",Value::Null,200).await?;
    let row = lists["collections"].as_array().context("list")?.iter()
        .find(|v| v["id"] == active).context("active list")?;
    ensure!(row["count"] == 2 && row["name"] == "Guest list" && row["durationSec"].is_number());
    let copy = browser.post(&format!("{collection}/duplicate"),json!({})).await?;
    let duplicate = copy["collections"].as_array().context("copied list")?.iter()
        .find(|v| v["id"] != original && v["id"] != active && v["count"] == 2)
        .context("missing copied queue")?;
    let other = format!("/api/collections/{}", string(&duplicate["id"]));
    browser.post(&format!("{other}/clear"),json!({})).await?;
    browser.api("DELETE",&other,Value::Null,200).await?;
    browser.post(&format!("/api/collections/{original}/activate"),json!({})).await?;
    browser.post(&format!("{collection}/activate"),json!({})).await?;
    let queue = browser.wait("restored queue",|s| s["queue"][0]["id"] == b && s["linkReady"] == true).await?;
    ensure!(queue["queue"][1]["id"] == a);
    browser.post("/api/start/queue",json!({"id":b})).await?;
    browser.wait("video", |s| s["currentId"] == b && s["progress"]["elapsed"].as_f64().unwrap_or_default() > 0.25).await?;
    let stream = browser.client.get(&link).send().await?;
    ensure!(stream.status() == 200 && stream.text().await?.contains("#EXTM3U"));
    let verified = service.request("POST","/api/link/check",json!({})).await?;
    ensure!(verified["scope"] == "local" && verified["ok"] == true, "local stream verification");
    let playback = "/api/playback";
    browser.post(playback, json!({"action":"pause"})).await?;
    browser.wait("pause",|s| s["playback"]["paused"] == true).await?;
    browser.post(playback, json!({"action":"toggle"})).await?;
    browser.wait("resume",|s| s["playback"]["paused"] == false && s["running"] == true).await?;
    browser.post(playback, json!({"action":"seek","position":6.0})).await?;
    browser.wait("seek",|s| s["progress"]["elapsed"].as_f64().unwrap_or_default() >= 5.5).await?;
    browser.post(playback, json!({"action":"loop","mode":"all"})).await?;
    browser.post(playback, json!({"action":"speed","speed":1.25})).await?;
    browser.post(playback, json!({"action":"volume","volume":3.25})).await?;
    browser.wait("changed settings", |s| s["config"]["mediaVolume"] == 3.25
        && s["config"]["playbackSpeed"] == 1.25 && s["config"]["loopMode"] == "all").await?;
    browser.post("/api/skip",json!({})).await?;
    browser.wait("skip", |s| s["currentId"] == a).await?;
    browser.post(playback, json!({"action":"previous"})).await?;
    browser.wait("previous", |s| s["currentId"] == b).await?;
    browser.post(playback, json!({"action":"jump","id":a})).await?;
    browser.wait("jump", |s| s["currentId"] == a && s["running"] == true).await?;
    browser.api("POST",playback,json!({"action":"jump","id":"removed"}),400).await?;
    let live = browser.api("GET","/api/status",Value::Null,200).await?;
    ensure!(live["currentId"] == a && live["running"] == true && live["playbackUrl"] == link);
    browser.post("/api/stop",json!({})).await?;
    browser.wait("stop",|s| s["running"] == false).await?;
    browser.api("DELETE",&format!("/api/queue/{a}"),Value::Null,200).await?;
    let clear = browser.api("DELETE","/api/queue",Value::Null,200).await?;
    ensure!(clear["queue"] == json!([]));
    browser.api("DELETE",&collection,Value::Null,200).await?;
    browser.post("/api/pair/forget",json!({})).await?;
    ensure!(browser.request(Method::GET,"/api/status").send().await?.status() == 401);
    println!("PHONE offline=true uploads=2 collections=ok queue=ok hls=ok controls=ok volume=3.25 revoked=true");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires offline hosted Linux with FFmpeg and MediaMTX"]
async fn paired_http_playback_pipeline() -> Result<()> {
    for (name, value) in [("GITHUB_ACTIONS","true"),("RUNNER_ENVIRONMENT","github-hosted"),
        ("VRCAST_OFFLINE","1"),("VRCAST_NO_TOOL_DOWNLOAD","1")] {
        ensure!(env::var(name).as_deref() == Ok(value), "missing isolated guest permission {name}");
    }
    let dir = tempfile::tempdir()?;
    let signal = clip(dir.path()).await?;
    let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    fs::write(dir.path().join("config.json"),serde_json::to_vec(&json!({
        "port":port,"outputMode":"local","deliveryAuto":false,"lanAccess":true,"directAccess":false,
        "quality":"480p","mediaQuality":"480p","fps":30,"mediaFps":30,"videoBitrate":1500,
        "encoderMode":"cpu","audioMode":"none"
    }))?)?;
    let client = Client::builder().no_proxy().timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none()).build()?;
    let service = Service::open(dir.path().to_owned(),dir.path().join("tools")).await?;
    // The guest's normal offline service intentionally has no LAN listener.
    // Bind its exact phone router to a second isolated loopback port.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let phone = Phone::new(service.library().clone(),addr.port());
    let router = phone.protect(service.engine().routes().merge(phone.routes(service.clone())));
    let task = tokio::spawn(async move {
        axum::serve(listener,router.into_make_service_with_connect_info::<SocketAddr>()).await
    });
    let browser = Browser { client, origin:format!("http://{addr}"), token:String::new() };
    let result = timeout(Duration::from_secs(100), exercise(&phone, &service, browser, signal)).await;
    phone.disconnect();
    task.abort();
    let _ = task.await;
    service.shutdown().await;
    result.context("phone test deadline")?
}
