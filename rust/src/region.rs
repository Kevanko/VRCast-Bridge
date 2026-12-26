//! Native selection and a temporary, click-through capture outline. All
//! positions use the physical pixel coordinates consumed by the encoder.
//! Neither path captures the desktop or reads its pixels.

#[cfg(windows)]
#[path = "region/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "region/x11.rs"]
mod platform;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SHOW_OUTLINE: Duration = Duration::from_millis(2200);
const HIDE_DELAY: Duration = Duration::from_millis(180);
const SELECT_TIMEOUT: Duration = Duration::from_secs(180);
const MIN_SIZE: i32 = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Rect {
    fn new(x: i32, y: i32, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 { return None; }
        x.checked_add(width)?;
        y.checked_add(height)?;
        Some(Self { x, y, width, height })
    }

    fn from_row(row: &Value, fields: [&str; 4]) -> Option<Self> {
        let coord = |key: &str| {
            let value = &row[key];
            value.as_i64().and_then(|n| i32::try_from(n).ok())
                .or_else(|| value.as_str()?.parse().ok())
        };
        let [x, y, width, height] = fields;
        Self::new(coord(x)?, coord(y)?, coord(width)?, coord(height)?)
    }

    fn source(value: &Value) -> Option<Self> {
        Self::from_row(value, ["x", "y", "width", "height"])
    }

    fn right(self) -> i32 { self.x + self.width }
    fn bottom(self) -> i32 { self.y + self.height }

    fn union(self, other: Self) -> Option<Self> {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(x, y, self.right().max(other.right()).checked_sub(x)?,
            self.bottom().max(other.bottom()).checked_sub(y)?)
    }

    fn clipped(self, screen: Self) -> Option<Self> {
        let x = self.x.max(screen.x);
        let y = self.y.max(screen.y);
        Self::new(x, y, self.right().min(screen.right()).saturating_sub(x),
            self.bottom().min(screen.bottom()).saturating_sub(y))
    }

    fn local(self) -> Self { Self { x: 0, y: 0, ..self } }

    fn frame(self, thickness: i32) -> [Self; 4] {
        let w = thickness.min(self.width);
        let h = thickness.min(self.height);
        [
            Self { height: h, ..self },
            Self { y: self.bottom() - h, height: h, ..self },
            Self { width: w, ..self },
            Self { x: self.right() - w, width: w, ..self },
        ]
    }

    fn patch(self) -> Result<Value> {
        ensure!(self.width <= 7680 && self.height <= 4320
            && (-16384..=16384).contains(&self.x) && (-16384..=16384).contains(&self.y),
            "Эта область больше допустимой. Выберите область до 7680 × 4320.");
        Ok(json!({"captureMode":"region", "regionX":self.x, "regionY":self.y,
            "regionWidth":self.width, "regionHeight":self.height}))
    }
}

fn source(config: &Value, sources: &Value) -> Result<Rect> {
    let monitors = sources["monitors"].as_array().map(Vec::as_slice).unwrap_or_default();
    let target = match config["captureMode"].as_str().unwrap_or("monitor") {
        "window" => {
            let handle = config["captureWindowHandle"].as_str().filter(|s| !s.is_empty())
                .context("Сначала выберите окно.")?;
            let window = sources["windows"].as_array().into_iter().flatten()
                .find(|window| window["handle"] == handle).context("Выбранное окно закрыто.")?;
            ensure!(window["minimized"] != true, "Разверните выбранное окно.");
            Rect::source(window)
        }
        "region" => Rect::from_row(config, ["regionX", "regionY", "regionWidth", "regionHeight"]),
        "desktop" => {
            let mut rows = monitors.iter().filter_map(Rect::source);
            rows.next().and_then(|first| rows.try_fold(first, Rect::union))
        }
        "monitor" => {
            let id = config["captureMonitorId"].as_str().unwrap_or_default();
            let row = if id.is_empty() || id == "desktop" {
                monitors.iter().find(|monitor| monitor["primary"] == true).or(monitors.first())
            } else {
                monitors.iter().find(|monitor| monitor["id"] == id)
            };
            row.and_then(Rect::source)
        }
        _ => None,
    }.context("Сначала выберите доступный источник.")?;
    ensure!(target.width >= 32 && target.height >= 32, "Слишком маленькая область для подсветки.");
    Ok(target)
}

#[derive(Default)]
struct Drag {
    origin: Option<(i32, i32)>,
    selection: Option<Rect>,
}

impl Drag {
    fn start(&mut self, x: i32, y: i32) {
        self.origin = Some((x, y));
        self.selection = None;
    }

    fn update(&mut self, x: i32, y: i32, screen: Rect) -> bool {
        let Some((a, b)) = self.origin else { return false };
        let x = x.clamp(screen.x, screen.right());
        let y = y.clamp(screen.y, screen.bottom());
        let left = a.min(x);
        let top = b.min(y);
        let next = Rect::new(left, top, a.max(x).saturating_sub(left), b.max(y).saturating_sub(top))
            .and_then(|r| r.clipped(screen));
        if self.selection == next { return false; }
        self.selection = next;
        true
    }

    fn end(&mut self, x: i32, y: i32, screen: Rect) -> Option<Rect> {
        self.update(x, y, screen);
        self.origin.take()?;
        self.selection.filter(|r| r.width >= MIN_SIZE && r.height >= MIN_SIZE)
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Select,
    Outline(Rect),
}

impl Mode {
    fn selecting(self) -> bool { matches!(self, Self::Select) }
    fn timeout(self) -> Duration {
        if self.selecting() { SELECT_TIMEOUT } else { SHOW_OUTLINE }
    }
}

/// Test events are posted only to the fixture window. They cannot be requested
/// through the application or the network API.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Input {
    User,
    #[cfg(test)]
    Drag,
    #[cfg(test)]
    Escape,
    #[cfg(test)]
    AutoClose,
}

struct Active {
    id: u64,
    selecting: bool,
    stop: CancellationToken,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Operation(u64);

impl Drop for Operation {
    fn drop(&mut self) {
        let mut current = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().is_some_and(|active| active.id == self.0)
            && let Some(previous) = current.take()
        {
            previous.stop.cancel();
        }
    }
}

async fn overlay(mode: Mode) -> Result<Option<Rect>> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let stop = CancellationToken::new();
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _operation = {
        let mut current = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = current.as_ref() {
            if previous.selecting { bail!("Завершите выделение области или нажмите Esc."); }
            previous.stop.cancel();
        }
        *current = Some(Active { id, selecting: mode.selecting(), stop: stop.clone() });
        Operation(id)
    };
    let permit = SERIAL.lock().await;
    if stop.is_cancelled() { return Ok(None); }
    // Holding the permit on the worker prevents two native windows being
    // created at once, even when the calling future has been cancelled.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        platform::run(mode, stop, Input::User)
    }).await?
}

pub async fn highlight_source(config: &Value, sources: &Value) -> Result<()> {
    overlay(Mode::Outline(source(config, sources)?)).await?;
    Ok(())
}

pub async fn select_region() -> Result<Option<Value>> {
    overlay(Mode::Select).await?.map(Rect::patch).transpose()
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;
    pub(super) fn run(_: Mode, _: CancellationToken, _: Input) -> Result<Option<Rect>> {
        bail!("Выделение области доступно в Windows и Linux X11.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_matches_physical_monitors_regions_and_windows() {
        let data = json!({
            "monitors":[
                {"id":"left","x":-1920,"y":-120,"width":1920,"height":1080},
                {"id":"main","x":0,"y":0,"width":2560,"height":1440,"primary":true}],
            "windows":[
                {"handle":"22","x":-8,"y":20,"width":565,"height":441},
                {"handle":"10","x":0,"y":0,"width":100,"height":100,"minimized":true}]
        });
        assert_eq!(source(&json!({"captureMode":"desktop"}),&data).unwrap(), Rect::new(-1920,-120,4480,1560).unwrap());
        assert_eq!(source(&json!({"captureMode":"monitor"}),&data).unwrap().width, 2560);
        assert_eq!(source(&json!({"captureMode":"monitor","captureMonitorId":"left"}),&data).unwrap().x, -1920);
        assert_eq!(source(&json!({"captureMode":"window","captureWindowHandle":"22"}),&data).unwrap().x, -8);
        assert!(source(&json!({"captureMode":"window","captureWindowHandle":"10"}),&data).is_err());
        assert!(source(&json!({"captureMode":"window","captureWindowHandle":"99"}),&data).is_err());
        assert!(source(&json!({"captureMode":"monitor","captureMonitorId":"gone"}),&data).is_err());
        let rect = Rect::new(-300,123,1280,720).unwrap();
        assert_eq!(source(&rect.patch().unwrap(),&data).unwrap(), rect);
        assert!(Rect::new(i32::MAX,0,100,100).is_none());
    }

    #[test]
    fn reverse_drag_is_clipped_and_short_drags_cancel() {
        let screen = Rect::new(-1920,-100,4480,1540).unwrap();
        let mut drag = Drag::default();
        assert!(!drag.update(120,50,screen));
        drag.start(40,100);
        assert!(drag.update(-124,-300,screen));
        assert!(!drag.update(-124,-300,screen));
        assert_eq!(drag.end(-124,-300,screen), Rect::new(-124,-100,164,200));
        assert_eq!(drag.end(-124,-300,screen), None);
        drag.start(0,0);
        assert!(drag.end(64,63,screen).is_none());
        drag.start(64,64);
        assert_eq!(drag.end(0,0,screen), Rect::new(0,0,64,64));
    }

    #[test]
    fn outline_is_drawn_inside_the_target_even_when_fullscreen() {
        let area = Rect::new(0,0,1920,1080).unwrap();
        for edge in area.frame(3) { assert_eq!(edge.clipped(area), Some(edge)); }
        assert_eq!(area.frame(2)[3].right(), 1920);
        assert_eq!(area.frame(2)[1].bottom(), 1080);
        assert_eq!(Mode::Outline(area).timeout(), Duration::from_millis(2200));
    }

    #[test]
    #[ignore = "CI-only native overlay on an isolated Windows desktop or Xvfb"]
    fn native_overlay_lifecycle() {
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let result = platform::run(Mode::Select, CancellationToken::new(), Input::Drag).unwrap().unwrap();
        assert_eq!((result.width, result.height), (144, 96));
        assert!(platform::run(Mode::Select, CancellationToken::new(), Input::Escape).unwrap().is_none());
        assert!(platform::run(Mode::Outline(result), CancellationToken::new(), Input::AutoClose).unwrap().is_none());
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(platform::run(Mode::Select, stop, Input::User).unwrap().is_none());
    }
}
