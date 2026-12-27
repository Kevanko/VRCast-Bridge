//! Synthetic profiles only. No browser, user profile or external services.

use super::*;
use std::fs;
use tempfile::TempDir;

fn fixture() -> TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
#[ignore = "Isolated GitHub-hosted large-library measurements only"]
fn profile_library_read_costs() -> Result<()> {
    super::read_costs::run()
}

#[test]
fn display_summary_omits_only_per_item_ready_ids_and_does_not_change_public_cache_status() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1),row(2),row(3)]));
    let lib = open(&dir);
    let snap = lib.snapshot();
    let mut disk = cache::Disk::default();
    disk.ready = snap.keys.iter().filter_map(|row| row.1.clone()).collect();
    let transfer = snap.keys[1].1.as_deref().unwrap();
    {
        let mut state = lib.0.cache.lock().unwrap();
        state.set_disk(disk);
        state.begin(transfer, "id-2".into());
    }
    let mut expected = lib.status_summary();
    assert_eq!(expected["cache"]["readyIds"], json!(["id-1","id-3"]));
    assert_eq!(expected["cache"]["downloading"], json!(["id-2"]));
    assert_eq!(expected["cache"]["ready"], 2);
    expected["cache"].as_object_mut().unwrap().remove("readyIds");
    for _ in 0..10 { assert_eq!(lib.display_summary(), expected); }
    assert_eq!(lib.status()["cache"]["readyIds"], json!(["id-1","id-3"]));
}

#[test]
fn opening_a_large_collection_view_takes_no_writer_and_reuses_all_rows() {
    use futures_util::FutureExt;
    let dir = fixture();
    profile(&dir, "queue.json", Value::Array((0..1000).map(row).collect()));
    let lib = open(&dir);
    let snap = lib.snapshot();
    let catalog = lib.collections_view();
    let locked = lib.0.store.lock().unwrap();
    assert_eq!(catalog.as_ref(), &locked.lists.view(true));
    assert_eq!(catalog["collections"][0]["count"], 1000);
    assert_eq!(catalog["collections"][0]["durationSec"], 60000);
    for _ in 0..64 {
        assert!(Arc::ptr_eq(&catalog, &lib.collections_view()));
        assert!(Arc::ptr_eq(&snap.queue, &lib.queue()));
        assert!(Arc::ptr_eq(&snap, &lib.snapshot()));
        let response = lib.request("GET", "/api/collections", Value::Null).now_or_never()
            .expect("A catalog read must be ready on the first poll without a profile writer").unwrap();
        assert_eq!(&response, catalog.as_ref());
        assert!(response.get("queue").is_none());
    }
}

#[tokio::test]
async fn inactive_summary_preserves_unknown_fields_when_an_old_list_is_activated_and_saved() {
    let dir = fixture();
    fs::create_dir(dir.path().join("collections")).unwrap();
    let first = storage::id();
    let other = storage::id();
    profile(&dir, "collections/index.json", json!({"active":first,"order":[first,other]}));
    profile(&dir, &format!("collections/{first}.json"), json!({"id":first,"name":"First","items":[]}));
    let saved = json!({
        "id":other,"name":"Other","future":{"display":"keep"},"loopMode":"one",
        "updatedAt":"2026-01-15T12:11:35.000Z",
        "items":[
            {"sourceUrl":"   ","duration":700,"thumbnail":"https://example.invalid/ignore.png"},
            {"id":"a","sourceUrl":"https://example.invalid/one.mp4","direct":true,
             "duration":"5.4","thumbnail":"/thumbs/gone.png","extension":{"profile":"keep"}},
            {"id":"b","sourceUrl":"https://example.invalid/two.mp4","direct":true,
             "duration":4.3,"thumbnail":"https://example.invalid/valid.webp","audioTracks":[{"lang":"eng"}]}
        ]
    });
    let path = dir.path().join(format!("collections/{other}.json"));
    let mut bytes = vec![0xef,0xbb,0xbf];
    bytes.extend(serde_json::to_vec_pretty(&saved).unwrap());
    fs::write(&path, &bytes).unwrap();
    let lib = open(&dir);
    let catalog = lib.collections_view();
    assert_eq!(catalog["collections"][1], json!({
        "id":other,"name":"Other","count":2,"durationSec":10,
        "cover":"https://example.invalid/valid.webp","updatedAt":"2026-01-15T12:11:35.000Z"
    }));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    call(&lib, "POST", &format!("/api/collections/{other}/activate"), Value::Null).await;
    assert_eq!(lib.config()["loopMode"], "one");
    assert_eq!(lib.queue().len(), 2);
    assert_eq!(lib.queue()[1]["audioTracks"][0]["lang"], "eng");
    assert!(lib.queue()[0].get("extension").is_none());
    call(&lib, "POST", "/api/queue/move", json!({"id":"a","to":1})).await;
    let written = disk_value(&path);
    assert_eq!(written["future"], saved["future"]);
    assert_eq!(written["items"][1]["extension"], saved["items"][1]["extension"]);
}

#[tokio::test]
async fn catalog_is_shared_for_settings_but_refreshes_after_a_real_collection_edit() {
    let dir = fixture();
    let lib = open(&dir);
    let old = lib.collections_view();
    let rows = lib.queue();
    let id = old["active"].as_str().unwrap();
    lib.configure(json!({"uiScale":1.1})).await.unwrap();
    assert!(Arc::ptr_eq(&old, &lib.collections_view()));
    let result = call(&lib, "PATCH", &format!("/api/collections/{id}"), json!({"name":"New title"})).await;
    let updated = lib.collections_view();
    assert!(!Arc::ptr_eq(&old, &updated));
    assert_eq!(updated.as_ref(), &result);
    assert_eq!(updated["collections"][0]["name"], "New title");
    assert_ne!(old["collections"][0]["name"], "New title");
    assert!(Arc::ptr_eq(&rows, &lib.queue()));
}

#[test]
fn repeat_and_title_edits_keep_raw_rows_and_external_fields_without_rebuilding_playback() {
    let dir = fixture();
    let lists = dir.path().join("collections");
    fs::create_dir(&lists).unwrap();
    let id = storage::id();
    profile(&dir, "collections/index.json", json!({"active":id,"order":[id]}));
    profile(&dir, "config.json", json!({"loopMode":"once"}));
    let path = lists.join(format!("{id}.json"));
    profile(&dir, &format!("collections/{id}.json"), json!({
        "id":id,"name":"Original","loopMode":"once","items":[row(7)]
    }));
    let app = open(&dir);
    let queue = app.queue();
    let keys = app.snapshot().keys.clone();
    let revision = app.playlist_revision();
    let items = r#"[  {"id":"id-7", "title":"Ролик 7", "direct":true,
        "duration":60.00, "sourceUrl":"https://example.invalid/7.mp4",
        "extra":{"note":"private-row", "sequence":[1,  2]}} ]"#;
    let edited = format!("\u{feff}{{\"id\":\"{id}\",\"name\":\"Original\",\"loopMode\":\"once\",\
        \"future\":{{\"keep\":true}},\"items\":{items}}}");
    fs::write(&path, edited.as_bytes()).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        app.configure(json!({"loopMode":"one"})).await.unwrap();
        assert_ne!(app.playlist_revision(), revision);
        assert!(fs::read_to_string(&path).unwrap().contains(items));
        call(&app, "PATCH", &format!("/api/collections/{id}"), json!({"name":"Renamed"})).await;
    });
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(items));
    let saved = disk_value(&path);
    assert_eq!(saved["name"], "Renamed");
    assert_eq!(saved["loopMode"], "one");
    assert_eq!(saved["future"]["keep"], true);
    assert!(Arc::ptr_eq(&queue, &app.queue()));
    assert!(Arc::ptr_eq(&keys, &app.snapshot().keys));
    assert!(!app.status().to_string().contains("private-row"));
    let backup = dir.path().join(format!("recovery/0.62.x/collections/{id}.json"));
    assert_eq!(fs::read(backup).unwrap(), edited.as_bytes());
    drop(app);
    let reopened = open(&dir);
    assert_eq!(reopened.config()["loopMode"], "one");
    assert_eq!(reopened.collections_view()["collections"][0]["name"], "Renamed");
    assert_eq!(reopened.queue()[0]["id"], "id-7");
}

#[tokio::test]
async fn repeat_edits_roll_back_config_on_io_error_and_restore_a_damaged_active_list() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1),row(2)]));
    profile(&dir, "config.json", json!({"loopMode":"once"}));
    let app = open(&dir);
    let current = app.snapshot();
    let path = dir.path().join(format!("collections/{}.json", current.active()));
    fs::rename(&path, storage::suffixed(&path, ".blocked")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(app.configure(json!({"loopMode":"one"})).await.is_err());
    assert_eq!(app.config()["loopMode"], "once");
    assert_eq!(disk_value(dir.path().join("config.json"))["loopMode"], "once");
    assert!(Arc::ptr_eq(&current.queue, &app.queue()));
    assert!(!storage::suffixed(&path, ".bad").exists());
    fs::remove_dir(&path).unwrap();
    fs::write(&path, b"{").unwrap();
    app.configure(json!({"loopMode":"one"})).await.unwrap();
    let saved = disk_value(&path);
    assert_eq!(saved["loopMode"], "one");
    assert_eq!(saved["items"].as_array().unwrap().len(), 2);
    assert_eq!(saved["items"][1]["id"], "id-2");
    assert_eq!(fs::read(storage::suffixed(&path, ".bad")).unwrap(), b"{");
}

#[tokio::test]
async fn service_transport_defers_status_only_and_public_requests_keep_the_original_schema() {
    let dir = fixture();
    let lib = open(&dir);
    let catalog = lib.request_for_service("GET", "/api/collections", Value::Null).await.unwrap();
    assert_eq!(catalog, lib.request("GET", "/api/collections", Value::Null).await.unwrap());
    let added = lib.request_for_service("POST", "/api/queue/import", json!([row(1),row(2)])).await.unwrap();
    assert_eq!(added, json!({"added":2,"status":null}));
    let moving = lib.queue()[1]["id"].clone();
    let moved = lib.request_for_service("POST", "/api/queue/move", json!({"id":moving,"to":0})).await.unwrap();
    assert_eq!(moved, json!({"queue":null,"config":null}));
    assert_eq!(lib.queue()[0]["id"], moving);
    let full = lib.request("POST", "/api/queue/move", json!({"id":moving,"to":1})).await.unwrap();
    assert_eq!(full["queue"][1]["id"], moving);
    assert!(full["config"].is_object());
    let create = lib.request_for_service("POST", "/api/collections", json!({"name":"Fixture"})).await.unwrap();
    assert_eq!(create.get("status"), Some(&Value::Null));
    assert_eq!(create["collections"].as_array().unwrap().len(), 2);
    let path = format!("/api/collections/{}/activate", catalog["active"].as_str().unwrap());
    let activated = lib.request("POST", &path, Value::Null).await.unwrap();
    assert_eq!(activated["status"]["queue"].as_array().unwrap().len(), 2);
    let public = lib.request("POST", "/api/queue/import", json!([row(3)])).await.unwrap();
    assert_eq!(public["added"], 1);
    assert_eq!(public["status"]["queue"].as_array().unwrap().len(), 3);
    assert_eq!(lib.added(json!([row(3)]), Reply::Service), json!({"added":[row(3)],"status":null}));
    assert!(lib.upload_for_service("ignored.txt", None, tokio::io::empty()).await.is_err());
    let deleted = lib.request_for_service("DELETE", "/api/queue", Value::Null).await.unwrap();
    assert_eq!(deleted, json!({"queue":null,"config":null}));
    assert!(lib.queue().is_empty());
}

#[tokio::test]
async fn shutdown_cancels_waiting_upload_and_releases_the_partial_file_with_multiple_owners() {
    struct Waiting(Option<tokio::sync::oneshot::Sender<()>>);
    impl AsyncRead for Waiting {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if let Some(ready) = self.0.take() { let _ = ready.send(()); }
            std::task::Poll::Pending
        }
    }
    let dir = fixture();
    let lib = open(&dir);
    let held = lib.clone();
    let (ready, waiting) = tokio::sync::oneshot::channel();
    let mut upload = Box::pin(held.upload("synthetic.mp4", None, Waiting(Some(ready))));
    tokio::select! {
        result = &mut upload => panic!("Upload completed before receiving any bytes: {result:?}"),
        result = waiting => result.unwrap(),
    }
    assert!(lib.0.upload.try_lock().is_err());
    assert_eq!(fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);
    lib.shutdown();
    lib.shutdown();
    assert!(tokio::time::timeout(Duration::from_secs(1), upload).await.unwrap().is_err());
    assert!(lib.0.upload.try_lock().is_ok());
    assert_eq!(fs::read_dir(dir.path().join("uploads")).unwrap().count(), 0);
    assert!(lib.queue().is_empty());
    assert!(held.request("POST", "/api/queue/import", json!([row(1)])).await.is_err());
}

fn open(dir: &TempDir) -> Library {
    Library::open(dir.path().to_owned(), dir.path().join("tools")).unwrap()
}

fn row(index: usize) -> Value {
    json!({
        "id": format!("id-{index}"), "sourceUrl": format!("https://example.invalid/{index}.mp4"),
        "title": format!("Ролик {index}"), "duration": 60, "local": false, "direct": true
    })
}

fn profile(dir: &TempDir, name: &str, data: Value) {
    fs::write(dir.path().join(name), serde_json::to_vec_pretty(&data).unwrap()).unwrap();
}

fn disk_value(file: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

async fn call(lib: &Library, method: &str, path: &str, body: Value) -> Value {
    lib.request(method, path, body).await.unwrap()
}

#[test]
fn legacy_first_paint_matches_the_service_without_repairing_or_migrating_files() {
    let dir = fixture();
    let path = dir.path().join("config.json");
    assert_eq!(legacy_appearance(dir.path()), None);
    for bad in ["{", "[]", "true", r#"{"uiLang":"en""#] {
        fs::write(&path, bad).unwrap();
        assert_eq!(legacy_appearance(dir.path()), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
    }
    let large = format!(r#"{{"unknown":"{}","theme":"matrix"}}"#, "x".repeat(256 * 1024));
    fs::write(&path, large).unwrap();
    assert_eq!(legacy_appearance(dir.path()), None);
    let original = format!("\u{feff} {}", json!({
        "theme":"projector", "uiLang":"en", "uiFont":"mono", "uiScale":"1.2",
        "pairedPhones":[{"hash":"synthetic"}], "accessPin":"0014", "extra":{"theme":"night"}
    }));
    fs::write(&path, &original).unwrap();
    let prefs = legacy_appearance(dir.path()).unwrap();
    assert_eq!(prefs.theme, "projector");
    assert_eq!(prefs.lang, "en");
    assert_eq!(prefs.font, "mono");
    assert_eq!(prefs.scale, 1.2_f32);
    assert!(!dir.path().join("recovery").exists());
    let config = &open(&dir).status_summary()["config"];
    assert_eq!(config["theme"], prefs.theme);
    assert_eq!(config["uiLang"], prefs.lang);
    assert_eq!(config["uiFont"], prefs.font);
    assert_eq!(config["uiScale"].as_f64().unwrap() as f32, prefs.scale);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn legacy_launcher_geometry_is_read_only_and_bounded() {
    let dir = fixture();
    let file = dir.path().join("window.txt");
    assert_eq!(legacy_window(dir.path()), None);
    for (saved, expected) in [
        ("-1832,56,1180,760,1", ([-1832., 56., 1180., 760.], true)),
        ("\u{feff} 37, -980, 980, 640, 0\r\n", ([37., -980., 980., 640.], false)),
    ] {
        fs::write(&file, saved).unwrap();
        assert_eq!(legacy_window(dir.path()), Some(expected));
        assert_eq!(fs::read_to_string(&file).unwrap(), saved);
    }
    for saved in ["", "0,0,1180,760", "NaN,0,1180,760,0", "0,0,979,640,0",
        "0,0,980,639,0", "0,0,32769,640,1", "0,0,980,640,2", "0,0,980,640,0,1",
        "2147483647,0,980,640,0"]
    {
        fs::write(&file, saved).unwrap();
        assert_eq!(legacy_window(dir.path()), None);
    }
    fs::write(&file, format!("{}0,0,980,640,0", " ".repeat(128))).unwrap();
    assert_eq!(legacy_window(dir.path()), None);
    #[cfg(unix)] {
        let alias = dir.path().join("alias");
        fs::create_dir(&alias).unwrap();
        fs::write(&file, "0,0,1180,760,0").unwrap();
        std::os::unix::fs::symlink(&file, alias.join("window.txt")).unwrap();
        assert_eq!(legacy_window(&alias), None);
    }
}

#[tokio::test]
async fn appearance_and_legacy_pin_survive_real_gpui_button_values() {
    let dir = fixture();
    profile(&dir, "config.json", json!({
        "uiLang":"en", "uiScale":"0.9", "uiFont":"rubik", "theme":"night", "accessPin":4321
    }));
    let app = open(&dir);
    assert_eq!(app.status_summary()["config"]["uiScale"], 0.9);
    assert_eq!(app.status_summary()["config"]["theme"], "night");
    assert_eq!(app.config()["accessPin"], "4321");
    assert_eq!(app.status_summary()["config"]["accessPinSet"], true);
    assert_eq!(disk_value(dir.path().join("config.json"))["accessPin"], 4321);
    for n in [1.1_f64, 1.2, 0.9, 1.] {
        app.configure(json!({"uiScale":n as f32})).await.unwrap();
        assert_eq!(app.status_summary()["config"]["uiScale"].as_f64(), Some(n));
        assert_eq!(disk_value(dir.path().join("config.json"))["uiScale"].as_f64(), Some(n));
    }
    app.configure(json!({"uiScale":1.101,"accessPin":"0014"})).await.unwrap();
    assert_eq!(app.config()["uiScale"], 1);
    drop(app);
    let reopened = open(&dir);
    assert_eq!(reopened.config()["accessPin"], "0014");
    assert_eq!(reopened.status_summary()["config"]["uiFont"], "rubik");
    assert_eq!(reopened.status_summary()["config"]["uiLang"], "en");
    assert!(reopened.status_summary()["config"].get("accessPin").is_none());
}

#[test]
fn unsupported_appearance_uses_visible_defaults_without_changing_original_data() {
    let dir = fixture();
    let saved = json!({
        "uiLang":"future", "uiScale":-1, "uiFont":"future", "theme":"future",
        "accessPin":"not-a-pin", "pairedPhones":[{"hash":"synthetic"}]
    });
    profile(&dir, "config.json", saved.clone());
    let app = open(&dir);
    let view = &app.status_summary()["config"];
    assert_eq!(view["theme"], "midnight");
    assert_eq!(view["uiLang"], "auto");
    assert_eq!(view["uiFont"], "");
    assert_eq!(view["uiScale"], 1);
    assert_eq!(view["accessPinSet"], false);
    assert!(view.get("accessPin").is_none() && view["pairedPhones"][0].get("hash").is_none());
    assert_eq!(app.config()["theme"], "future");
    assert_eq!(disk_value(dir.path().join("config.json")), saved);
}

#[tokio::test]
async fn complete_legacy_temp_files_recover_once_with_order_and_original_bytes() {
    let dir = fixture();
    let folder = dir.path().join("collections");
    fs::create_dir(&folder).unwrap();
    let one = storage::id();
    let two = storage::id();
    let stale = storage::id();
    profile(&dir, "config.json.tmp", json!({
        "servers":[],"outputMode":"local","quality":"1080p","loopMode":"all","theme":"midnight","future":42
    }));
    profile(&dir, "collections/index.json.tmp", json!({"active":two, "order":[one,two], "future":43}));
    profile(&dir, &format!("collections/{one}.json"), json!({"id":one,"name":"First","items":[row(1)]}));
    profile(&dir, &format!("collections/{one}.json.tmp"), json!({"id":one,"name":"Stale","items":[row(8)]}));
    profile(&dir, &format!("collections/{stale}.json.tmp"), json!({"id":stale,"name":"Deleted","items":[]}));
    let second = folder.join(format!("{two}.json"));
    let pending = storage::suffixed(&second, ".tmp");
    let mut bytes = vec![0xef,0xbb,0xbf];
    bytes.extend(serde_json::to_vec(&json!({"id":two,"name":"Second","items":[row(2)],"future":44})).unwrap());
    fs::write(&pending, &bytes).unwrap();
    let lib = open(&dir);
    assert_eq!(lib.config()["quality"], "1080p");
    assert_eq!(lib.config()["loopMode"], "all");
    assert_eq!(lib.config()["future"], 42);
    assert_eq!(lib.queue()[0]["id"], "id-2");
    assert_eq!(fs::read(&second).unwrap(), bytes);
    assert!(!pending.exists());
    assert_eq!(disk_value(folder.join("index.json")), json!({"active":two, "order":[one,two], "future":43}));
    assert_eq!(disk_value(folder.join(format!("{one}.json")))["name"], "First");
    assert!(folder.join(format!("{one}.json.tmp")).is_file());
    assert!(folder.join(format!("{stale}.json.tmp")).is_file());
    assert!(!folder.join(format!("{stale}.json")).exists());
    drop(lib);
    let reopened = open(&dir);
    assert_eq!(reopened.queue().len(), 1);
    assert_eq!(reopened.queue()[0]["id"], "id-2");
}

#[tokio::test]
async fn interrupted_legacy_temp_files_never_replace_a_valid_document_or_an_undo() {
    let dir = fixture();
    let folder = dir.path().join("collections");
    fs::create_dir(&folder).unwrap();
    let active = storage::id();
    let broken = storage::id();
    let wrong = storage::id();
    let missing = storage::id();
    profile(&dir, "config.json", json!({"theme":"original"}));
    profile(&dir, "config.json.tmp", json!({"servers":[],"outputMode":"local","quality":"480p","loopMode":"once","theme":"old"}));
    profile(&dir, "collections/index.json", json!({"active":active, "order":[active,broken,wrong,missing]}));
    profile(&dir, &format!("collections/{active}.json.removed"), json!({"id":active,"name":"Undo","items":[row(1)]}));
    profile(&dir, &format!("collections/{active}.json.tmp"), json!({"id":active,"name":"Stale","items":[row(2)]}));
    fs::write(folder.join(format!("{broken}.json.tmp")), b"{").unwrap();
    profile(&dir, &format!("collections/{wrong}.json.tmp"), json!({"id":active,"name":"Wrong","items":[row(3)]}));
    profile(&dir, &format!("collections/{missing}.json.tmp"), json!({"id":missing,"name":"Partial","items":[{}]}));
    let lib = open(&dir);
    assert_eq!(lib.config()["theme"], "original");
    assert_eq!(lib.queue()[0]["id"], "id-1");
    assert_eq!(disk_value(folder.join("index.json"))["order"], json!([active]));
    for id in [&broken, &wrong, &missing] {
        assert!(folder.join(format!("{id}.json.tmp")).is_file());
        assert!(!folder.join(format!("{id}.json")).exists());
    }
}

#[tokio::test]
async fn recover_first_orphaned_list_and_quarantine_invalid_committed_json_before_promotion() {
    let dir = fixture();
    let folder = dir.path().join("collections");
    fs::create_dir(&folder).unwrap();
    let id = storage::id();
    let path = folder.join(format!("{id}.json"));
    let staged = format!("collections/{id}.json.tmp");
    profile(&dir, &staged, json!({"id":id,"name":"First","items":[row(4)]}));
    assert_eq!(open(&dir).queue()[0]["id"], "id-4");
    fs::write(&path, b"{").unwrap();
    profile(&dir, &staged, json!({"id":id,"name":"Recovered","items":[row(5)]}));
    assert_eq!(open(&dir).queue()[0]["id"], "id-5");
    assert_eq!(fs::read(storage::suffixed(&path, ".bad")).unwrap(), b"{");
}

#[tokio::test]
async fn playlist_revision_keeps_preloaded_media_across_cosmetic_repairs() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1),row(2)]));
    let lib = open(&dir);
    let initial = lib.snapshot();
    let revision = lib.playlist_revision();
    lib.change(|store| store.edit_queue(|items| {
        items[1]["title"] = json!("Edited title");
        items[1]["thumbnail"] = json!("https://example.invalid/fixture.webp");
        items[1]["duration"] = json!(61);
        items[1]["audioTracks"] = json!([{"label":"A"},{"label":"B"}]);
        items[1]["probed"] = json!(true);
        Ok(())
    })).await.unwrap();
    lib.configure(json!({"uiScale":1.1,"tunnelSpeeds":{"cloudflare":2300}})).await.unwrap();
    let updated = lib.snapshot();
    assert!(!Arc::ptr_eq(&initial.queue, &updated.queue));
    assert!(Arc::ptr_eq(&initial.keys, &updated.keys));
    assert!(updated.same_play_order(&initial));
    assert_eq!(lib.playlist_revision(), revision);
    for (field, value) in [
        ("audioTrack",json!(1)), ("subtitle",json!({"kind":"embedded","index":1})),
        ("subStyle",json!("large")), ("foundUrl",json!("https://example.invalid/choice")),
        ("sourceUrl",json!("https://example.invalid/replacement.mp4")),
    ] {
        let before = lib.snapshot();
        lib.change(move |store| store.edit_queue(move |items| {
            items[1][field] = value;
            Ok(())
        })).await.unwrap();
        assert_ne!(before.revisions.playlist, lib.playlist_revision(), "{field}");
        assert!(!lib.snapshot().same_play_order(&before));
    }
    for field in ["missing", "unavailable"] {
        let before = lib.snapshot();
        lib.change(move |store| store.edit_queue(move |items| {
            items[1][field] = json!(true);
            Ok(())
        })).await.unwrap();
        assert_ne!(before.revisions.playlist, lib.playlist_revision());
        assert!(lib.snapshot().same_play_order(&before));
    }
    for patch in [json!({"loopMode":"all"}), json!({"mediaQuality":"1080p"}), json!({"mediaFps":30})] {
        let before = lib.playlist_revision();
        lib.configure(patch.clone()).await.unwrap();
        let revision = lib.playlist_revision();
        assert_ne!(revision, before);
        lib.configure(patch).await.unwrap();
        assert_eq!(lib.playlist_revision(), revision);
    }
}

#[tokio::test]
async fn playlist_revision_detects_collection_changes_even_with_reused_ids_and_empty_queues() {
    let dir = fixture();
    fs::create_dir(dir.path().join("collections")).unwrap();
    let ids = [storage::id(), storage::id(), storage::id(), storage::id()];
    profile(&dir, "collections/index.json", json!({"active":ids[0], "order":ids}));
    for (index, id) in ids.iter().enumerate() {
        let items = if index < 2 { vec![row(7),row(8)] } else { vec![] };
        profile(&dir, &format!("collections/{id}.json"), json!({"id":id,"name":format!("List {index}"),"items":items}));
    }
    let lib = open(&dir);
    let initial = lib.snapshot();
    for index in [1,2,3,0] {
        let before = lib.playlist_revision();
        call(&lib, "POST", &format!("/api/collections/{}/activate", ids[index]), json!({})).await;
        assert_ne!(lib.playlist_revision(), before);
        assert_eq!(lib.queue().len(), if index < 2 {2} else {0});
    }
    assert_eq!(lib.queue(), initial.queue);
    assert!(!initial.same_play_order(&lib.snapshot()));
    let before = lib.playlist_revision();
    lib.change(|s| s.edit_queue(|q| { q.swap(0, 1); Ok(()) })).await.unwrap();
    assert_ne!(lib.playlist_revision(), before);
    let restored = lib.snapshot();
    let removed = lib.change(|s| {
        let mut removed = Value::Null;
        s.edit_queue(|q| { removed = q.remove(1); Ok(()) })?;
        Ok(removed)
    }).await.unwrap();
    let missing = lib.playlist_revision();
    assert_ne!(missing, restored.revisions.playlist);
    lib.change(move |s| s.edit_queue(move |q| { q.push(removed); Ok(()) })).await.unwrap();
    assert_eq!(lib.queue(), restored.queue);
    assert_ne!(lib.playlist_revision(), missing);
    assert!(!restored.same_play_order(&lib.snapshot()));
}

#[test]
fn old_profile_keeps_its_route_and_bitrate_level() {
    let dir = fixture();
    assert_eq!(open(&dir).config()["routeAuto"], true);
    profile(&dir, "config.json", json!({
        "outputMode": "remote", "videoBitrate": 1800, "captureWindowHandle": "112233",
        "accessPin": "1234", "deviceId": "fixture-device", "futureField": "sensitive-extension",
        "servers": [{"name": "local", "publishKey": "synthetic-publish-key"}],
        "pairedPhones": [{"id": "test", "hash": "synthetic-pair-token"}]
    }));
    let app = open(&dir);
    assert_eq!(app.config()["videoBitrate"], 1500);
    assert_eq!(app.config()["routeAuto"], false);
    assert_eq!(app.config()["deliveryAuto"], false);
    assert_eq!(app.config()["futureField"], "sensitive-extension");
    let public = app.status()["config"].clone();
    assert_eq!(public["accessPinSet"], true);
    assert!(public.get("accessPin").is_none());
    assert!(public.get("deviceId").is_none());
    assert!(public.get("futureField").is_none());
    assert!(public["servers"][0].get("publishKey").is_none());
    assert!(public["pairedPhones"][0].get("hash").is_none());
}

#[tokio::test]
async fn repeated_broadcast_events_do_not_restart_background_jobs() {
    let dir = fixture();
    let app = open(&dir);
    let existing = app.0.repair_stop.lock().unwrap().clone();
    let old_download = app.0.warm_stop.lock().unwrap().clone();
    app.set_broadcast_active(true);
    assert!(existing.is_cancelled() && old_download.is_cancelled());
    let next = app.0.warm_stop.lock().unwrap().clone();
    let generation = app.0.warm_generation.load(Ordering::Acquire);
    for _ in 0..10_000 { app.set_broadcast_active(true); }
    assert!(!next.is_cancelled());
    assert_eq!(app.0.warm_generation.load(Ordering::Acquire), generation);
    app.set_broadcast_active(false);
    let repairs = app.0.repair_stop.lock().unwrap().clone();
    for _ in 0..10_000 { app.set_broadcast_active(false); }
    assert!(!repairs.is_cancelled());
    drop(app);
    assert!(repairs.is_cancelled() && next.is_cancelled());
}

#[tokio::test]
async fn partial_settings_do_not_reset_capture_or_accept_bad_values() {
    let dir = fixture();
    let app = open(&dir);
    app.configure(json!({
        "captureMode":"window", "captureWindowHandle":"2-6", "captureAudioDevice":"device1",
        "loopMode":"all", "videoBitrate":6500, "closeToTray": false, "port":5555,
        "uiFont":"mono", "uiScale":1.1, "mediaQuality":"1080p", "mediaVolume":10,
        "outputMode":"tunnel", "remoteBindAddress":"__auto"
    })).await.unwrap();
    let mut changed = app.subscribe();
    app.configure(json!({
        "accessPin":"abc", "mediaVolume":1.3, "fps":12, "port":80, "uiScale":5,
        "closeToTray":"false", "captureMode":"bad", "uiFont":"other", "theme":"midnight"
    })).await.unwrap();
    changed.try_recv().unwrap();
    let config = app.config();
    assert_eq!(config["port"], 5555);
    assert_eq!(config["mediaVolume"], 1.3);
    assert_eq!(config["loopMode"], "all");
    assert_eq!(config["videoBitrate"], 8000);
    assert_eq!(config["captureMode"], "window");
    assert_eq!(config["captureAudioDevice"], "device1");
    assert_eq!(config["captureWindowHandle"], "26");
    assert_eq!(config["closeToTray"], false);
    assert_eq!(config["uiFont"], "mono");
    assert_eq!(config["uiScale"], 1.1);
    assert_eq!(config["mediaQuality"], "1080p");
    assert_eq!(config["theme"], "midnight");
    assert_eq!(config["routeAuto"], true);
    assert_eq!(config["deliveryAuto"], false);
    assert_eq!(config["fps"], 60);
    assert_eq!(config["accessPin"], "");
    assert_eq!(disk_value(dir.path().join("config.json")), config);
    drop(app);
    let restored = open(&dir);
    assert_eq!(restored.config(), config);
}

#[test]
fn names_follow_ui_utf16_limit() {
    assert_eq!(collections::clean_name("   my\t\n         playlist\u{0080}  ").unwrap(), "my playlist");
    assert!(collections::clean_name(&"🎞".repeat(30)).is_ok());
    assert!(collections::clean_name(&"🎞".repeat(31)).is_err());
    assert!(collections::clean_name("\r\n\u{2028}").is_err());
    assert_eq!(config::truncate("a🎞b", 2), "a");
}

#[test]
fn migrate_legacy_queue_and_templates_once() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1), row(2)]));
    profile(&dir, "templates.json", json!([
        {"id":"p1", "name":"Фильмы", "items":[row(5)], "settings":{"loopMode":"one"},
            "createdAt":"2026-01-02T03:04:05.000Z"},
        {"id":"p1","name":"Дубль по id","items":[row(9)]},
        {"id":"p2","name":"Фильмы","items":[row(5)]},
        {"id":"p3","name":"Фильмы","items":[row(6)]},
        {"name":"Пусто","items":[]},
        {"name":"Ещё","items":[null, 1, {"sourceUrl":" "}, row(5)]}
    ]));
    let app = open(&dir);
    let first = app.status();
    assert_eq!(first["queue"].as_array().unwrap().len(), 2);
    let entries = first["collections"]["collections"].as_array().unwrap();
    let names = entries.iter().map(|e| e["name"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(names, ["Основная", "Фильмы", "Фильмы 2", "Ещё"]);
    assert_eq!(first["collections"]["active"], entries[0]["id"]);
    let second = dir.path().join(format!("collections/{}.json", entries[1]["id"].as_str().unwrap()));
    assert_eq!(disk_value(second)["loopMode"], "one");
    assert!(dir.path().join("queue.json.migrated").is_file());
    assert!(dir.path().join("templates.json.migrated").is_file());
    drop(app);
    assert_eq!(open(&dir).status()["collections"], first["collections"]);
}

#[test]
fn migration_after_interrupted_index_commit_preserves_unrelated_files() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1)]));
    profile(&dir, "templates.json", json!([{"name":"Кино", "items":[row(4)]}]));
    let before = open(&dir).status();
    let lists = dir.path().join("collections");
    fs::remove_file(lists.join("index.json")).unwrap();
    for file in ["queue.json", "templates.json"] {
        fs::rename(dir.path().join(format!("{file}.migrated")), dir.path().join(file)).unwrap();
    }
    fs::write(lists.join("other.json"), b"keep").unwrap();
    let after = open(&dir).status();
    assert_eq!(before["collections"], after["collections"]);
    assert_eq!(fs::read(lists.join("other.json")).unwrap(), b"keep");
}

#[test]
fn corrupt_index_and_partial_removal_recover_on_startup() {
    let dir = fixture();
    profile(&dir, "queue.json", json!([row(1)]));
    let before = open(&dir).status();
    let active = before["collections"]["active"].as_str().unwrap();
    let lists = dir.path().join("collections");
    let path = lists.join(format!("{active}.json"));
    fs::rename(&path, storage::suffixed(&path, ".removed")).unwrap();
    assert_eq!(open(&dir).status()["queue"], before["queue"]);
    fs::write(lists.join("index.json"), b"{").unwrap();
    fs::write(lists.join("index.json.bad"), b"earlier").unwrap();
    assert_eq!(open(&dir).status()["queue"], before["queue"]);
    assert_eq!(fs::read(lists.join("index.json.bad")).unwrap(), b"earlier");
    assert!(fs::read_dir(lists).unwrap().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        name.starts_with("index.json.") && name.ends_with(".bad") && name != "index.json.bad"
    }));
}

#[tokio::test]
async fn failed_index_writes_rollback_create_copy_and_delete() {
    let dir = fixture();
    let app = open(&dir);
    let old = app.status()["collections"].clone();
    let active = old["active"].as_str().unwrap();
    let lists = dir.path().join("collections");
    let index = lists.join("index.json");
    fs::rename(&index, lists.join("original-index")).unwrap();
    fs::create_dir(&index).unwrap();
    let route = format!("/api/collections/{active}");
    for (verb, path) in [
        ("POST", "/api/collections".to_owned()), ("POST", format!("{route}/duplicate")),
        ("DELETE", route),
    ] {
        assert!(app.request(verb, &path, json!({"name":"Кино"})).await.is_err());
        assert_eq!(app.status()["collections"], old);
        assert!(lists.join(format!("{active}.json")).is_file());
        assert_eq!(fs::read_dir(&lists).unwrap().count(), 3);
    }
}

#[tokio::test]
async fn ordinary_io_failure_is_not_corruption() {
    let dir = fixture();
    let app = open(&dir);
    let status = app.status();
    let active = status["collections"]["active"].as_str().unwrap();
    let path = dir.path().join(format!("collections/{active}.json"));
    fs::rename(&path, storage::suffixed(&path, ".backup")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(app.request("POST", "/api/queue/import", json!([row(1)])).await.is_err());
    assert!(path.is_dir());
    assert!(!storage::suffixed(&path, ".bad").exists());
    assert_eq!(app.status()["queue"], json!([]));
}

#[tokio::test]
async fn concurrent_imports_merge_and_collection_loops_survive_restart() {
    let dir = fixture();
    let app = open(&dir);
    app.configure(json!({"loopMode":"all"})).await.unwrap();
    let main = app.snapshot().active().to_owned();
    let a = app.clone();
    let b = app.clone();
    let (a, b) = tokio::join!(
        tokio::spawn(async move { a.request("POST", "/api/queue/import", json!([row(1)])).await }),
        tokio::spawn(async move { b.request("POST", "/api/queue/import", json!([row(2)])).await })
    );
    a.unwrap().unwrap();
    b.unwrap().unwrap();
    let queue = app.status()["queue"].clone();
    assert_eq!(queue.as_array().unwrap().len(), 2);
    assert_ne!(queue[0]["id"], queue[1]["id"]);
    let result = call(&app, "POST", "/api/collections", json!({"name":"Кино"})).await;
    let second = result["active"].as_str().unwrap();
    app.configure(json!({"loopMode":"one"})).await.unwrap();
    call(&app, "POST", &format!("/api/collections/{main}/activate"), json!({})).await;
    assert_eq!(app.config()["loopMode"], "all");
    assert_eq!(app.status()["queue"], queue);
    call(&app, "POST", &format!("/api/collections/{second}/activate"), json!({})).await;
    drop(app);
    let restored = open(&dir);
    assert_eq!(restored.config()["loopMode"], "one");
    assert_eq!(restored.snapshot().active(), second);
}

#[tokio::test]
async fn export_import_move_tracks_and_remove_last_collection() {
    let dir = fixture();
    let app = open(&dir);
    let response = call(&app, "POST", "/api/queue/import", json!({"items":[row(1), row(2)]})).await;
    assert_eq!(response["added"], 2);
    let first = response["status"]["queue"][0]["id"].as_str().unwrap();
    assert_ne!(first, "id-1");
    let after = call(&app, "POST", "/api/queue/move", json!({"id":first, "to":8})).await;
    assert_eq!(after["queue"][1]["id"], first);
    let export = call(&app, "GET", "/api/queue/export", Value::Null).await;
    assert_eq!(export["kind"], "queue");
    assert_eq!(export["version"], 1);
    assert!(export["items"][0].get("id").is_none());
    assert_eq!(export["items"][0]["title"], "Ролик 2");
    let id = app.snapshot().active().to_owned();
    let info = call(&app, "POST", &format!("/api/collections/{id}/duplicate"), Value::Null).await;
    assert_eq!(info["active"], id);
    assert_eq!(info["collections"][1]["name"], "Основная копия");
    let other = info["collections"][1]["id"].as_str().unwrap();
    call(&app, "POST", &format!("/api/collections/{other}/clear"), Value::Null).await;
    assert_eq!(app.snapshot().queue.len(), 2);
    call(&app, "DELETE", &format!("/api/collections/{other}"), Value::Null).await;
    let last = call(&app, "DELETE", &format!("/api/collections/{id}"), Value::Null).await;
    assert_ne!(last["active"], id);
    assert_eq!(last["collections"][0]["name"], "Основная");
    assert!(app.snapshot().queue.is_empty());
}

#[test]
fn local_file_uris_round_trip_only_for_explicit_local_sources() {
    let dir = fixture();
    let file = dir.path().join("Клип #1 с 100% звука.mp4");
    fs::write(&file, b"synthetic").unwrap();
    let uri = url::Url::from_file_path(&file).unwrap().to_string();
    assert_eq!(queue::local_path(&uri), Some(file.clone()));
    assert!(queue::web_url(&uri).is_none());
    assert!(queue::normalize(&json!({"sourceUrl":uri}), true).is_none());
    let local = queue::normalize(&json!({"sourceUrl":uri,"local":true}), true).unwrap();
    assert_eq!(local["sourceUrl"], json!(file));
    assert_eq!(local["missing"], false);
    assert_eq!(local["title"], "Клип #1 с 100% звука.mp4");
    for bad in ["https://example.invalid/path.mp4", "file:///tmp/test.mp4?query", "file:///tmp/test.mp4#part",
        "file:///tmp/test%00.mp4", "data:text/plain,unexpected", "ftp://example.invalid/clip.mp4"]
    {
        assert!(queue::local_path(bad).is_none());
    }
    for bad in [r"http:\drive\movie.mp4", "https:///movie.mp4", "http:movie.mp4", "//example.invalid/movie.mp4"] {
        assert!(queue::web_url(bad).is_none());
    }
    #[cfg(windows)] {
        assert!(queue::local_path(r"\\.\pipe\sample.mp4").is_none());
        assert!(queue::local_path(r"C:\media\video:extra.mp4").is_none());
    }
}

#[test]
fn network_disks_are_identified_without_connecting_to_a_real_share() {
    for remote in [r"\Device\Mup\host\share", r"\device\lanmanredirector\;x:fixture",
        r"\Device\WebDavRedirector\host", r"\Device\RdpDr\share", r"\??\UNC\host\share"]
    {
        assert!(storage::mapped_share(remote));
    }
    for local in [r"\Device\HarddiskVolume12",r"\Device\CdRom0", r"\Device\Muppet"] {
        assert!(!storage::mapped_share(local));
    }
    assert!(media::unreachable_disk(&anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut))
        .context("missing drive")));
    assert!(!media::unreachable_disk(&anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::NotFound))));
    #[cfg(windows)] {
        let a = Path::new(r"\\fixture.invalid\share\one.mp4");
        let b = Path::new(r"\\fixture.invalid\share\folder\two.mp4");
        let c = Path::new(r"\\fixture.invalid\elsewhere\three.mp4");
        assert!(storage::network_path(a) && storage::network_path(b));
        assert!(storage::network_path(Path::new(r"\\?\UNC\fixture.invalid\share\movie.mp4")));
        assert_eq!(storage::retry_group(a), storage::retry_group(b));
        assert_ne!(storage::retry_group(a), storage::retry_group(c));
    }
    #[cfg(unix)] {
        assert!(storage::network_path(Path::new("/run/user/1000/gvfs/smb-share/a.mp4")));
        assert!(!storage::network_path(Path::new("/videos/network/music.mp4")));
    }
}

#[test]
fn missing_local_files_can_return_but_directories_and_bad_urls_are_rejected() {
    let dir = fixture();
    let file = dir.path().join("Отсутствует.mp4");
    let raw = json!({"sourceUrl":file,"id":"track","local":true});
    let missing = queue::normalize(&raw, false).unwrap();
    assert_eq!(missing["missing"], true);
    assert_eq!(missing["unavailable"], true);
    fs::write(file, b"synthetic").unwrap();
    assert_eq!(queue::normalize(&missing, false).unwrap()["unavailable"], false);
    assert!(queue::normalize(&json!({"local":true,"sourceUrl":dir.path()}), false).is_none());
    assert!(queue::normalize(&json!({"sourceUrl":"file:///not-an-http-url"}), true).is_none());
    assert!(queue::thumb_file(dir.path(), "/thumbs/%2e%2e%2fother.jpg").is_none());
    assert!(queue::thumb_file(dir.path(), "/thumbs/picture.jpg?v=1").is_some());
}

#[test]
fn audio_cover_is_not_a_video_and_track_types_are_preserved() {
    let data = json!({
        "format":{"duration":"42.4"},
        "streams":[
            {"index":0,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"LANGUAGE":"RUS"},"disposition":{"default":1}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass"},
            {"index":3,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"}
        ]
    });
    let info = media::parse_info(&data);
    assert_eq!(info["hasVideo"], false);
    assert_eq!(info["hasAudio"], true);
    assert_eq!(info["audioTracks"][0]["lang"], "rus");
    assert_eq!(info["audioTracks"][0]["default"], true);
    assert_eq!(info["subTracks"][0]["bitmap"], false);
    assert_eq!(info["subTracks"][1]["bitmap"], true);
    assert_eq!(info["duration"], 42.4);
}

#[tokio::test]
async fn sidecars_are_ranked_and_external_paths_belong_to_the_movie() {
    let dir = fixture();
    for name in ["Фильм.en.srt", "Фильм.ru.forced.srt", "Фильм.srt", "Фильм2.srt", "Фильм.mp4"] {
        fs::write(dir.path().join(name), b"synthetic").unwrap();
    }
    let found = media::sidecars(&dir.path().join("Фильм.mp4")).await;
    assert_eq!(found.len(), 3);
    assert_eq!(found[0]["name"], "Фильм.ru.forced.srt");
    assert_eq!(found[1]["name"], "Фильм.srt");
    let mut item = json!({"local":true, "audioTracks":[{},{}], "subTracks":[{"bitmap":true}]});
    assert!(media::set_tracks(&mut item, &found, &json!({"audioTrack":2})).is_err());
    assert!(media::set_tracks(&mut item, &found, &json!({
        "subtitle":{"kind":"external","path":dir.path().join("Фильм2.srt")}
    })).is_err());
    media::set_tracks(&mut item, &found, &json!({
        "audioTrack":1,"subtitle":{"kind":"embedded","index":0},"subStyle":"large"
    })).unwrap();
    assert_eq!(item["subtitle"]["bitmap"], true);
    assert_eq!(item["audioTrack"], 1);
    media::set_tracks(&mut item, &found, &json!({"audioTrack":0,"subtitle":null})).unwrap();
    assert!(item.get("subtitle").is_none());
    assert!(item.get("audioTrack").is_none());
}

#[tokio::test]
async fn bulk_sidecars_scan_each_folder_once_and_keep_only_matching_winners() {
    let dir = fixture();
    let first = dir.path().join("first");
    let other = dir.path().join("other");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&other).unwrap();
    for name in ["Серия.1.en.srt", "СЕРИЯ.1.ru.forced.ASS", "Серия.1.vtt",
        "Серия.10.ru.srt", "Серия.2.rus.SSA", "Серия.3.ru.txt", "Серия.11.srt"] {
        fs::write(first.join(name), b"synthetic").unwrap();
    }
    fs::create_dir(first.join("Серия.3.ru.srt")).unwrap();
    fs::write(other.join("Серия.1.en.srt"), b"synthetic").unwrap();
    let mut items: Vec<_> = (0..1000).map(|i|
        json!({"sourceUrl":first.join(format!("Серия.{i}.mkv"))})).collect();
    items.push(json!({"sourceUrl":other.join("Серия.1.mkv")}));
    items.push(json!({"sourceUrl":first.join("Серия.1.mp4")}));
    items.push(json!({"sourceUrl":first.join("Серия.1.mp4"),"unavailable":true}));
    items.push(json!({"sourceUrl":dir.path().join("unknown.mp4"),"unavailable":true}));
    let visible=[1,3,1000,1002].map(|i|json!({
        "id":i.to_string(), "sourceUrl":items[i]["sourceUrl"], "unavailable":items[i]["unavailable"]
    }));
    assert_eq!(json!(media::sidecar_badges(&visible).await),json!([
        {"id":"1","external":[{"lang":"ru"}]}, {"id":"1000","external":[{"lang":"en"}]}
    ]));
    assert!(visible.iter().all(|item|item.get("subtitle").is_none()));
    assert_eq!(media::attach_sidecars(&mut items).await, 2);
    assert_eq!(items[1]["subtitle"]["path"], json!(first.join("СЕРИЯ.1.ru.forced.ASS")));
    assert_eq!(items[2]["subtitle"]["path"], json!(first.join("Серия.2.rus.SSA")));
    assert_eq!(items[10]["subtitle"]["path"], json!(first.join("Серия.10.ru.srt")));
    assert_eq!(items[1000]["subtitle"]["path"], json!(other.join("Серия.1.en.srt")));
    assert_eq!(items[1001]["subtitle"], items[1]["subtitle"]);
    assert_eq!(items.iter().filter(|v| v.get("subtitle").is_some()).count(), 6);
    let list = media::sidecars(&first.join("Серия.1.mp4")).await;
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["path"], items[1]["subtitle"]["path"]);
    assert_eq!(list[1]["ext"], ".vtt");
    // Manual track selection must see subtitles created after an import.
    fs::write(first.join("Серия.1.ru.srt"), b"new").unwrap();
    assert_eq!(media::sidecars(&first.join("Серия.1.mp4")).await[0]["name"], "Серия.1.ru.srt");
}

#[test]
fn safe_uploads_keep_the_extension_and_reject_other_file_types() {
    assert_eq!(upload_name(r"..\..\path/тест:1.mp4").unwrap(), "тест_1.mp4");
    assert!(upload_name("other.exe").is_err());
    assert!(upload_name("../").is_err());
    assert!(upload_name(&format!("{}.mkv", "🎞".repeat(500))).unwrap().encode_utf16().count() <= 120);
}

#[tokio::test]
async fn truncated_upload_leaves_no_files_or_queue_items() {
    let dir = fixture();
    let app = open(&dir);
    let source = &b"short"[..];
    assert!(app.upload("sample.mp4", Some(100), source).await.is_err());
    assert!(app.snapshot().queue.is_empty());
    assert_eq!(fs::read_dir(dir.path().join("uploads")).unwrap().count(), 0);
}

#[test]
fn cache_clear_preserves_playing_file_and_unrelated_paths() {
    assert_eq!(cache::key("abc"), "ua9993e364706816aba3e2571");
    let dir = fixture();
    let old = cache::key("old");
    let busy = cache::key("busy");
    for key in [&old, &busy] {
        let folder = dir.path().join(key);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("source.mp4"), vec![1u8; 2048]).unwrap();
        fs::write(folder.join("user.txt"), b"keep").unwrap();
    }
    let protected = std::collections::HashSet::from([busy.clone()]);
    let disk = cache::scan(dir.path().to_owned(), &json!({}), &[], &protected, true);
    assert!(dir.path().join(&busy).join("source.mp4").is_file());
    assert!(dir.path().join(&old).join("user.txt").is_file());
    assert!(!dir.path().join(&old).join("source.mp4").exists());
    assert_eq!(disk.ready, protected);
    assert_eq!(disk.size, 2048);
}

#[test]
fn resume_requires_same_source_strong_validator_and_complete_expected_range() {
    let meta = json!({"key":"same","tag":"\"version\"","total":1024});
    assert_eq!(download::resume_from(&meta, "same", 128), Some((128, 1024, "\"version\"".to_string())));
    assert!(download::resume_from(&meta, "other", 128).is_none());
    assert!(download::resume_from(&meta, "same", 1024).is_none());
    let weak = json!({"key":"same","tag":"W/\"weak\"","total":1024});
    assert!(download::resume_from(&weak, "same", 128).is_none());
    assert_eq!(download::archive_entry("some/bin/ffmpeg\n", "ffmpeg").unwrap(), "some/bin/ffmpeg");
    assert!(download::archive_entry("../ffmpeg\n", "ffmpeg").is_err());
    assert!(download::archive_entry("a/ffmpeg\nb/ffmpeg\n", "ffmpeg").is_err());
}

#[test]
fn spotify_pages_only_extract_public_metadata_and_ignore_unplayable_rows() {
    let track = "A".repeat(22);
    let list = "B".repeat(22);
    let raw = format!("https://open.spotify.com/intl-de/track/{track}spotify:playlist:{list} spotify:track:{track}");
    assert_eq!(sources::spotify_links(&raw).len(), 2);
    let entity = json!({"type":"playlist","name":"Synthetic","trackList":[
        {"uri":format!("spotify:track:{track}"),"title":"Fixture","subtitle":"Test     artist","duration":198840},
        {"uri":format!("spotify:track:{list}"),"title":"Private","isPlayable":false}
    ]});
    let data = json!({"props":{"pageProps":{"state":{"data":{"entity":entity}}}}});
    let page = format!(r#"<script id="__NEXT_DATA__" type="application/json">{data}</script>"#);
    let (name, tracks) = sources::spotify_page(&page).unwrap();
    assert_eq!(name, "Synthetic");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["search"], "Test artist - Fixture");
    assert_eq!(tracks[0]["duration"], 199);
    assert!(!cache::eligible(&tracks[0]));
    assert!(sources::spotify_page("<html/>").is_err());
}

#[test]
fn voice_tracks_prefer_exact_team_then_translation() {
    let players = vec![
        json!({"team":{"id":7},"translation_type":{"id":2},"video":{"quality":[{"quality":720,"href":"first"}]}}),
        json!({"team":{"id":8},"translation_type":{"id":5},"video":{"quality":[{"quality":720,"href":"second"}]}}),
        json!({"team":{"id":8},"translation_type":{"id":2},"video":{"quality":[{"quality":720,"href":"third"}]}}),
    ];
    assert_eq!(anime::select(&players, "8", "2").unwrap(), &players[2]);
    assert_eq!(anime::select(&players, "8", "9").unwrap(), &players[1]);
    assert_eq!(anime::select(&players, "9", "2").unwrap(), &players[0]);
}

#[test]
fn extracted_headers_are_limited_to_public_request_metadata() {
    let media = sources::format_media(&json!({
        "requested_formats":[
            {"url":"https://example.invalid/video.mp4", "vcodec":"avc1.640028", "acodec":"none",
                "fps":59.94,"width":1920,"height":1080,
                "http_headers":{"Referer":"https://example.invalid/","Cookie":"fixture","User-Agent":"bad\r\nvalue"}},
            {"url":"https://example.invalid/audio.aac","vcodec":"none","acodec":"aac"}
        ]
    }), &row(0)).unwrap();
    assert_eq!(media["hasVideo"], true);
    assert_eq!(media["hasAudio"], true);
    assert_eq!(media["headers"], json!({"Referer":"https://example.invalid/"}));
    assert_eq!(media.get("audioHeaders"),Some(&Value::Null));
    assert_eq!(media["videoCodec"], "h264");
    assert_eq!(media["width"], 1920);
    assert_eq!(media["fps"], 59.94);
}

#[tokio::test]
async fn cached_track_picker_does_not_wait_for_an_unrelated_folder_import() {
    let dir = fixture();
    let movie = dir.path().join("Небольшое видео.mkv");
    fs::write(&movie, b"synthetic fixture").unwrap();
    let app = open(&dir);
    app.set_broadcast_active(true);
    let stamp = media::file_stamp(&movie).await.unwrap().unwrap();
    let info = media::parse_info(&json!({"streams":[
        {"index":0, "codec_type":"video", "codec_name":"h264"},
        {"index":1, "codec_type":"audio", "codec_name":"aac", "tags":{"language":"rus"}}
    ], "format":{"duration":12}}));
    app.0.cache.lock().unwrap().store_inspection(movie.clone(), stamp, info, None);
    let added = call(&app, "POST", "/api/queue/local", json!({"paths":[movie]})).await;
    let id = added["added"][0]["id"].as_str().unwrap();
    assert_eq!(added["added"][0]["hasVideo"], true);
    let _busy = app.0.probe.lock().await;
    let route = format!("/api/queue/{id}/tracks");
    let view = tokio::time::timeout(Duration::from_secs(3), call(&app, "GET", &route, Value::Null))
        .await.expect("a cached picker must skip the background probe lock");
    assert_eq!(view["audio"][0]["lang"], "rus");
    fs::write(&movie, b"replacement fixture, different size").unwrap();
    let updated = media::file_stamp(&movie).await.unwrap().unwrap();
    assert!(app.0.cache.lock().unwrap().inspection(&movie, updated).is_none());
}

#[test]
fn retry_after_profile_clear_requires_the_original_queue_identity() {
    let dir=fixture();
    let source="https://example.invalid/watch?id=synthetic";
    profile(&dir,"queue.json",json!([{"id":"first","sourceUrl":source},
        {"id":"second","sourceUrl":"https://example.invalid/watch?id=other"}]));
    let app=open(&dir);
    let media=json!({"videoUrl":"https://v.example.invalid/video.mp4",
        "audioUrl":"https://a.example.invalid/audio.mp4","resolvedFor":{"key":cache::key(source)}});
    assert!(app.retry_failed_resolution("first",&media));
    assert!(!app.retry_failed_resolution("second",&media));
    assert!(!app.retry_failed_resolution("unknown",&media));
    // Two entries can resolve to the same CDN object. Expiring one must
    // never remove the other's still-valid resolution.
    let other=cache::key("https://example.invalid/watch?id=other");
    let mut second=media.clone();
    second["resolvedFor"]["key"]=json!(other);
    app.0.cache.lock().unwrap().remember(other.clone(),second);
    assert!(!app.retry_failed_resolution("second",&media));
    assert!(app.0.cache.lock().unwrap().resolved.contains_key(&other));
    for field in ["cached","live"] {
        let mut protected=media.clone();
        protected[field]=json!(true);
        assert!(!app.retry_failed_resolution("first",&protected));
    }
}

#[test]
fn rejected_split_promotes_only_its_own_combined_input_once() {
    let dir=fixture();
    let source="https://example.invalid/watch?id=synthetic";
    profile(&dir,"queue.json",json!([{"id":"first","sourceUrl":source}]));
    let app=open(&dir);
    let key=cache::key(source);
    let combined=json!({"combinedUrl":"https://v.example.invalid/full.mp4","hasAudio":true,
        "hasVideo":true,"headers":{"Origin":"https://example.invalid"}});
    let split=json!({"videoUrl":"https://v.example.invalid/part.mp4",
        "audioUrl":"https://v.example.invalid/part.m4a","combinedFallback":combined});
    app.0.cache.lock().unwrap().remember(key.clone(),split.clone());
    let mut altered=split.clone();
    altered["combinedFallback"]["combinedUrl"]=json!("https://example.invalid/unrelated");
    assert!(app.invalidate_failed_resolution("first",&altered));
    assert!(!app.invalidate_failed_resolution("first",&split));
    assert_eq!(app.0.cache.lock().unwrap().resolved[&key].1,combined);
    assert!(app.invalidate_failed_resolution("first",&combined));
    assert!(!app.0.cache.lock().unwrap().resolved.contains_key(&key));
    assert!(!serde_json::to_string(&app.queue()).unwrap().contains("v.example.invalid"));
}

#[test]
fn failed_resolution_invalidates_only_the_matching_remote_inputs() {
    let dir = fixture();
    let source = "https://example.invalid/watch?id=synthetic";
    let other = "https://example.invalid/watch?id=other";
    profile(&dir, "queue.json", json!([
        {"id":"first","sourceUrl":source}, {"id":"other","sourceUrl":other}, row(99)
    ]));
    let app = open(&dir);
    let key = cache::key(source);
    let other_key = cache::key(other);
    let stale = json!({
        "videoUrl":"https://cdn.example.invalid/old.mp4",
        "audioUrl":"https://cdn.example.invalid/audio.m4a",
        "headers":{"Referer":"https://example.invalid/"}
    });
    let mut fresh = stale.clone();
    fresh["videoUrl"] = json!("https://cdn.example.invalid/new.mp4");
    {
        let mut state = app.0.cache.lock().unwrap();
        state.remember(key.clone(), fresh.clone());
        state.remember(other_key.clone(), stale.clone());
        state.remember(cache::key(row(99)["sourceUrl"].as_str().unwrap()), fresh.clone());
    }
    assert!(!app.invalidate_failed_resolution("first", &stale));
    assert!(!app.invalidate_failed_resolution("id-99", &fresh));
    let mut wrong_headers = fresh.clone();
    wrong_headers["headers"]["Referer"] = json!("https://example.invalid/other");
    assert!(!app.invalidate_failed_resolution("first", &wrong_headers));

    fresh["higherQuality"] = json!(true);
    fresh["audioTrack"] = json!(2);
    assert!(app.invalidate_failed_resolution("first", &fresh));
    assert!(!app.invalidate_failed_resolution("first", &fresh));
    let state = app.0.cache.lock().unwrap();
    assert!(!state.resolved.contains_key(&key));
    assert!(state.resolved.contains_key(&other_key));
    assert!(state.upgrade_retry[&key] > std::time::Instant::now());
}

#[tokio::test]
#[ignore = "Disposable desktop profile and loopback yt-dlp fixtures only"]
async fn prefetch_two_new_desktop_rows_while_the_viewer_is_offline() -> Result<()> {
    for (name,value) in [("GITHUB_ACTIONS","true"),("RUNNER_ENVIRONMENT","github-hosted"),
        ("VRCAST_OFFLINE","1"),("VRCAST_QA_LINKS","1"),("VRCAST_LINK_LIBRARY","1")] {
        assert_eq!(std::env::var(name).as_deref(),Ok(value));
    }
    let data=std::path::PathBuf::from(std::env::var("RUNNER_TEMP")?).canonicalize()?
        .join("vrcast-video-links").join("vrcast-ui-profile");
    let tools=data.join("tools");
    assert!(tools.join("cached.json").is_file() && tools.join("one.json").is_file());
    let lib=Library::open(data.clone(),tools.clone())?;
    let snap=lib.snapshot();
    assert_eq!(lib.0.layout.tool("yt-dlp")?.parent(),Some(tools.as_path()));
    assert_eq!(lib.0.layout.cache(&snap.config),data.join("media-cache"));
    let queue=lib.queue();
    assert_eq!(queue.len(),3);
    assert_eq!(queue[0]["local"],true);
    assert_eq!(queue[1]["sourceUrl"],"https://www.youtube.com/watch?v=vrcTest001a");
    assert_eq!(queue[2]["sourceUrl"],"https://www.youtube.com/watch?v=vrcTest002b");
    let keys=queue[1..].iter().map(|row|cache::key(row["sourceUrl"].as_str().unwrap())).collect::<Vec<_>>();
    // The test executable calls the real worker after validating every
    // address. The app itself retains its offline/no-prefetch guards.
    lib.schedule_prefetch(&queue[1..]);
    let mut previous=0;
    for _ in 0..200 {
        let (ready,failed,active)={
            let state=lib.0.cache.lock().unwrap();
            (keys.iter().filter(|key|state.disk.ready.contains(*key)).count(),
                state.backoff.len(),state.downloading.len())
        };
        assert!(active<=1 && failed==0,"prefetch active={active} failed={failed} ready={ready}");
        if ready!=previous {
            println!("LINK_PREFETCH ready={ready} active={active}");
            previous=ready;
        }
        if ready==2 {break;}
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    assert_eq!(previous,2);
    for row in &queue[1..] {
        let media=lib.resolve(row["id"].as_str().unwrap()).await?;
        assert!(media["cached"]==true && media["hasVideo"]==true && media["hasAudio"]==true);
    }
    lib.shutdown();
    Ok(())
}

#[tokio::test]
#[ignore = "Hosted loopback yt-dlp media fixtures only"]
async fn cache_recovers_a_denied_split_media_file_without_publishing_a_partial() -> Result<()> {
    for (name,value) in [("GITHUB_ACTIONS","true"),("RUNNER_ENVIRONMENT","github-hosted"),
        ("VRCAST_OFFLINE","1"),("VRCAST_QA_LINKS","1")] {
        assert_eq!(std::env::var(name).as_deref(),Ok(value));
    }
    let root=std::path::PathBuf::from(std::env::var("RUNNER_TEMP")?).canonicalize()?;
    let tools=root.join("vrcast-video-links").join("vrcast-ui-profile").join("tools");
    let dir=fixture();
    let source="https://www.youtube.com/watch?v=vrcTest005e";
    profile(&dir,"queue.json",json!([{"id":"download","sourceUrl":source,"title":"Synthetic cache","duration":36}]));
    let lib=Library::open(dir.path().to_owned(),tools.clone())?;
    let layout=&lib.0.layout;
    assert_eq!(layout.tool("yt-dlp")?.parent(),Some(tools.as_path()));
    assert!(tools.join("cached.json").is_file());
    let mut snap=lib.snapshot().config.clone();
    snap["mediaQuality"]=json!("480p");
    let root=layout.cache(&snap);
    let key=cache::key(source);
    let item=lib.queue()[0].clone();
    let prepared=cache::prepare_download(layout,&lib.0.client,&item,&snap,true).await?;
    assert!(cache::media_path(&root,&key).is_none());
    let (path,_,info,_)=prepared.commit().await?;
    assert_eq!(info["hasVideo"],true);
    assert_eq!(info["hasAudio"],true);
    assert_eq!(cache::media_path(&root,&key).as_ref(),Some(&path));
    assert_eq!(fs::read_dir(path.parent().unwrap())?.count(),1);
    let existing=cache::prepare_download(layout,&lib.0.client,&item,&snap,false).await?;
    assert!(matches!(existing,cache::PreparedDownload::Existing(ref file) if file==&path));
    println!("LINK_CACHE playable=true audio=true before_commit=false remaining_files=1 reused=true");
    lib.configure(json!({"mediaQuality":"480p","mediaFps":30})).await?;
    let playing=lib.resolve("download").await?;
    assert_eq!(playing["cached"],true);
    assert!(lib.reselect_for_edit("download",&playing).await.is_none());
    lib.configure(json!({"mediaQuality":"720p","mediaFps":30})).await?;
    let upgraded=json!({"combinedUrl":"http://127.0.0.1:1/high.mp4","hasAudio":true,
        "hasVideo":true,"duration":36,"height":720,"fps":30,
        "resolvedFor":{"height":720,"fps":30,"key":key}});
    lib.0.cache.lock().unwrap().remember(key.clone(),upgraded);
    let hd=lib.reselect_for_edit("download",&playing).await.expect("upgrade a cached open");
    assert_eq!(hd["height"],720);
    assert_eq!(hd["higherQuality"],true);
    assert!(lib.retry_failed_resolution("download",&hd));
    let fallback=lib.resolve("download").await?;
    assert_eq!(fallback["cached"],true);
    assert_eq!(fallback["combinedUrl"],playing["combinedUrl"]);
    assert!(path.is_file());
    println!("LINK_CACHE same_selection=true upgraded=true restored_original=true");
    Ok(())
}

#[tokio::test]
#[ignore = "requires FFmpeg and ffprobe on the isolated CI runner"]
async fn synthetic_media_pipeline() {
    let dir = fixture();
    let app = open(&dir);
    let movie = dir.path().join("Фильм с пробелами.mkv");
    let sidecar = dir.path().join("Фильм с пробелами.ru.srt");
    fs::write(&sidecar, "1\n00:00:00,000 --> 00:00:01,000\nПривет\n").unwrap();
    let mut cmd = app.0.layout.command("ffmpeg").unwrap();
    cmd.args(["-v", "error", "-f", "lavfi", "-i", "color=c=black:s=160x90:r=10:d=2",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=2",
        "-f", "lavfi", "-i", "sine=frequency=880:duration=2", "-i"]).arg(&sidecar)
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3",
            "-c:v", "mpeg4", "-c:a", "aac", "-c:s", "srt", "-metadata:s:a:1", "language=rus"]).arg(&movie);
    media::output(&mut cmd, 30, 4096, "FFmpeg fixture failed").await.unwrap();
    let response = call(&app, "POST", "/api/queue/local", json!({"paths":[movie]})).await;
    let stamp = media::file_stamp(&movie).await.unwrap().unwrap();
    assert!(app.0.cache.lock().unwrap().inspection(&movie, stamp).is_some());
    let item = &response["added"][0];
    assert_eq!(item["unavailable"], false);
    assert_eq!(item["subtitle"]["path"], json!(sidecar));
    let id = item["id"].as_str().unwrap();
    let route = format!("/api/queue/{id}/tracks");
    let info = call(&app, "GET", &route, Value::Null).await;
    assert_eq!(info["audio"].as_array().unwrap().len(), 2);
    assert_eq!(info["audio"][1]["lang"], "rus");
    assert_eq!(info["subtitles"][0]["bitmap"], false);
    call(&app, "POST", &route, json!({"audioTrack":1,"subtitle":{"kind":"embedded","index":0},"subStyle":"large"})).await;
    let media = app.resolve(id).await.unwrap();
    assert_eq!(media["combinedUrl"], json!(movie));
    assert_eq!(media["audioTrack"], 1);
    assert_eq!(media["videoCodec"], "mpeg4");
    assert_eq!((media["width"].as_u64(), media["height"].as_u64()), (Some(160), Some(90)));
    assert_eq!(media["fps"].as_f64(), Some(10.));
    assert_eq!(media["subtitle"], json!({"kind":"embedded","index":0}));
    assert_eq!(media["subStyle"], "large");
    let img = media::thumbnail(&app.0.layout, item, &movie).await.unwrap();
    assert!(queue::valid_thumb(dir.path(), &img));

    // The automatic transition must cross an absent external drive. Bring it
    // back without reopening the app and require a fresh successful FFprobe.
    app.set_broadcast_active(true);
    app.configure(json!({"loopMode":"once"})).await.unwrap();
    let disconnected = dir.path().join("Вернувшийся диск.mkv");
    call(&app, "POST", "/api/queue/import", json!({"items":[
        {"sourceUrl":disconnected, "local":true},
        {"sourceUrl":movie, "local":true}
    ]})).await;
    let queue = app.queue();
    let (active, media) = app.resolve_next(id).await.unwrap().unwrap();
    assert_eq!(queue[2]["id"], active);
    assert_eq!(media["combinedUrl"], json!(movie));
    assert!(app.resolve_next(&active).await.unwrap().is_none());
    fs::copy(&movie, &disconnected).unwrap();
    let (active, media) = app.resolve_next(id).await.unwrap().unwrap();
    assert_eq!(queue[1]["id"], active);
    assert_eq!(media["combinedUrl"], json!(disconnected));
    assert_eq!(media["fps"].as_f64(), Some(10.));
    assert_eq!(app.queue()[1]["unavailable"], false);
    assert_eq!(app.queue()[1]["missing"], false);

    // A row saved by a previous process has no in-memory probe record.
    // Resolve through the real collection reader and then replace the file.
    let restored_dir=fixture();
    let h264=restored_dir.path().join("Повторный запуск.mp4");
    let mut cmd=app.0.layout.command("ffmpeg").unwrap();
    cmd.args(["-v","error","-f","lavfi","-i","testsrc2=s=320x180:r=60:d=1",
        "-c:v","libx264","-threads","2","-preset","ultrafast"]).arg(&h264);
    media::output(&mut cmd,30,4096,"AVC fixture failed").await.unwrap();
    profile(&restored_dir,"queue.json",json!([{"id":"local","title":"local","sourceUrl":h264,
        "videoCodec":"h264","duration":1,"local":true,"hasVideo":true,"hasAudio":false,"probed":true}]));
    let restored=open(&restored_dir);
    let first=restored.resolve("local").await.unwrap();
    assert_eq!(first["fps"].as_f64(),Some(60.));
    assert_eq!(first["width"],320);
    {
        let _busy=restored.0.probe.lock().await;
        assert_eq!(restored.resolve("local").await.unwrap()["fps"],first["fps"]);
        fs::copy(&movie,&h264).unwrap();
        let no_hint=restored.resolve("local").await.unwrap();
        assert!(no_hint["fps"].is_null());
        assert_eq!(no_hint["combinedUrl"],json!(h264));
    }
    let changed=restored.resolve("local").await.unwrap();
    assert_eq!(changed["fps"].as_f64(),Some(10.));
    assert_eq!(changed["videoCodec"],"mpeg4");
    assert_eq!(changed["hasAudio"],true);
    assert_eq!(changed["width"],160);
}

#[tokio::test]
async fn large_legacy_queue_is_preserved_and_live_updates_share_rows() {
    let dir = fixture();
    let count = queue::MAX_ITEMS + 2;
    profile(&dir, "queue.json", Value::Array((0..count).map(row).collect()));
    let app = open(&dir);
    let initial = app.queue();
    assert_eq!(initial.len(), count);
    assert_eq!(app.status_summary()["collections"]["collections"][0]["count"], count);
    assert!(app.status_summary().get("queue").is_none());
    for volume in [0.2, 0.6, 0.7, 1.0] {
        app.configure(json!({"mediaVolume": volume})).await.unwrap();
        assert!(Arc::ptr_eq(&initial, &app.queue()));
    }
    assert!(app.request("POST", "/api/queue/import", json!([row(9000)])).await.is_err());
    assert!(Arc::ptr_eq(&initial, &app.queue()));
    call(&app, "POST", "/api/queue/move", json!({"id":"id-0","to":100})).await;
    assert_eq!(app.queue()[100]["id"], "id-0");
    assert_eq!(initial[0]["id"], "id-0");
    assert_eq!(app.queue().len(), count);
    drop(app);
    let restored = open(&dir);
    assert_eq!(restored.queue().len(), count);
    assert_eq!(restored.queue()[100]["id"], "id-0");
}

#[tokio::test]
async fn oversized_import_does_not_replace_active_collection() {
    let dir = fixture();
    let app = open(&dir);
    let original = app.snapshot().active().to_owned();
    let mut import = json!({"name":"Other", "asCollection":true});
    import["items"] = Value::Array((0..=queue::MAX_ITEMS).map(row).collect());
    assert!(app.request("POST", "/api/queue/import", import).await.is_err());
    assert_eq!(app.snapshot().active(), original);
    assert!(app.queue().is_empty());
    assert_eq!(app.status_summary()["collections"]["collections"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn latest_legacy_repeat_mode_in_config_wins_on_first_open() {
    let dir = fixture();
    let active = open(&dir).snapshot().active().to_owned();
    profile(&dir, "config.json", json!({"loopMode":"one"}));
    let app = open(&dir);
    assert_eq!(app.config()["loopMode"], "one");
    call(&app, "POST", "/api/collections", json!({"name":"Second"})).await;
    app.configure(json!({"loopMode":"all"})).await.unwrap();
    call(&app, "POST", &format!("/api/collections/{active}/activate"), Value::Null).await;
    assert_eq!(app.config()["loopMode"], "one");
    assert_eq!(disk_value(dir.path().join("config.json"))["loopMode"], "one");
}

#[tokio::test]
async fn failed_collection_activation_does_not_change_config_or_live_queue() {
    let dir = fixture();
    let app = open(&dir);
    app.configure(json!({"loopMode":"all"})).await.unwrap();
    let active = app.snapshot().active().to_owned();
    call(&app, "POST", "/api/collections", json!({"name":"Second"})).await;
    app.configure(json!({"loopMode":"one"})).await.unwrap();
    let previous = app.snapshot().active().to_owned();
    let index = dir.path().join("collections/index.json");
    fs::rename(&index, dir.path().join("index-before")).unwrap();
    fs::create_dir(&index).unwrap();
    assert!(app.request("POST", &format!("/api/collections/{active}/activate"), Value::Null).await.is_err());
    assert_eq!(app.config()["loopMode"], "one");
    assert_eq!(disk_value(dir.path().join("config.json"))["loopMode"], "one");
    assert_eq!(app.snapshot().active(), previous);
}

#[tokio::test]
async fn phone_upload_kept_until_last_collection_reference_is_removed() {
    let dir = fixture();
    let app = open(&dir);
    let uploads = dir.path().join("uploads");
    fs::create_dir(&uploads).unwrap();
    let file = uploads.join("0123abcd-fixture.mp4");
    let other = uploads.join("family-video.mp4");
    fs::write(&file, b"example").unwrap();
    fs::write(&other, b"keep").unwrap();
    let item = json!({"sourceUrl":file,"id":"upload","local":true,"title":"fixture","probed":true,"duration":2,
        "thumbnail":"https://example.invalid/fixture.jpg","hasAudio":true,"hasVideo":true});
    let discard = json!({"sourceUrl":other,"id":"original","local":true});
    let insert = item.clone();
    app.change(move |store| store.lists.append(vec![insert], &store.config["loopMode"])).await.unwrap();
    let first = app.snapshot().active().to_owned();
    let view = call(&app, "POST", &format!("/api/collections/{first}/duplicate"), Value::Null).await;
    let second = view["collections"][1]["id"].as_str().unwrap();
    call(&app, "DELETE", "/api/queue", Value::Null).await;
    assert!(file.is_file());
    call(&app, "POST", &format!("/api/collections/{second}/activate"), Value::Null).await;
    call(&app, "DELETE", "/api/queue/upload", Value::Null).await;
    app.drop_uploads(&[item, discard]).await;
    assert!(!file.exists());
    assert!(other.is_file());
}

#[tokio::test]
async fn file_urls_in_inactive_and_recovery_lists_still_protect_phone_uploads() {
    let dir = fixture();
    let uploads = dir.path().join("uploads");
    fs::create_dir(&uploads).unwrap();
    let old = uploads.join("0123abcd-Серия #1%.mp4");
    let current = uploads.join("0123abce-Серия #2%.mp4");
    let unused = uploads.join("0123abcf-Серия #3%.mp4");
    for path in [&old, &current, &unused] { fs::write(path, b"fixture").unwrap(); }
    let file_url = |p:&Path| url::Url::from_file_path(p).unwrap().to_string();
    let raw = |id:&str,path:&Path| json!({"id":id,"local":true,"title":"fixture",
        "sourceUrl":file_url(path),"duration":4,"hasVideo":true,"probed":true});
    let first = storage::id();
    let other = storage::id();
    fs::create_dir(dir.path().join("collections")).unwrap();
    profile(&dir, "collections/index.json", json!({"active":first,"order":[first,other]}));
    profile(&dir, &format!("collections/{first}.json"),
        json!({"id":first,"name":"First","items":[raw("saved",&old)]}));
    let second = format!("collections/{other}.json");
    profile(&dir, &second,json!({"id":other,"name":"Second","items":[]}));
    let app = open(&dir);
    app.set_broadcast_active(true);
    call(&app,"DELETE","/api/queue",Value::Null).await;
    assert!(dir.path().join("recovery/0.62.x/.complete").is_file());
    // This reference was created after the immutable rollback point.
    profile(&dir, &second,json!({"id":other,"name":"Second","items":[raw("kept",&current)]}));
    let candidates=[&old,&current,&unused].map(|p|json!({"local":true,"sourceUrl":p}));
    app.drop_uploads(&candidates).await;
    assert!(old.is_file() && current.is_file() && !unused.exists());
    profile(&dir, &second,json!({"id":other,"name":"Second","items":[]}));
    app.drop_uploads(&candidates).await;
    assert!(old.is_file() && !current.exists());
}

#[tokio::test]
async fn phone_media_paths_only_resolve_queue_ids_and_owned_thumbnails() {
    let dir = fixture();
    let app = open(&dir);
    let movie = dir.path().join("test.mp4");
    let other = dir.path().join("test.mkv");
    let cover = dir.path().join("thumbs/123.jpg");
    for path in [&movie, &other, &cover] { fs::write(path, b"fixture").unwrap(); }
    let items = vec![
        json!({"id":"first", "sourceUrl":movie,"local":true}),
        json!({"id":"second","sourceUrl":other,"local":true}),
        json!({"id":"remote","sourceUrl":movie,"local":false}),
    ];
    app.change(move |store| store.lists.append(items, &store.config["loopMode"])).await.unwrap();
    assert_eq!(app.local_media_path("first").await, Ok(movie));
    assert_eq!(app.local_media_path("second").await, Err(415));
    assert_eq!(app.local_media_path("remote").await, Err(404));
    assert_eq!(app.local_media_path("../test.mp4").await, Err(404));
    assert_eq!(app.thumbnail_path("/thumbs/123.jpg?v=1"), Some(cover));
    assert!(app.thumbnail_path("/thumbs/..%2fother.jpg").is_none());
    assert!(app.thumbnail_path("/thumbs/private.txt").is_none());
}

#[tokio::test]
async fn active_track_survives_collection_switch_until_engine_handoff() {
    let dir = fixture();
    let app = open(&dir);
    call(&app, "POST", "/api/queue/import", json!([row(1)])).await;
    let id = app.queue()[0]["id"].as_str().unwrap().to_owned();
    app.set_playing(Some(id.clone()));
    call(&app, "POST", "/api/collections", json!({"name":"Other"})).await;
    assert!(app.queue().is_empty());
    assert_eq!(app.resolve(&id).await.unwrap()["combinedUrl"], row(1)["sourceUrl"]);
    app.set_playing(None);
    assert!(app.resolve(&id).await.is_err());
}

#[tokio::test]
async fn deleted_upload_stays_readable_until_decoder_releases_it() {
    let dir = fixture();
    let app = open(&dir);
    let uploads = dir.path().join("uploads");
    fs::create_dir(&uploads).unwrap();
    let path = uploads.join("0123abcd-fixture.mp4");
    fs::write(&path, b"example").unwrap();
    let row = json!({"id":"active","sourceUrl":path,"local":true,"duration":2,"probed":true,"hasVideo":true});
    app.change(move |store| store.lists.append(vec![row], &store.config["loopMode"])).await.unwrap();
    app.set_playing(Some("active".into()));
    call(&app, "DELETE", "/api/queue/active", Value::Null).await;
    assert_eq!(app.resolve("active").await.unwrap()["combinedUrl"], json!(path));
    app.set_playing(None);
    tokio::time::timeout(Duration::from_secs(5), async {
        while path.exists() { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    assert!(app.resolve("active").await.is_err());
}

#[test]
fn metadata_only_matches_owned_recordings_by_exact_title_and_duration() {
    let queue = vec![
        json!({"sourceUrl":"one.wav","title":"Мой тест","local":true,"duration":144}),
        json!({"sourceUrl":"two.wav","title":"Мой тест","local":true,"duration":150,"unavailable":true}),
        json!({"sourceUrl":"three.wav","title":"Мой тест","local":true,"duration":150,"hasAudio":false}),
        json!({"sourceUrl":"Мой-ТЕСТ.flac","local":true,"duration":149}),
    ];
    for needle in ["мой тЕст", "Мой - тест"] {
        let track = json!({"search":needle, "duration":150});
        assert_eq!(sources::matching_file(&queue, &track), Some(&queue[3]));
    }
    assert!(sources::matching_file(&queue, &json!({"search":"Мой тест", "duration":195})).is_none());
    assert!(sources::matching_file(&queue, &json!({"search":"Мой тест 2"})).is_none());
}

#[tokio::test]
#[ignore = "CI-only interoperability fixture created by rust/qa/profile.mjs using the original 0.62.6 reader"]
async fn profile_0626_interop() {
    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    let root = PathBuf::from(std::env::var_os("VRCAST_QA_PROFILE").unwrap());
    assert_eq!(root, default_data_dir());
    let fixture_id = std::env::var("VRCAST_QA_FIXTURE").unwrap();
    assert!(uuid::Uuid::parse_str(&fixture_id).is_ok());
    assert_eq!(fs::read_to_string(root.join("WebView2/synthetic-only")).unwrap(), fixture_id);
    assert_eq!(root.file_name().unwrap(), "VRCastBridge");
    assert_eq!(std::env::var("VRCAST_NO_PREFETCH").as_deref(), Ok("1"));
    let app = Library::open(root.clone(), default_tools_dir(&root)).unwrap();
    let payload = app.status();
    let lists = payload["collections"]["collections"].as_array().unwrap();
    let ids = lists.iter().map(|list| list["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(lists.len(), 3);
    assert_eq!(lists[0]["count"], 1);
    assert_eq!(lists[1]["count"], 3);
    assert_eq!(lists[2]["count"], 0);
    let config = app.config();
    for field in ["uiLang", "uiScale", "uiFont", "theme", "muteLocalApp", "audioMode",
        "captureWindowHandle", "activeServerId", "routeAuto", "deliveryAuto"]
    {
        assert_eq!(payload["config"][field], config[field]);
    }
    assert_eq!(config["theme"], "minimal-light");
    assert_eq!(config["uiFont"], "rubik");
    assert_eq!(config["activeServerId"], "staging");
    assert_eq!(config["servers"][0]["channel"], "studio-".repeat(45));
    assert_eq!(config["servers"][0]["publishKey"], "fixture-only");
    assert_eq!(config["pairedPhones"][0]["hash"], "fixture-only");
    assert!(!payload.to_string().contains("fixture-only"));
    assert!(!payload.to_string().contains("editor-only"));
    assert!(payload["config"].get("accessPin").is_none());
    let recovery = root.join("recovery/0.62.x");
    let phase = std::env::var("VRCAST_QA_PHASE").unwrap();
    if phase == "return" {
        assert_eq!(config["uiLang"], "ru");
        assert_eq!(config["uiScale"], 0.9);
        assert_eq!(config["mediaVolume"], 0.75);
        assert_eq!(lists[2]["name"], "Переименовано в 0.62.6");
        assert_eq!(payload["collections"]["active"], ids[0]);
        assert_eq!(app.queue()[0]["id"], "network");
        app.configure(json!({"mediaVolume":1.25})).await.unwrap();
        assert_eq!(disk_value(recovery.join("config.json"))["uiLang"], "en");
        return;
    }
    assert_eq!(config["uiLang"], "en");
    assert_eq!(config["uiScale"], 1.1);
    assert_eq!(config["loopMode"], "one");
    assert_eq!(payload["collections"]["active"], ids[1]);
    let queue = app.queue();
    assert_eq!(queue[0]["title"], "Тестовый фильм");
    assert_eq!(queue[0]["audioTrack"], 1);
    assert_eq!(queue[0]["audioTracks"][1]["language"], "rus");
    assert_eq!(queue[0]["subtitle"]["kind"], "external");
    assert_eq!(queue[0]["subStyle"], "large");
    assert_eq!(queue[1]["missing"], true);
    assert_eq!(queue[1]["unavailable"], true);
    assert_eq!(queue[2]["search"], "Локальная запись");
    assert_eq!(app.thumbnail_path("/thumbs/local-film.jpg?v=2"), Some(root.join("thumbs/local-film.jpg")));
    app.configure(json!({"theme":"minimal-light","uiScale":1.1})).await.unwrap();
    assert!(!recovery.exists());
    if phase == "read" { return; }
    assert_eq!(phase, "write");
    call(&app, "POST", "/api/queue/move", json!({"id":"local-film", "to":2})).await;
    assert_eq!(app.queue()[2]["id"], "local-film");
    assert!(recovery.join(".complete").is_file());
    app.configure(json!({"mediaVolume":0.75})).await.unwrap();
    for (index, mode) in [(0,"once"), (2,"all"), (1,"one")] {
        call(&app, "POST", &format!("/api/collections/{}/activate", ids[index]), Value::Null).await;
        assert_eq!(app.config()["loopMode"], mode);
    }
    assert_eq!(app.queue()[2]["id"], "local-film");
    assert!(!app.status().to_string().contains("editor-only"));
}

fn previous_profile(mode: &str, language: &str, scale: &str, font: &str, theme: &str) -> TempDir {
    let dir = fixture();
    for folder in ["collections", "WebView2", "logs", "uploads", "tools", "runtime/0.61.6/tools", "thumbs"] {
        fs::create_dir_all(dir.path().join(folder)).unwrap();
    }
    let ids = [storage::id(), storage::id(), storage::id()];
    profile(&dir, "config.json", json!({
        "outputMode": mode, "deliveryAuto": false, "activeServerId": "studio",
        "uiLang":language, "uiScale":scale, "uiFont":font, "theme":theme,
        "routeAuto":true, "remoteBindAddress":"192.0.2.14", "remoteBindName":"Adapter",
        "loopMode":"all", "videoBitrate":8000, "captureMode":"region", "regionX":-1920,
        "regionY":35, "regionWidth":1920, "regionHeight":1080, "audioMode":"process",
        "audioProcessId":"5678", "tunnelProvider":"cloudflare", "port":4817, "deviceName":"Студия",
        "accessPin":"0014", "pairedPhones":[{"hash":"sync-fixture","kind":"phone","name":"Пульт","id":"p"}],
        "servers":[{"id":"studio","host":"staging.invalid","publishKey":"sync-fixture"}],
        "extension": {"layout":1}
    }));
    profile(&dir, "collections/index.json", json!({"order":ids,"active":ids[1],"schemaExtension":{"field":9}}));
    for (i, id) in ids.iter().enumerate() {
        let mut item = row(i);
        item["extraField"] = json!("private-extension");
        let name = ["Основная","Экран и видео","Плейлист №2 🎥"][i];
        let mode = ["one","all","once"][i];
        let doc = json!({"id":id,"name":name,
            "createdAt":"2026-01-02T03:04:05.000Z","updatedAt":"2026-10-25T02:11:35.000Z",
            "loopMode":mode,"items":[item, row(5+i)],"customField":"retained"});
        profile(&dir, &format!("collections/{id}.json"), doc);
    }
    for file in ["WebView2/preferences", "logs/launcher.log", "uploads/0123abcd-movie.mp4",
        "tools/stub", "runtime/0.61.6/tools/stub", "thumbs/fixture.jpg", "media-info.json",
        "queue.json.migrated", "templates.json.migrated", "collections/notes.json"]
    {
        fs::write(dir.path().join(file), b"unchanged").unwrap();
    }
    dir
}

#[tokio::test]
async fn upgrade_0626_all_delivery_profiles_keeps_ui_queues_routes_and_original_bytes() {
    for (mode, lang, scale, font, theme) in [
        ("local","auto","1","","midnight"), ("tunnel","ru","1.2","comfortaa","matrix"),
        ("remote","en","0.9","serif","minimal-light"),
    ] {
        let dir = previous_profile(mode, lang, scale, font, theme);
        let root = dir.path();
        let recovery = root.join("recovery/0.62.x");
        let index = disk_value(root.join("collections/index.json"));
        let ids = index["order"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect::<Vec<_>>();
        let mut paths = vec!["config.json".to_owned(), "collections/index.json".to_owned()];
        paths.extend(ids.iter().map(|id| format!("collections/{id}.json")));
        let original = paths.iter().map(|name| fs::read(root.join(name)).unwrap()).collect::<Vec<_>>();
        for _ in 0..2 {
            let app = open(&dir);
            assert_eq!(app.queue().len(), 2);
            let config = app.status()["config"].clone();
            assert_eq!(config["outputMode"], mode);
            assert_eq!(config["uiLang"], lang);
            assert_eq!(config["theme"], theme);
            assert_eq!(config["uiFont"], font);
            assert_eq!(config["uiScale"].as_f64(), scale.parse::<f64>().ok());
            assert_eq!(config["remoteBindAddress"], "192.0.2.14");
            assert_eq!(config["regionX"], -1920);
            assert_eq!(config["audioProcessId"], "5678");
            assert_eq!(app.snapshot().active(), ids[1]);
            assert!(!app.status().to_string().contains("sync-fixture"));
            assert!(!app.status().to_string().contains("private-extension"));
            app.configure(json!({"uiLang":lang,"uiScale":scale,"uiFont":font,"theme":theme})).await.unwrap();
            assert!(!root.join("recovery").exists());
            for (file, bytes) in paths.iter().zip(&original) {
                assert_eq!(&fs::read(root.join(file)).unwrap(), bytes);
            }
        }
        let app = open(&dir);
        call(&app, "POST", "/api/queue/move", json!({"id":"id-1","to":1})).await;
        let changed = disk_value(root.join(&paths[3]));
        assert_eq!(changed["items"][1]["extraField"], "private-extension");
        assert_eq!(changed["customField"], "retained");
        assert!(!app.status().to_string().contains("private-extension"));
        app.configure(json!({"mediaVolume":0.5})).await.unwrap();
        for (i, loop_mode) in [(0,"one"), (2,"once"), (1,"all")] {
            call(&app, "POST", &format!("/api/collections/{}/activate", ids[i]), Value::Null).await;
            assert_eq!(app.config()["loopMode"], loop_mode);
            assert_eq!(app.queue().len(), 2);
        }
        drop(app);
        let reopened = open(&dir);
        assert_eq!(reopened.queue()[1]["id"], "id-1");
        assert_eq!(reopened.config()["extension"]["layout"], 1);
        assert_eq!(reopened.config()["servers"][0]["publishKey"], "sync-fixture");
        assert_eq!(reopened.config()["pairedPhones"][0]["hash"], "sync-fixture");
        assert_eq!(disk_value(root.join("collections/index.json")), index);
        reopened.configure(json!({"uiLang":"auto", "videoBitrate":2500})).await.unwrap();
        for (file, bytes) in paths.iter().zip(&original) {
            assert_eq!(&fs::read(recovery.join(file)).unwrap(), bytes);
        }
        assert_eq!(fs::read_dir(root.join("recovery")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 3);
        assert_eq!(fs::read_dir(recovery.join("collections")).unwrap().count(), 4);
        for file in ["WebView2/preferences", "logs/launcher.log", "uploads/0123abcd-movie.mp4",
            "tools/stub", "runtime/0.61.6/tools/stub", "thumbs/fixture.jpg", "media-info.json",
            "queue.json.migrated", "templates.json.migrated", "collections/notes.json"]
        {
            assert_eq!(fs::read(root.join(file)).unwrap(), b"unchanged");
            assert!(!recovery.join(file).exists());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(recovery.metadata().unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(recovery.join("config.json").metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            private_windows::verify(&root.join("recovery")).unwrap();
            private_windows::verify(&recovery).unwrap();
            private_windows::verify(&recovery.join("collections")).unwrap();
        }
    }
}

#[tokio::test]
async fn newly_created_profile_is_not_its_own_legacy_backup() {
    let dir = fixture();
    for i in 0..3 {
        let app = open(&dir);
        app.configure(json!({"mediaVolume":0.3 + i as f64})).await.unwrap();
        call(&app, "POST", "/api/queue/import", json!([row(i)])).await;
    }
    assert_eq!(open(&dir).queue().len(), 3);
    assert!(!dir.path().join("recovery").exists());
}

#[tokio::test]
async fn failed_private_snapshot_does_not_modify_the_source_profile() {
    let dir = previous_profile("remote", "en", "1.1", "mono", "night");
    let file = dir.path().join("config.json");
    let raw = fs::read(&file).unwrap();
    let app = open(&dir);
    let config = app.config();
    let queue = app.queue();
    let obstacle = dir.path().join("recovery");
    fs::write(&obstacle, b"unrelated").unwrap();
    assert!(app.configure(json!({"uiScale":1.2})).await.is_err());
    assert!(app.request("DELETE", "/api/queue", Value::Null).await.is_err());
    assert_eq!(app.config(), config);
    assert!(Arc::ptr_eq(&app.queue(), &queue));
    assert_eq!(fs::read(&file).unwrap(), raw);
    assert_eq!(fs::read(&obstacle).unwrap(), b"unrelated");
    fs::remove_file(obstacle).unwrap();
    app.configure(json!({"uiScale":1.2})).await.unwrap();
    assert_eq!(fs::read(dir.path().join("recovery/0.62.x/config.json")).unwrap(), raw);
}

#[tokio::test]
async fn first_action_deleting_active_list_preserves_removed_document_and_order() {
    let dir = previous_profile("local", "ru", "1", "", "night");
    let app = open(&dir);
    let id = app.snapshot().active().to_owned();
    let path = format!("collections/{id}.json");
    let file = dir.path().join(&path);
    let raw = fs::read(&file).unwrap();
    let index = fs::read(dir.path().join("collections/index.json")).unwrap();
    call(&app, "DELETE", &format!("/api/collections/{id}"), Value::Null).await;
    assert!(!file.exists());
    let saved = dir.path().join("recovery/0.62.x");
    assert_eq!(fs::read(saved.join(&path)).unwrap(), raw);
    assert_eq!(fs::read(saved.join("collections/index.json")).unwrap(), index);
}

#[tokio::test]
async fn export_v1_roundtrip_cannot_overwrite_profile_or_tools() {
    let dir = fixture();
    let data = dir.path().join("Data");
    let tools = dir.path().join("Tools");
    fs::create_dir(&tools).unwrap();
    let app = Library::open(data.clone(), tools.clone()).unwrap();
    call(&app, "POST", "/api/queue/import", json!({"items":[row(7),row(8)]})).await;
    let original = app.queue();
    let index = data.join("collections/index.json");
    let bytes = fs::read(&index).unwrap();
    for target in [
        index.clone(), data.join("config.json"), data.join("recovery.json"),
        data.join("run/hls/manifest.json"), tools.join("catalogue.json"),
        dir.path().join("movie.mp4"), dir.path().join("stream:private.json"),
    ] {
        assert!(app.export_queue(&target).await.is_err(), "unexpected export to {target:?}");
    }
    #[cfg(windows)]
    assert!(app.export_queue(&dir.path().join("data/COLLECTIONS/INDEX.json")).await.is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(data.join("collections"), dir.path().join("alias")).unwrap();
        assert!(app.export_queue(&dir.path().join("alias/index.json")).await.is_err());
        std::os::unix::fs::symlink(&index, dir.path().join("pointer.json")).unwrap();
        assert!(app.export_queue(&dir.path().join("pointer.json")).await.is_err());
    }
    assert_eq!(fs::read(index).unwrap(), bytes);
    let sibling = dir.path().join("Data-backup");
    fs::create_dir(&sibling).unwrap();
    let path = sibling.join("Мой список.JSON");
    fs::write(&path, "old user export").unwrap();
    app.export_queue(&path).await.unwrap();
    let mut exported = disk_value(&path);
    assert_eq!(exported["version"], 1);
    assert_eq!(exported["items"].as_array().unwrap().len(), 2);
    assert!(exported["items"][0].get("id").is_none());
    exported["asCollection"] = json!(true);
    exported["name"] = json!("Сохранённый список");
    call(&app, "POST", "/api/queue/import", exported).await;
    assert_eq!(app.queue().len(), 2);
    assert_ne!(app.queue()[0]["id"], original[0]["id"]);
    assert_eq!(app.queue()[1]["sourceUrl"], original[1]["sourceUrl"]);
    assert_eq!(app.status_summary()["collections"]["collections"][1]["name"], "Сохранённый список");
}

#[cfg(unix)]
#[test]
fn redirected_managed_directories_never_receive_files() {
    let root = fixture();
    let other = fixture();
    std::os::unix::fs::symlink(other.path(), root.path().join("run")).unwrap();
    assert!(Library::open(root.path().to_owned(), root.path().join("tools")).is_err());
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn custom_subtitle_survives_restart_and_a_disconnected_drive() {
    let dir = fixture();
    let media = dir.path().join("Только субтитры");
    fs::create_dir(&media).unwrap();
    let sub = media.join("Другое название.SSA");
    fs::write(&sub, "[Script Info]").unwrap();
    profile(&dir, "queue.json", json!([row(0)]));
    let path = "/api/queue/id-0/tracks";
    {
        let lib = open(&dir);
        let selected = call(&lib, "POST", path,
            json!({"subtitle":{"kind":"external","path":sub},"subStyle":"small"})).await;
        assert_eq!(selected["subtitle"]["path"], json!(sub));
        assert_eq!(selected["external"], json!([]));
        assert!(lib.request("POST", path, json!({"subtitle":{
            "kind":"external","path":dir.path().join("collections/index.json")
        }})).await.is_err());
        assert_eq!(lib.resolve("id-0").await.unwrap()["subtitle"]["path"], json!(sub));
    }
    let lib = open(&dir);
    assert_eq!(lib.resolve("id-0").await.unwrap()["subtitle"]["path"], json!(sub));
    fs::remove_file(&sub).unwrap();
    assert!(lib.resolve("id-0").await.unwrap()["subtitle"].is_null());
    assert_eq!(lib.queue()[0]["subtitle"]["path"], json!(sub));
    fs::write(&sub, "[Script Info]").unwrap();
    assert_eq!(lib.resolve("id-0").await.unwrap()["subtitle"]["path"], json!(sub));
    call(&lib, "POST", path, json!({"subtitle":null})).await;
    assert!(lib.resolve("id-0").await.unwrap()["subtitle"].is_null());
}

#[tokio::test]
async fn legacy_episode_info_is_reused_on_load_import_and_switch_without_rewriting() {
    let dir = fixture();
    let source = "https://animelib.org/ru/anime/fixture?episode=4";
    let episode = json!({"id":"episode-4", "sourceUrl":source,"anime":true,"title":"Серия 4"});
    let info = json!({ (source): {"duration":"1444.5","thumbnail":"https://img.example.org/fixture.webp"} });
    profile(&dir, "media-info.json", info);
    profile(&dir, "queue.json", json!([episode]));
    let saved = fs::read(dir.path().join("media-info.json")).unwrap();
    let lib = open(&dir);
    let first = lib.snapshot().active().to_owned();
    assert_eq!(lib.queue()[0]["duration"], 1444.5);
    assert_eq!(lib.queue()[0]["thumbnail"], "https://img.example.org/fixture.webp");
    let mut custom = episode.clone();
    custom["duration"] = json!(1700);
    custom["thumbnail"] = json!("https://img.example.org/mine.png");
    call(&lib, "POST", "/api/queue/import", json!({
        "name":"Второй","asCollection":true,"items":[episode,custom]
    })).await;
    assert_eq!(lib.queue()[0]["duration"], 1444.5);
    assert_eq!(lib.queue()[1]["duration"].as_f64(), Some(1700.));
    assert_eq!(lib.queue()[1]["thumbnail"], "https://img.example.org/mine.png");
    call(&lib, "POST", &format!("/api/collections/{first}/activate"), json!({})).await;
    assert_eq!(lib.queue()[0]["duration"], 1444.5);
    assert_eq!(fs::read(dir.path().join("media-info.json")).unwrap(), saved);
}

#[tokio::test]
async fn repeated_episode_additions_preserve_exact_stills_and_ignore_foreign_or_missing_artwork() {
    let dir = fixture();
    let source = "https://animelib.org/ru/anime/fixture/watch?episode=42&team=7#q=480";
    let other = "https://animelib.org/ru/anime/fixture/watch?episode=42&team=8#q=480";
    let cover = "https://example.invalid/general.webp";
    let add = |url: &str, id: &str| json!({"id":id,"sourceUrl":url,"anime":true,
        "duration":null,"thumbnail":cover,"title":"Copy"});
    fs::create_dir(dir.path().join("thumbs")).unwrap();
    fs::write(dir.path().join("thumbs/episode.png"), b"synthetic").unwrap();
    profile(&dir, "queue.json", json!([
        {"id":"first","sourceUrl":source,"anime":true,"duration":87,"thumbnail":"/thumbs/episode.png"},
        {"id":"other","sourceUrl":other,"anime":true,"duration":101,"thumbnail":"/thumbs/gone.png"}
    ]));
    // Open synchronously outside the background runtime so this test exercises
    // only the writer's deterministic playlist merge.
    let data = dir.path().to_owned();
    let lib = std::thread::spawn(move || Library::open(data.clone(), data.join("tools")).unwrap()).join().unwrap();
    lib.0.cancel.cancel();
    let active = lib.snapshot().active().to_owned();
    let response = lib.add(active, vec![add(source, "second"), add(other, "third")], Reply::Complete).await.unwrap();
    assert_eq!(response["added"][0]["thumbnail"], "/thumbs/episode.png");
    assert_eq!(response["added"][0]["duration"].as_f64(), Some(87.));
    assert_eq!(response["added"][1]["thumbnail"], cover);
    assert_eq!(response["added"][1]["duration"].as_f64(), Some(101.));
    assert_eq!(response["added"][0], lib.queue()[2]);
    assert_eq!(response["added"][1], lib.queue()[3]);
}

#[tokio::test]
async fn automatic_next_skips_missing_and_broken_files_in_all_repeat_modes() {
    let dir = fixture();
    let movie = dir.path().join("good.mp4");
    let broken = dir.path().join("bad.mp4");
    fs::write(&movie, b"fixture").unwrap();
    fs::write(&broken, b"fixture").unwrap();
    let rows = json!([
        row(1),
        {"id":"missing", "sourceUrl":dir.path().join("absent.mp4"), "local":true},
        {"id":"broken", "sourceUrl":broken, "local":true, "probed":true,"unavailable":true},
        {"id":"good", "sourceUrl":movie, "local":true, "duration":42, "hasVideo":true,
            "hasAudio":true,"probed":true, "thumbnail":"https://img.example.org/image.jpg"}
    ]);
    profile(&dir, "queue.json", rows.clone());
    let lib = open(&dir);
    lib.set_broadcast_active(true);
    lib.configure(json!({"loopMode":"once"})).await.unwrap();
    assert!(lib.resolve("missing").await.is_err());
    assert_eq!(lib.resolve_available("missing").await.unwrap().0,"good");
    assert_eq!(lib.resolve_available("broken").await.unwrap().0,"good");
    assert!(lib.resolve_available("removed").await.is_err());
    let (id, media) = lib.resolve_next("id-1").await.unwrap().unwrap();
    assert_eq!(id, "good");
    assert_eq!(media["combinedUrl"], json!(movie));
    assert!(lib.resolve_next("good").await.unwrap().is_none());
    lib.configure(json!({"loopMode":"all"})).await.unwrap();
    assert_eq!(lib.resolve_next("good").await.unwrap().unwrap().0, "id-1");
    let failed=std::collections::HashSet::from(["id-1".to_owned()]);
    assert_eq!(lib.resolve_next_excluding("good",&failed).await.unwrap().unwrap().0, "good");
    let both=std::collections::HashSet::from(["id-1".to_owned(),"good".to_owned()]);
    assert!(lib.resolve_next_excluding("good",&both).await.unwrap().is_none());
    assert_eq!(lib.resolve_next("good").await.unwrap().unwrap().0,"id-1");
    lib.configure(json!({"loopMode":"one"})).await.unwrap();
    assert_eq!(lib.resolve_next("good").await.unwrap().unwrap().0, "good");
    assert!(lib.resolve_next_excluding("good",&both).await.unwrap().is_none());
    assert_eq!(lib.resolve_next("other-collection").await.unwrap().unwrap().0, "id-1");
    assert_eq!(lib.resolve_next("missing").await.unwrap().unwrap().0, "good");
    call(&lib, "POST", "/api/queue/import", json!({
        "name":"Пропали", "asCollection":true, "items":[rows[1],rows[2]]
    })).await;
    lib.configure(json!({"loopMode":"all"})).await.unwrap();
    assert!(lib.resolve_next("good").await.unwrap().is_none());
}

#[tokio::test]
async fn rollback_keeps_phone_uploads_but_new_unreferenced_media_is_removed() {
    let dir = fixture();
    let folder = dir.path().join("uploads");
    fs::create_dir(&folder).unwrap();
    let original = folder.join("01234567-Старый клип.mp4");
    let new_file = folder.join("89abcdef-Новый клип.mp4");
    fs::write(&original, b"old media").unwrap();
    fs::write(&new_file, b"new media").unwrap();
    let row = |id: &str, path: &Path| json!({
        "id":id, "local":true, "sourceUrl":path, "duration":12, "probed":true,
        "hasVideo":true,"thumbnail":"https://img.example.org/image.jpg"
    });
    let groups = dir.path().join("collections");
    fs::create_dir(&groups).unwrap();
    let group = storage::id();
    profile(&dir, "collections/index.json", json!({"active":group,"order":[group]}));
    profile(&dir, &format!("collections/{group}.json"),
        json!({"id":group,"name":"Старый список","items":[row("saved",&original)]}));
    let lib = open(&dir);
    lib.set_broadcast_active(true);
    call(&lib, "POST", "/api/queue/import", json!([row("new",&new_file)])).await;
    call(&lib, "DELETE", "/api/queue", Value::Null).await;
    assert_eq!(fs::read(&original).unwrap(), b"old media");
    assert!(!new_file.try_exists().unwrap());
    assert!(lib.queue().is_empty());
    let saved = disk_value(dir.path().join(format!("recovery/0.62.x/collections/{group}.json")));
    assert_eq!(saved["items"][0]["sourceUrl"], json!(original));
    assert!(!dir.path().join("recovery/0.62.x/uploads").exists());
}

#[test]
fn flat_playlist_keeps_stable_pages_and_recovers_omitted_thumbnails() {
    let url = url::Url::parse("https://www.youtube.com/playlist?list=fixture").unwrap();
    let rows = sources::playlist(&json!({"entries":[
        {"id":"fixture123", "title":"One", "duration":12, "url":"https://cdn.example.org/file?expires=4",
            "thumbnail":"", "thumbnails":[{"url":"https://images.example.org/fixture.webp"},{}]},
        {"id":"fixture456", "title":"Two"},
        {}, null
    ]}), &url).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["sourceUrl"], "https://www.youtube.com/watch?v=fixture123");
    assert_eq!(rows[0]["thumbnail"], "https://images.example.org/fixture.webp");
    assert_eq!(rows[1]["sourceUrl"], "https://www.youtube.com/watch?v=fixture456");
    assert!(sources::playlist(&json!({"entries":[]}), &url).is_err());
    let single = sources::playlist(&json!({"title":"Single","url":"https://cdn.example.org/temporary"}), &url).unwrap();
    assert_eq!(single[0]["sourceUrl"], url.as_str());
}

#[test]
fn media_resolution_handles_missing_codec_hints_and_combined_or_split_variants() {
    let item = row(0);
    let source = "https://media.example.org/episode";
    let resolved = sources::format_media(&json!({"url":source,"duration":"123.5"}), &item).unwrap();
    assert_eq!(resolved["combinedUrl"], source);
    assert!(resolved["hasVideo"] == true && resolved["hasAudio"] == true);
    assert_eq!(resolved["duration"], 123.5);
    let audio = sources::format_media(&json!({"url":source,"acodec":"aac","vcodec":"none"}), &item).unwrap();
    assert!(audio["hasVideo"] == false && audio["hasAudio"] == true);
    let combined = sources::format_media(&json!({"requested_formats":[
        {"url":source,"vcodec":"h264","acodec":"aac"}
    ]}), &item).unwrap();
    assert_eq!(combined["combinedUrl"], source);
    assert!(combined["videoUrl"].is_null() && combined["audioUrl"].is_null());
    assert!(sources::format_media(&json!({"url":source,"acodec":"none","vcodec":"none"}), &item).is_err());
}

#[test]
fn public_metadata_never_leaks_signed_streams_or_replaces_user_fields() {
    let source = "https://example.invalid/watch";
    let blank = json!({"title":source,"sourceUrl":source,"thumbnail":"","duration":null});
    let data = json!({
        "title":"Episode", "duration":"70", "hasVideo":true,"hasAudio":true,
        "thumbnail":"https://img.example.org/image.jpg",
        "combinedUrl":"https://cdn.example.org/temporary", "headers":{"Referer":"synthetic"}
    });
    let changes = Value::Object(sources::supplement(&blank, &data));
    assert_eq!(changes["title"], "Episode");
    assert_eq!(changes["duration"].as_f64(), Some(70.));
    assert_eq!(changes["thumbnail"], "https://img.example.org/image.jpg");
    assert!(changes.get("headers").is_none());
    assert!(changes.get("combinedUrl").is_none());
    let saved = json!({"title":"My custom title", "duration":60, "thumbnail":"https://img.example.org/custom.png",
        "hasVideo":true,"hasAudio":true});
    assert!(sources::supplement(&saved, &data).is_empty());
}

#[test]
fn cache_scan_observes_cancellation_before_purging_or_moving_any_owned_files() {
    let root = fixture();
    let id = storage::id();
    let old = root.path().join(&id);
    fs::create_dir(&old).unwrap();
    fs::write(old.join("source.mp4"), [4u8; 2048]).unwrap();
    let mut entry = row(9);
    entry["id"] = json!(id);
    cache::scan_active(root.path().to_owned(), &json!({}), &[entry], |_| false, true, || true);
    assert!(old.join("source.mp4").is_file());
}

#[tokio::test]
async fn redundant_cache_scans_release_old_snapshots_and_publish_only_the_latest_scan() {
    let root = fixture();
    profile(&root, "queue.json", json!([row(1)]));
    let data = root.path().to_owned();
    let lib = std::thread::spawn(move || Library::open(data.clone(), data.join("tools")).unwrap()).join().unwrap();
    let snapshot = lib.snapshot();
    let mut changes = lib.subscribe();
    let references = Arc::strong_count(&snapshot);
    let slot = lib.0.scan.lock().await;
    let stale = lib.refresh_storage(false);
    let latest = lib.refresh_storage(false);
    assert_eq!(Arc::strong_count(&snapshot), references);
    tokio::time::timeout(Duration::from_secs(1), stale).await.unwrap().unwrap();
    assert!(changes.try_recv().is_err());
    drop(slot);
    latest.await.unwrap();
    assert!(changes.try_recv().is_ok());
    assert!(changes.try_recv().is_err());
    let key = cache::key(snapshot.queue[0]["sourceUrl"].as_str().unwrap());
    let dir = root.path().join("media-cache").join(&key);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("source.mp4"), [42u8;2048]).unwrap();
    let explicit = lib.refresh_storage(true);
    let after = lib.refresh_storage(false);
    explicit.await.unwrap();
    assert!(!dir.join("source.mp4").exists());
    after.await.unwrap();
    assert!(!lib.0.cache.lock().unwrap().disk.ready.contains(&key));
}

#[test]
fn interrupted_cache_migration_only_retries_an_empty_destination() {
    for occupied in [false, true] {
        let root = fixture();
        let id = storage::id();
        let old = root.path().join(&id);
        fs::create_dir(&old).unwrap();
        fs::write(old.join("source.mp4"), [4u8; 2048]).unwrap();
        let mut entry = row(3);
        entry["id"] = json!(id);
        let key = cache::key(entry["sourceUrl"].as_str().unwrap());
        let destination = root.path().join(&key);
        fs::create_dir(&destination).unwrap();
        if occupied { fs::write(destination.join("keep.txt"), b"user").unwrap(); }
        let disk = cache::scan(root.path().to_owned(), &json!({}), &[entry], &Default::default(), false);
        assert_eq!(disk.ready.contains(&key), !occupied);
        assert_eq!(old.join("source.mp4").exists(), occupied);
        assert_eq!(destination.join("source.mp4").is_file(), !occupied);
        if occupied { assert_eq!(fs::read(destination.join("keep.txt")).unwrap(), b"user"); }
    }
}

#[test]
fn migrating_a_uuid_cache_only_moves_the_owned_source_file() {
    let root = fixture();
    let id = storage::id();
    let old = root.path().join(&id);
    fs::create_dir(&old).unwrap();
    fs::write(old.join("source.mp4"), [4u8; 2048]).unwrap();
    fs::write(old.join("source.family.mp4"), b"keep original").unwrap();
    let mut entry = row(2);
    entry["id"] = json!(id);
    let key = cache::key(entry["sourceUrl"].as_str().unwrap());
    let disk = cache::scan(root.path().to_owned(), &json!({}), &[entry], &Default::default(), false);
    assert!(disk.ready.contains(&key));
    assert!(root.path().join(&key).join("source.mp4").is_file());
    assert!(!old.join("source.mp4").exists());
    assert_eq!(fs::read(old.join("source.family.mp4")).unwrap(), b"keep original");
    cache::scan(root.path().to_owned(), &json!({}), &[], &Default::default(), true);
    assert_eq!(fs::read(old.join("source.family.mp4")).unwrap(), b"keep original");
}

#[tokio::test]
async fn channel_samples_merge_inside_the_writer_without_replacing_server_settings() {
    let dir = fixture();
    let lib = open(&dir);
    lib.configure(json!({
        "servers": [{"id":"one","name":"Edited","channelKbps":{"future":36}},{"id":"two","name":"Unrelated"}],
        "tunnelSpeeds": {"future":550}
    })).await.unwrap();
    let save = |kind: &'static str, rate: u32| {
        let lib = lib.clone();
        async move {
            lib.save_measurements(move |config| {
                let mut servers = config["servers"].clone();
                servers[0]["channelKbps"][kind] = json!(rate);
                Some(json!({"servers":servers}))
            }).await.unwrap()
        }
    };
    assert_eq!(tokio::join!(save("direct", 12000), save("vpn", 4800)), (true, true));
    assert!(!save("direct", 12000).await);
    assert!(lib.save_measurements(|c| {
        let mut rates = c["tunnelSpeeds"].clone();
        rates["cloudflare"] = json!(7000);
        Some(json!({"tunnelSpeeds":rates}))
    }).await.unwrap());
    let saved = disk_value(dir.path().join("config.json"));
    assert_eq!(saved["servers"][0]["channelKbps"], json!({"future":36,"direct":12000,"vpn":4800}));
    assert_eq!(saved["tunnelSpeeds"], json!({"future":550,"cloudflare":7000}));
    assert_eq!(saved["servers"][1]["name"], "Unrelated");
    assert!(!lib.save_measurements(|_| None).await.unwrap());
    assert!(lib.save_measurements(|_| Some(json!({"servers":[]}))).await.is_err());
    assert!(lib.save_measurements(|_| Some(json!({"quality":"480p"}))).await.is_err());
    assert!(lib.save_measurements(|c| {
        let mut stale = c["servers"].clone();
        stale[0]["name"] = json!("Before rename");
        stale[0]["channelKbps"]["direct"] = json!(250);
        Some(json!({"servers":stale}))
    }).await.is_err());
    assert_eq!(disk_value(dir.path().join("config.json")), saved);
}
