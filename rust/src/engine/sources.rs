//! Native display and window enumeration. No PowerShell or per-window xprop
//! processes. Device discovery runs only when opening the capture picker.

use anyhow::Result;
use serde_json::{Value, json};

use super::ffmpeg::Tools;

pub(super) async fn monitors() -> Result<Vec<Value>> {
    tokio::task::spawn_blocking(platform::monitors).await?
}

pub(super) async fn windows() -> Result<Vec<Value>> {
    let mut list = tokio::task::spawn_blocking(platform::windows).await??;
    list.sort_by(|a, b| a["title"].as_str().cmp(&b["title"].as_str()));
    Ok(list)
}

#[cfg(windows)]
pub(super) fn window_state(handle: u64, pid: Option<u64>) -> super::screen::Visibility {
    platform::window_state(handle,pid)
}

pub(super) async fn list(tools: &Tools) -> Result<Value> {
    let (windows, monitors, audio) = tokio::join!(windows(), monitors(), platform::audio(tools));
    let (sources, sinks) = audio;
    Ok(json!({
        "windows": windows.unwrap_or_default(), "monitors": monitors.unwrap_or_default(),
        "audioDevices": sources, "audioOutputs": sinks,
    }))
}

#[cfg(windows)]
mod platform {
    use std::{ffi::c_void, mem::size_of, path::Path, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        },
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        UI::WindowsAndMessaging::{
            EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowDisplayAffinity,
            GetWindowThreadProcessId, GetWindowLongW, GWL_EXSTYLE, IsIconic, IsWindowVisible,
            WS_EX_TOOLWINDOW, WS_EX_APPWINDOW,
        },
    };

    use super::*;
    use super::super::ffmpeg::{collect, command};

    unsafe extern "system" fn monitor_callback(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: EnumDisplayMonitors supplies a valid handle and executes the
        // callback synchronously while the result vector is exclusively borrowed.
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) } != 0 {
            let rect = info.monitorInfo.rcMonitor;
            let primary = info.monitorInfo.dwFlags & 1 != 0;
            let name = String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0').to_owned();
            let list = unsafe { &mut *(data as *mut Vec<Value>) };
            list.push(json!({
                "id":name,"name": if primary { "Основной монитор" } else { &name },
                "primary":primary, "x":rect.left, "y":rect.top,
                "width":rect.right.saturating_sub(rect.left), "height":rect.bottom.saturating_sub(rect.top)
            }));
        }
        1
    }

    pub fn monitors() -> Result<Vec<Value>> {
        let mut list: Vec<Value> = Vec::new();
        // SAFETY: The callback sees only the live, local vector above.
        unsafe { EnumDisplayMonitors(ptr::null_mut(), ptr::null(), Some(monitor_callback), ptr::addr_of_mut!(list) as LPARAM); }
        Ok(list)
    }

    fn process_name(pid: u32) -> String {
        // SAFETY: Query only the executable name and close the handle on all paths.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() { return String::new(); }
            let mut buf = [0; 1024];
            let mut length = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut length);
            CloseHandle(process);
            if ok == 0 { return String::new(); }
            let path = String::from_utf16_lossy(&buf[..length as usize]);
            Path::new(&path).file_stem().unwrap_or_default().to_string_lossy().into_owned()
        }
    }

    pub fn window_state(handle: u64, expected_pid: Option<u64>) -> super::super::screen::Visibility {
        use super::super::screen::Visibility;
        let window = handle as HWND;
        let mut pid = 0;
        let mut affinity = 0;
        let mut cloaked = 0_u32;
        // SAFETY: HWND is a borrowed identifier. All queries are synchronous.
        // Monitoring one source never walks every process or reads its title.
        unsafe {
            if GetWindowThreadProcessId(window, &mut pid) == 0
                || expected_pid.is_some_and(|expected| expected != u64::from(pid))
                || (GetWindowDisplayAffinity(window,&mut affinity) != 0 && affinity != 0)
            { return Visibility::Missing; }
            if IsIconic(window) != 0 { return Visibility::Minimized; }
            let style = GetWindowLongW(window,GWL_EXSTYLE) as u32;
            if style & WS_EX_TOOLWINDOW != 0 && style & WS_EX_APPWINDOW == 0 {
                return Visibility::Missing;
            }
            DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, ptr::addr_of_mut!(cloaked).cast::<c_void>(), 4);
            if IsWindowVisible(window) == 0 || cloaked != 0 { return Visibility::Missing; }
        }
        Visibility::Visible
    }

    unsafe extern "system" fn window_callback(window: HWND, data: LPARAM) -> i32 {
        // SAFETY: Win32 supplies the window handle. Every out pointer belongs
        // to the current callback and every API is checked before use.
        unsafe {
            let state = window_state(window as u64,None);
            if state == super::super::screen::Visibility::Missing { return 1; }
            let minimized = state == super::super::screen::Visibility::Minimized;
            let len = GetWindowTextLengthW(window).clamp(0, 4095);
            if len == 0 { return 1; }
            let mut title = vec![0; len as usize + 1];
            let n = GetWindowTextW(window, title.as_mut_ptr(), len + 1);
            if n <= 0 { return 1; }
            let title = String::from_utf16_lossy(&title[..n as usize]);
            let mut rect = RECT::default();
            if GetWindowRect(window, &mut rect) == 0 { return 1; }
            let width = rect.right.saturating_sub(rect.left);
            let height = rect.bottom.saturating_sub(rect.top);
            if !minimized && (width < 16 || height < 16) { return 1; }
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            let process = process_name(pid);
            if matches!(process.to_ascii_lowercase().as_str(),
                "dwm" | "csrss" | "winlogon" | "textinputhost" | "shellexperiencehost" | "searchhost") { return 1; }
            let list = &mut *(data as *mut Vec<Value>);
            list.push(json!({
                "id":pid,"pid":pid,"handle":(window as usize).to_string(),"title":title,"process":process,
                "minimized":minimized,"x":rect.left,"y":rect.top,"width":width,"height":height,"icon":""
            }));
        }
        1
    }

    pub fn windows() -> Result<Vec<Value>> {
        let mut list: Vec<Value> = Vec::new();
        // SAFETY: EnumWindows runs the callback before returning to this frame.
        unsafe { EnumWindows(Some(window_callback), ptr::addr_of_mut!(list) as LPARAM); }
        Ok(list)
    }

    pub async fn audio(tools: &Tools) -> (Vec<String>, Vec<Value>) {
        let mut inputs = tools.ffmpeg();
        inputs.args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]);
        let mut outputs = command(tools.path("VRCast.AudioCapture"));
        outputs.arg("--list-devices");
        let (inputs, outputs) = tokio::join!(collect(inputs, None, 8), collect(outputs, None, 8));
        let mut devices = Vec::new();
        if let Ok(result) = inputs {
            for line in String::from_utf8_lossy(&result.stderr).lines() {
                if let Some((_, rest)) = line.split_once("] \"")
                    && let Some((device, _)) = rest.split_once("\" (audio)")
                    && !devices.iter().any(|d| d == device)
                { devices.push(device.to_owned()); }
            }
        }
        let outputs = outputs.ok().and_then(|r| serde_json::from_slice(&r.stdout).ok()).unwrap_or_default();
        (devices, outputs)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs;

    use x11rb::{
        connection::Connection,
        protocol::{
            randr::ConnectionExt as _,
            xproto::{AtomEnum, ConnectionExt as _, GetPropertyReply, MapState},
        },
    };

    use super::*;
    use super::super::ffmpeg::{collect, command};

    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            _NET_CLIENT_LIST, _NET_WM_NAME, _NET_WM_PID, _NET_WM_STATE,
            _NET_WM_STATE_HIDDEN, _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_DESKTOP,
            _NET_WM_WINDOW_TYPE_DOCK,
        }
    }

    pub fn monitors() -> Result<Vec<Value>> {
        let (conn, screen) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen];
        let mut list = Vec::new();
        if let Ok(cookie) = conn.randr_get_monitors(screen.root, true)
            && let Ok(reply) = cookie.reply()
        {
            for m in reply.monitors {
                let name = String::from_utf8_lossy(&conn.get_atom_name(m.name)?.reply()?.name).into_owned();
                list.push(json!({
                    "id":name, "name": if m.primary { "Основной монитор" } else { &name },
                    "primary":m.primary,"x":m.x,"y":m.y,"width":m.width,"height":m.height
                }));
            }
        }
        if list.is_empty() {
            list.push(json!({
                "id":"desktop","name":"Весь экран","primary":true,"x":0,"y":0,
                "width":screen.width_in_pixels,"height":screen.height_in_pixels
            }));
        } else if !list.iter().any(|m| m["primary"] == true) {
            list[0]["primary"] = json!(true);
        }
        Ok(list)
    }

    pub fn windows() -> Result<Vec<Value>> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?.reply()?;
        let prop = |id, key| -> Option<GetPropertyReply> {
            conn.get_property(false, id, key, AtomEnum::ANY, 0, 4096).ok()?.reply().ok()
        };
        let mut ids: Vec<_> = prop(root, atoms._NET_CLIENT_LIST)
            .map(|r| r.value32().into_iter().flatten().collect()).unwrap_or_default();
        if ids.is_empty() { ids = conn.query_tree(root)?.reply()?.children; }
        let mut list = Vec::new();
        for id in ids {
            let name = |key| prop(id, key).map(|p| String::from_utf8_lossy(&p.value).trim_end_matches('\0').to_owned()).unwrap_or_default();
            let mut title = name(atoms._NET_WM_NAME);
            if title.is_empty() { title = name(AtomEnum::WM_NAME.into()); }
            if title.is_empty() { continue; }
            let Some(rect) = conn.get_geometry(id).ok().and_then(|c| c.reply().ok()) else { continue; };
            let Some(origin) = conn.translate_coordinates(id, root, 0, 0).ok().and_then(|c| c.reply().ok()) else { continue; };
            let has = |key, value| prop(id, key).is_some_and(|p| p.value32().into_iter().flatten().any(|v| v == value));
            if has(atoms._NET_WM_WINDOW_TYPE, atoms._NET_WM_WINDOW_TYPE_DESKTOP)
                || has(atoms._NET_WM_WINDOW_TYPE, atoms._NET_WM_WINDOW_TYPE_DOCK) { continue; }
            let hidden = has(atoms._NET_WM_STATE, atoms._NET_WM_STATE_HIDDEN)
                || conn.get_window_attributes(id).ok().and_then(|c| c.reply().ok()).is_some_and(|a| a.map_state == MapState::UNMAPPED);
            if !hidden && (rect.width < 16 || rect.height < 16) { continue; }
            let pid = prop(id, atoms._NET_WM_PID).and_then(|p| p.value32()?.next()).unwrap_or_default();
            let process = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_else(|_| name(AtomEnum::WM_CLASS.into()));
            list.push(json!({
                "id":pid,"pid":pid,"handle":id.to_string(),"process":process.trim().rsplit('\0').next().unwrap_or_default(),
                "title":title,"minimized":hidden,"x":origin.dst_x,"y":origin.dst_y,
                "width":rect.width,"height":rect.height,"icon":""
            }));
        }
        Ok(list)
    }

    async fn output(name: &str, args: &[&str]) -> Option<String> {
        let mut cmd = command(name);
        cmd.args(args);
        let o = collect(cmd, None, 5).await.ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    pub async fn audio(_: &Tools) -> (Vec<String>, Vec<Value>) {
        if let Some(text) = output("pw-dump", &[]).await
            && let Ok(entries) = serde_json::from_str::<Vec<Value>>(&text)
        {
            let default = entries.iter().filter_map(|v| v["metadata"].as_array()).flatten()
                .find(|m| m["key"] == "default.audio.sink").and_then(|m| m["value"]["name"].as_str());
            let mut devices = Vec::new();
            let mut speakers = Vec::new();
            for entry in &entries {
                let props = &entry["info"]["props"];
                let Some(id) = props["node.name"].as_str() else { continue; };
                match props["media.class"].as_str() {
                    Some("Audio/Source") => devices.push(id.to_owned()),
                    Some("Audio/Sink") => speakers.push(json!({
                        "id":id, "name":props["node.description"].as_str().or(props["node.nick"].as_str()).unwrap_or(id),
                        "isDefault":default == Some(id)
                    })),
                    _ => {}
                }
            }
            return (devices, speakers);
        }
        let (devices, speakers) = tokio::join!(
            output("pactl", &["list", "short", "sources"]),
            output("pactl", &["list", "short", "sinks"])
        );
        let parse = |s: Option<String>| -> Vec<String> {
            s.unwrap_or_default().lines().filter_map(|line| line.split('\t').nth(1).map(str::to_owned)).collect()
        };
        let devices = parse(devices).into_iter().filter(|n| !n.ends_with(".monitor")).collect();
        let speakers = parse(speakers).into_iter().map(|name| json!({"id":name,"name":name,"isDefault":false})).collect();
        (devices, speakers)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;

    pub fn monitors() -> Result<Vec<Value>> { Ok(vec![]) }
    pub fn windows() -> Result<Vec<Value>> { Ok(vec![]) }
    pub async fn audio(_: &Tools) -> (Vec<String>, Vec<Value>) { (vec![], vec![]) }
}
