//! Windows updates. Desktop control is exclusive to the local GPUI service.
//! Checking downloads only metadata. Binary transfer and handoff need a click.
mod activation;
mod bundle;
mod download;
mod install;
mod release;
mod trust;

pub use install::{InstallReport, Setup, install, install_report, setup};
pub(crate) use activation::await_trial_selection;

use anyhow::{Result, bail, ensure};
use release::Candidate;
use serde_json::{Value, json};
use std::{
    path::PathBuf, sync::{Arc, Mutex}, time::Duration,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

// Keep this as a byte array rather than a pointer: WinTrust must cover the
// actual bundle, and the loader parses the same span before starting the EXE.
#[cfg(windows)]
#[used]
#[unsafe(link_section = ".vrcast")]
static NATIVE_BUNDLE: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/native-bundle.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/native-bundle.bin"));

/// Call before initializing the UI. True means this invocation was a launcher.
pub fn startup() -> Result<bool> {
    #[cfg(windows)]
    std::hint::black_box(&NATIVE_BUNDLE);
    activation::startup()
}

/// Called from the successful GPUI window-open callback.
pub fn window_ready() { activation::window_ready(); }

struct State {
    status: Value,
    available: Option<Candidate>,
}

fn empty() -> Value {
    json!({"checked":false, "checking":false, "available":false, "version":"", "ready":false,
        "notes":"", "error":"", "percent":0,"doneMb":0,"totalMb":0,"assetSize":0,
        "installing":false,"swapReady":false})
}

struct Inner {
    data: PathBuf,
    journal: Option<Arc<crate::journal::Journal>>,
    source: Option<activation::Install>,
    state: Mutex<State>,
    operation: tokio::sync::Mutex<()>,
    changed: broadcast::Sender<()>,
    stop: CancellationToken,
}

impl Drop for Inner { fn drop(&mut self) { self.stop.cancel(); } }

#[derive(Clone)]
pub struct Updater(Arc<Inner>);

fn mb(n: u64) -> u64 { (n + 524288) / 1048576 }

impl Updater {
    pub fn new(data: PathBuf) -> Self {
        Self::with_journal(data, None)
    }

    pub(crate) fn with_journal(data: PathBuf, journal: Option<Arc<crate::journal::Journal>>) -> Self {
        activation::service_ready();
        let update = Self(Arc::new(Inner {
            data, journal, source: activation::update_source(),
            state:Mutex::new(State { status:empty(), available:None }),
            operation:tokio::sync::Mutex::new(()),
            changed:broadcast::channel(8).0,
            stop:CancellationToken::new(),
        }));
        if update.0.source.is_some() {
            let weak = Arc::downgrade(&update.0);
            let stop = update.0.stop.clone();
            tokio::spawn(async move {
                let mut delay = 8;
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                    }
                    let Some(inner) = weak.upgrade() else { return };
                    let update = Self(inner);
                    let status = update.status();
                    if status["swapReady"] == true { return; }
                    if delay == 8 && status["checked"] == true {
                        delay = if status["error"] == "" { 21600 } else { 600 };
                        continue;
                    }
                    let result = if status["available"] == true {
                        update.refresh_offer().await
                    } else {
                        update.request("POST", "/api/update/check", None).await.map(|_| ())
                    };
                    delay = if result.is_ok() { 21600 } else { 600 };
                }
            });
        }
        update
    }

    pub fn status(&self) -> Value { self.0.state.lock().unwrap().status.clone() }

    pub fn subscribe(&self) -> broadcast::Receiver<()> { self.0.changed.subscribe() }

    pub fn shutdown(&self) { self.0.stop.cancel(); }

    fn set(&self, edit: impl FnOnce(&mut State)) {
        let mut state = self.0.state.lock().unwrap();
        edit(&mut state);
        drop(state);
        let _ = self.0.changed.send(());
    }

    async fn discover(&self, client: &reqwest::Client) -> Result<()> {
        self.set(|s| {
            s.status["checking"] = true.into();
            s.status["error"] = "".into();
        });
        let result = tokio::select! {
            _ = self.0.stop.cancelled() => bail!("Приложение закрывается."),
            result = release::latest(client) => result?,
        };
        self.publish_listing(result);
        Ok(())
    }

    // A skipped or snoozed release must not stop discovery for the rest
    // of a long session. Keep the existing offer on a transient failure.
    async fn refresh_offer(&self) -> Result<()> {
        let _guard = self.0.operation.try_lock()?;
        if self.status()["swapReady"] == true { return Ok(()); }
        let client = release::client()?;
        let next = tokio::select! {
            _ = self.0.stop.cancelled() => return Ok(()),
            result = release::latest(&client) => result?,
        };
        let same = self.0.state.lock().unwrap().available.as_ref().zip(next.as_ref())
            .is_some_and(|(a,b)| a.version == b.version && a.sha256 == b.sha256 && a.notes == b.notes);
        if same {
            // Wake the otherwise idle UI to check the reminder deadline,
            // preserving the most recent install error and retry button.
            let _ = self.0.changed.send(());
        } else {
            self.publish_listing(next);
        }
        Ok(())
    }

    fn publish_listing(&self, result: Option<Candidate>) {
        // Never log a release body, download URL, local path or exception.
        if let Some(logs)=&self.0.journal {
            if result.is_some() {
                logs.info("обновление","UPD_AVAILABLE","Доступна новая версия");
            } else {
                logs.debug("обновление","UPD_NO_NEWER","Проверка завершена. Нового установщика нет");
            }
        }
        self.set(move |s| {
            s.status = empty();
            s.status["checked"] = true.into();
            if let Some(item) = &result {
                s.status["available"] = true.into();
                s.status["version"] = item.version.clone().into();
                s.status["notes"] = item.notes.clone().into();
                s.status["assetSize"] = item.length.into();
                s.status["totalMb"] = mb(item.length).into();
            }
            s.available = result;
        });
    }

    fn progress(&self, bytes: u64, total: u64) {
        let percent = (bytes * 100 / total).min(99);
        let done = mb(bytes);
        let mut state = self.0.state.lock().unwrap();
        if state.status["percent"] == percent && state.status["doneMb"] == done { return; }
        state.status["percent"] = percent.into();
        state.status["doneMb"] = done.into();
        drop(state);
        let _ = self.0.changed.send(());
    }

    async fn download(&self, client: &reqwest::Client, item: &Candidate) -> Result<PathBuf> {
        self.set(|s| {
            s.status["installing"] = true.into();
            s.status["error"] = "".into();
            s.status["percent"] = 0.into();
            s.status["doneMb"] = 0.into();
        });
        let path = tokio::select! {
            _ = self.0.stop.cancelled() => bail!("Приложение закрывается."),
            path = download::receive(client, &self.0.data, item, |n| self.progress(n, item.length)) => path?,
        };
        // The size and digest now match. Show verification while WinTrust
        // and the installer check the actual signed payload, before ready.
        self.set(|s| s.status["percent"] = 100.into());
        Ok(path)
    }

    async fn apply(&self, client: &reqwest::Client, installed: activation::Install, item: Candidate) -> Result<()> {
        let path = self.download(client, &item).await?;
        let stop = self.0.stop.clone();
        tokio::task::spawn_blocking(move || {
            ensure!(!stop.is_cancelled(), "Приложение закрывается.");
            installed.prepare(&path, &item)?;
            // This is the digest-specific staging copy, never the older
            // launcher's update file or any other content in this directory.
            let _ = std::fs::remove_file(path);
            anyhow::Ok(())
        }).await??;
        if let Some(logs)=&self.0.journal {
            logs.info("обновление","UPD_READY","Установщик проверен и готов к запуску");
        }
        self.set(|s| {
            s.status["percent"] = 100.into();
            s.status["ready"] = true.into();
            s.status["swapReady"] = true.into();
        });
        Ok(())
    }

    async fn action(&self, offer: Option<Candidate>) -> Result<Value> {
        let Some(installed) = self.0.source.clone() else {
            bail!("Автообновление доступно в установленной версии Windows.");
        };
        let client = release::client()?;
        let apply = offer.is_some();
        if let Some(item) = offer {
            self.apply(&client, installed, item).await?;
        } else {
            self.discover(&client).await?;
        }
        Ok(json!({"update":self.status(),"restart":apply}))
    }

    pub async fn request(&self, method: &str, path: &str, version: Option<&str>) -> Result<Value> {
        ensure!(method == "POST" && matches!(path, "/api/update/check" | "/api/update/apply"),
            "Неизвестная команда обновления.");
        ensure!(!self.0.stop.is_cancelled(), "Приложение закрывается.");
        let Ok(_guard) = self.0.operation.try_lock() else {
            bail!("Дождитесь окончания текущей проверки обновления.");
        };
        ensure!(self.status()["swapReady"] != true, "Обновление уже подготовлено.");
        // A periodic refresh can finish between a visible click and this
        // command. Never start downloading a different version on that click.
        let offer = if path == "/api/update/apply" {
            let candidate = self.0.state.lock().unwrap().available.clone();
            ensure!(candidate.as_ref().is_some_and(|v| Some(v.version.as_str()) == version),
                "Список обновлений изменился. Проверьте версию ещё раз.");
            candidate
        } else { None };
        let result = self.action(offer).await;
        if let Err(error) = &result {
            if let Some(logs)=&self.0.journal {
                if path == "/api/update/apply" {
                    logs.warn("обновление","UPD_INSTALL_FAILED","Не удалось подготовить обновление","");
                } else {
                    logs.debug("обновление","UPD_CHECK_FAILED","Не удалось проверить наличие новой версии");
                }
            }
            self.set(|s| {
                s.status["checked"] = true.into();
                for key in ["installing", "ready", "checking", "swapReady"] {
                    s.status[key] = false.into();
                }
                s.status["error"] = error.to_string().into();
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checks_are_disabled_in_development_and_offline_modes() {
        let dir = tempfile::tempdir().unwrap();
        let app = Updater::new(dir.path().to_path_buf());
        let mut events = app.subscribe();
        assert_eq!(app.status(), empty());
        assert!(app.request("POST", "/api/update/check", None).await.is_err());
        assert!(events.try_recv().is_ok());
        assert!(app.request("POST", "/api/update/apply", None).await.is_err());
        assert!(app.request("GET", "/api/update/check", None).await.is_err());
        assert!(app.request("POST", "/api/update/apply-script", None).await.is_err());
        assert_eq!(app.status()["installing"], false);
        assert_eq!(app.status()["swapReady"], false);
        assert!(!dir.path().join("update").exists());
        app.shutdown();
    }
}
