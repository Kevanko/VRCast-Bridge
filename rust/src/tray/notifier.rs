//! StatusNotifierItem and the small DBusMenu used by the Linux desktop.
//! Follow service-owner changes rather than polling the session bus.
use super::{Event, Live};
use anyhow::Result;
use async_channel::Sender;
use futures_util::StreamExt;
use std::{collections::HashMap, sync::{Arc, atomic::{AtomicBool, Ordering}}};
use zbus::{Connection, Proxy, connection::Builder, zvariant::{OwnedObjectPath, OwnedValue, Str, Structure}};

const ITEM: &str = "/StatusNotifierItem";
const MENU: &str = "/MenuBar";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const TITLE: &str = "VRCast Bridge";
const SHOW: i32 = 1;
const STOP: i32 = 2;
const SEPARATOR: i32 = 3;
const EXIT: i32 = 4;
const IDS: [i32; 4] = [SHOW, STOP, SEPARATOR, EXIT];

type Pixels = Vec<(i32, i32, Vec<u8>)>;
type Properties = HashMap<String, OwnedValue>;
type Node = (i32, Properties, Vec<OwnedValue>);

fn icon() -> Pixels {
    let png = include_bytes!("../../../launcher/assets/vrcast-icon.png");
    let Ok(icon) = image::load_from_memory(png) else { return vec![] };
    [22u32, 32, 48, 64].into_iter().map(|size| {
        let rgba = icon.resize_exact(size, size, image::imageops::FilterType::Triangle).into_rgba8();
        let mut bytes = rgba.into_raw();
        for p in bytes.chunks_exact_mut(4) { p.rotate_right(1); } // ARGB, network byte order
        (size as i32, size as i32, bytes)
    }).collect()
}

struct Item {
    events: Sender<Event>,
    pixels: Pixels,
    xid: u32,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str { "ApplicationStatus" }
    #[zbus(property)]
    fn id(&self) -> &str { "vrcast-bridge" }
    #[zbus(property)]
    fn title(&self) -> &str { TITLE }
    #[zbus(property)]
    fn status(&self) -> &str { "Active" }
    #[zbus(property)]
    fn window_id(&self) -> u32 { self.xid }
    #[zbus(property)]
    fn icon_name(&self) -> &str { "" }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Pixels { self.pixels.clone() }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool { false }
    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath { MENU.try_into().expect("static DBus menu path") }
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Pixels, String, String) {
        (String::new(), vec![], TITLE.to_owned(), String::new())
    }

    fn activate(&self, _x: i32, _y: i32) { let _ = self.events.try_send(Event::Show); }
    fn secondary_activate(&self, _x: i32, _y: i32) { let _ = self.events.try_send(Event::Show); }
    fn context_menu(&self, _x: i32, _y: i32) {
        // A host without DBusMenu support still gets a usable application.
        let _ = self.events.try_send(Event::Show);
    }
    fn scroll(&self, _delta: i32, _orientation: &str) {}
}

struct Menu { live: Live, events: Sender<Event> }

fn text(s: &'static str) -> OwnedValue { OwnedValue::from(Str::from(s)) }

fn node(id: i32, running: bool, names: &[String]) -> Properties {
    let mut values = Properties::new();
    if id == 0 {
        values.insert("children-display".into(), text("submenu"));
    } else if id == SEPARATOR {
        values.insert("type".into(), text("separator"));
    } else {
        let label = match id { SHOW => "Открыть", STOP => "Остановить эфир", EXIT => "Выйти", _ => "" };
        values.insert("label".into(), text(label));
        values.insert("enabled".into(), OwnedValue::from(id != STOP || running));
    }
    values.insert("visible".into(), true.into());
    if !names.is_empty() { values.retain(|name, _| names.contains(name)); }
    values
}

impl Menu {
    fn running(&self) -> bool { self.live.state().is_some_and(|s| s.running) }
    fn clicked(&self, id: i32, kind: &str) {
        if kind != "clicked" { return; }
        let action = match id {
            SHOW => Event::Show,
            STOP if self.running() => Event::Stop,
            EXIT => Event::Quit,
            _ => return,
        };
        let _ = self.events.try_send(action);
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 { 3 }
    #[zbus(property)]
    fn text_direction(&self) -> &str { "ltr" }
    #[zbus(property)]
    fn status(&self) -> &str { "normal" }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> { vec![] }

    fn get_layout(&self, parent_id: i32, recursion_depth: i32, property_names: Vec<String>)
        -> zbus::fdo::Result<(u32, Node)> {
        let running = self.running();
        let mut children = vec![];
        if parent_id == 0 && recursion_depth != 0 {
            for id in IDS {
                let child: Node = (id, node(id, running, &property_names), vec![]);
                children.push(OwnedValue::try_from(Structure::from(child))
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?);
            }
        }
        Ok((1 + u32::from(running), (parent_id, node(parent_id, running, &property_names), children)))
    }

    fn get_group_properties(&self, ids: Vec<i32>, property_names: Vec<String>) -> Vec<(i32, Properties)> {
        let running = self.running();
        std::iter::once(0).chain(IDS).filter(|id| ids.is_empty() || ids.contains(id))
            .map(|id| (id, node(id, running, &property_names))).collect()
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        node(id, self.running(), &[]).remove(name)
            .ok_or_else(|| zbus::fdo::Error::UnknownProperty(name.to_owned()))
    }

    fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
        self.clicked(id, event_id);
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let mut unknown = vec![];
        for (id, name, _, _) in events {
            if IDS.contains(&id) { self.clicked(id, &name); }
            else { unknown.push(id); }
        }
        unknown
    }

    // Fetch fresh enabled flags when opening the menu. The encoder can be
    // controlled from a phone without waking the hidden GPUI window.
    fn about_to_show(&self, id: i32) -> bool { id == 0 }
    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        ids.into_iter().partition(|id| *id == 0)
    }
}

struct Availability {
    ready: Arc<AtomicBool>,
    events: Sender<Event>,
}

impl Availability {
    fn update(&self, active: bool) {
        if self.ready.swap(active, Ordering::AcqRel) && !active {
            let _ = self.events.force_send(Event::Lost);
        }
    }
}

impl Drop for Availability {
    fn drop(&mut self) { self.update(false); }
}

async fn serve(builder: Builder<'_>, live: Live, events: Sender<Event>, xid: u32) -> Result<Connection> {
    Ok(builder.serve_at(ITEM, Item { pixels:icon(), events:events.clone(), xid })?
        .serve_at(MENU, Menu { live, events })?.build().await?)
}

async fn watch(connection: &Connection, available: Availability) -> Result<()> {
    // Some shells announce a host change only via the two StatusNotifier
    // signals. A cached Properties.Get would retain a disappeared panel.
    let watcher: Proxy<'_> = zbus::proxy::Builder::new(connection)
        .destination(WATCHER)?.path(WATCHER_PATH)?.interface(WATCHER)?
        .cache_properties(zbus::proxy::CacheProperties::No).build().await?;
    let mut owner = watcher.receive_owner_changed().await?;
    let mut enabled = watcher.receive_signal("StatusNotifierHostRegistered").await?;
    let mut disabled = watcher.receive_signal("StatusNotifierHostUnregistered").await?;
    let mut registered = false;
    loop {
        if !registered {
            registered = watcher.call_method("RegisterStatusNotifierItem", &(ITEM,)).await.is_ok();
        }
        let active = registered && watcher.get_property::<bool>("IsStatusNotifierHostRegistered")
            .await.unwrap_or(false);
        available.update(active);
        tokio::select! {
            result = owner.next() => {
                if result.is_none() { break; }
                registered = false;
                available.update(false);
            }
            result = enabled.next() => if result.is_none() { break; },
            result = disabled.next() => {
                if result.is_none() { break; }
                available.update(false);
            }
        }
    }
    Ok(())
}

pub(super) async fn listen(live: Live, events: Sender<Event>, ready: Arc<AtomicBool>, xid: u32) {
    let Ok(bus) = Builder::session() else { return };
    let Ok(connection) = serve(bus, live, events.clone(), xid).await else { return };
    let _ = watch(&connection, Availability { ready, events }).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, time::Duration};
    use tokio::{io::{AsyncBufReadExt, BufReader}, process::Command, time::timeout};

    #[test]
    fn menu_is_read_only_until_clicked_and_stop_requires_a_live_stream() {
        let (events, rx) = async_channel::bounded(8);
        let menu = Menu { events, live:Live::default() };
        menu.clicked(STOP, "clicked");
        menu.clicked(EXIT, "hovered");
        assert!(rx.try_recv().is_err());
        assert_eq!(bool::try_from(node(STOP, false, &[]).remove("enabled").unwrap()).unwrap(), false);
        assert!(bool::try_from(node(STOP, true, &[]).remove("enabled").unwrap()).unwrap());
        menu.clicked(SHOW, "clicked");
        menu.clicked(EXIT, "clicked");
        assert!(matches!(rx.try_recv(), Ok(Event::Show)));
        assert!(matches!(rx.try_recv(), Ok(Event::Quit)));
        assert!(icon().iter().all(|(w,h,p)| p.len() == (*w * *h * 4) as usize));
    }

    struct Watcher {
        items: Sender<String>,
        host: Arc<AtomicBool>,
        reads: Sender<bool>,
    }
    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            let present = self.host.load(Ordering::Acquire);
            let _ = self.reads.try_send(present);
            present
        }
        fn register_status_notifier_item(&self, service: &str) {
            let _ = self.items.try_send(service.to_owned());
        }
    }

    async fn exercise(address: &str) -> Result<()> {
        let (items, registered) = async_channel::bounded(2);
        let (reads, observed) = async_channel::bounded(4);
        let host = Arc::new(AtomicBool::new(true));
        let desktop = Builder::address(address)?.name(WATCHER)?
            .serve_at(WATCHER_PATH, Watcher { items, reads, host:host.clone() })?.build().await?;
        let (commands, rx) = async_channel::bounded(8);
        let active = Arc::new(AtomicBool::new(false));
        let state = Availability { ready:active.clone(), events:commands.clone() };
        let app = serve(Builder::address(address)?, Live::default(), commands, 42).await?;
        let unique = app.unique_name().unwrap().to_string();
        let observer = tokio::spawn(async move { watch(&app, state).await });
        assert_eq!(registered.recv().await?, ITEM);
        assert!(observed.recv().await?);
        let item = Proxy::new(&desktop, unique.as_str(), ITEM, "org.kde.StatusNotifierItem").await?;
        assert_eq!(item.get_property::<String>("Title").await?, TITLE);
        assert_eq!(item.get_property::<OwnedObjectPath>("Menu").await?.as_str(), MENU);
        let pixels = item.get_property::<Pixels>("IconPixmap").await?;
        assert_eq!(pixels.len(), 4);
        item.call_method("Activate", &(0i32, 0i32)).await?;
        assert!(matches!(rx.recv().await?, Event::Show));
        let menu = Proxy::new(&desktop, unique.as_str(), MENU, "com.canonical.dbusmenu").await?;
        let (_, (_, _, children)): (u32, Node) = menu.call("GetLayout", &(0i32, -1i32, Vec::<String>::new())).await?;
        assert_eq!(children.len(), 4);
        for id in [STOP, SHOW, EXIT] {
            menu.call_method("Event", &(id, "clicked", OwnedValue::from(false), 0u32)).await?;
        }
        assert!(matches!(rx.recv().await?, Event::Show));
        assert!(matches!(rx.recv().await?, Event::Quit));
        assert!(active.load(Ordering::Acquire));
        host.store(false, Ordering::Release);
        desktop.emit_signal(None::<&str>, WATCHER_PATH, WATCHER,
            "StatusNotifierHostUnregistered", &()).await?;
        assert!(matches!(rx.recv().await?, Event::Lost));
        assert!(!observed.recv().await?);
        assert!(!active.load(Ordering::Acquire));
        host.store(true, Ordering::Release);
        desktop.emit_signal(None::<&str>, WATCHER_PATH, WATCHER,
            "StatusNotifierHostRegistered", &()).await?;
        assert!(observed.recv().await?);
        while !active.load(Ordering::Acquire) { tokio::task::yield_now().await; }
        assert!(registered.try_recv().is_err(), "duplicate item on panel restart");
        drop(menu);
        drop(item);
        desktop.close().await?;
        assert!(matches!(rx.recv().await?, Event::Lost));
        assert!(!active.load(Ordering::Acquire));
        observer.abort();
        Ok(())
    }

    #[tokio::test]
    async fn isolated_session_bus_registers_menu_and_reveals_window_after_shell_exit() -> Result<()> {
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
            || std::env::var("VRCAST_OFFLINE").as_deref() != Ok("1") { return Ok(()); }
        let dir = tempfile::tempdir()?;
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .arg(format!("--address=unix:path={}", dir.path().join("tray.sock").display()))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
        let mut lines = BufReader::new(bus.stdout.take().unwrap()).lines();
        let address = timeout(Duration::from_secs(3), lines.next_line()).await??.unwrap();
        let result = timeout(Duration::from_secs(10), exercise(&address)).await;
        let _ = bus.kill().await;
        let _ = bus.wait().await;
        result?
    }
}
