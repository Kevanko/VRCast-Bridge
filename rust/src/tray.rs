//! Single-instance launch and shell integration. No timer inspects window
//! visibility or stream state. A menu or close event reads a fresh snapshot.
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod notifier;

use anyhow::Result;
use gpui::{Context, Window};
use std::sync::{Arc, OnceLock};
use vrcast_bridge::service::Service;

#[derive(Clone, Default)]
pub struct Live(Arc<OnceLock<Service>>);

impl Live {
    pub fn connect(&self, service: &Service) {
        let _ = self.0.set(service.clone());
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn state(&self) -> Option<Playback> {
        let service = self.0.get()?;
        Some(Playback {
            running: service.engine().status()["running"] == true,
            close_to_tray: service.library().with_config(|config| config["closeToTray"] != false),
        })
    }
}

#[cfg(any(test, windows, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Playback {
    running: bool,
    close_to_tray: bool,
}

#[cfg(any(test, windows, target_os = "linux"))]
#[derive(PartialEq, Eq, Debug)]
enum Close { Hide, Confirm, Quit }

#[cfg(any(test, windows, target_os = "linux"))]
fn close(playback: Option<Playback>, icon: bool, exit_requested: bool, system: bool) -> Close {
    if system { return Close::Quit; }
    match playback {
        Some(p) if !exit_requested && icon && p.close_to_tray => Close::Hide,
        Some(p) if p.running => Close::Confirm,
        _ => Close::Quit,
    }
}

pub struct Instance {
    #[cfg(windows)]
    _owner: Option<windows::Instance>,
    #[cfg(target_os = "linux")]
    _owner: Option<linux::Instance>,
}

fn disabled() -> bool {
    // The full Windows VM test opts in only for the disposable, validated
    // profile. Render-only captures and regular offline builds stay isolated.
    #[cfg(all(feature="qa",windows,not(test)))]
    if std::env::args_os().any(|arg|arg=="--pipeline-probe")
        && std::env::var("VRCAST_QA_TRAY").as_deref()==Ok("1")
        && crate::probe::require_disposable_profile().is_ok(){
        return false;
    }
    cfg!(any(test, feature = "qa")) || std::env::var("VRCAST_OFFLINE").as_deref() == Ok("1")
}

pub fn instance() -> Result<Option<Instance>> {
    #[cfg(windows)]
    let owner = if disabled() { None } else {
        let Some(guard) = windows::claim()? else { return Ok(None) };
        Some(guard)
    };
    #[cfg(target_os = "linux")]
    let owner = if disabled() { None } else {
        let Some(guard) = linux::claim()? else { return Ok(None) };
        Some(guard)
    };
    Ok(Some(Instance {
        #[cfg(any(windows, target_os = "linux"))]
        _owner: owner,
    }))
}

pub struct Tray {
    #[cfg(windows)]
    native: windows::Tray,
    #[cfg(target_os = "linux")]
    native: linux::Tray,
}

#[derive(Clone, Copy)]
enum Event {
    Show,
    #[cfg(any(windows, target_os = "linux"))]
    Visibility,
    #[cfg(target_os = "linux")]
    Lost,
    #[cfg(any(windows, target_os = "linux"))]
    Stop,
    #[cfg(any(windows, target_os = "linux"))]
    Quit,
}

impl Tray {
    pub fn attach(w: &mut Window, cx: &mut Context<crate::Bridge>, live: Live) -> Option<Self> {
        if disabled() { return None; }
        #[cfg(windows)]
        let (native, rx) = windows::attach(w, live)?;
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = live;
        #[cfg(target_os = "linux")]
        let (native, rx) = linux::attach(w, cx, live)?;
        #[cfg(not(any(windows, target_os = "linux")))]
        let rx: async_channel::Receiver<Event> = async_channel::bounded(1).1;
        cx.spawn_in(w, async move |weak, cx| {
            while let Ok(event) = rx.recv().await {
                let result = cx.update(|window, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        match event {
                            Event::Show => {
                                #[cfg(target_os = "linux")]
                                if let Some(tray) = &view.tray { tray.native.open(window); }
                                #[cfg(not(target_os = "linux"))]
                                window.activate_window();
                                view.push_view(window, cx);
                                cx.notify();
                            }
                            #[cfg(any(windows, target_os = "linux"))]
                            Event::Visibility => view.push_view(window, cx),
                            #[cfg(any(windows, target_os = "linux"))]
                            Event::Stop => view.request("POST", "/api/stop", serde_json::json!({})),
                            #[cfg(windows)]
                            Event::Quit => cx.quit(),
                            #[cfg(target_os = "linux")]
                            Event::Quit => {
                                if let Some(tray) = &view.tray { tray.native.quit(window,cx); }
                            }
                            #[cfg(target_os = "linux")]
                            Event::Lost => {
                                if let Some(tray) = &view.tray && tray.native.hidden() {
                                    tray.native.open(window);
                                    view.push_view(window,cx);
                                    cx.notify();
                                }
                            }
                        }
                    });
                });
                if result.is_err() { break; }
            }
        }).detach();
        Some(Self {
            #[cfg(any(windows, target_os = "linux"))]
            native,
        })
    }

    pub fn hidden(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        return self.native.hidden();
        #[cfg(not(any(windows, target_os = "linux")))]
        false
    }

    #[cfg(all(windows,feature="qa"))]
    pub fn icon_present(&self)->bool{self.native.icon_present()}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_working_tray_may_hide_the_window_and_only_running_exits_prompt() {
        for running in [false, true] {
            for close_to_tray in [false, true] {
                let state = Some(Playback { running, close_to_tray });
                let quitting = if running { Close::Confirm } else { Close::Quit };
                assert_eq!(close(state, true, true, false), quitting);
                assert_eq!(close(state, false, false, false), quitting);
                assert_eq!(close(state, true, false, true), Close::Quit);
                if close_to_tray { assert_eq!(close(state, true, false, false), Close::Hide); }
                else { assert_eq!(close(state, true, false, false), quitting); }
            }
        }
        assert_eq!(close(None, true, false, false), Close::Quit);
    }
}
