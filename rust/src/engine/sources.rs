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

// Only the explicit picker request needs icons. Checking capture visibility
// and discovering devices must not open image resources or encode any PNGs.
#[cfg(windows)]
pub(super) async fn with_icons(mut rows: Vec<Value>) -> Vec<Value> {
    picker::decorate(&mut rows).await;
    rows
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

    pub(super) fn process_path(pid: u32) -> Option<String> {
        // SAFETY: Query only the executable name and close the handle on all paths.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() { return None; }
            let mut buf = [0; 1024];
            let mut length = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut length);
            CloseHandle(process);
            if ok == 0 { return None; }
            String::from_utf16(buf.get(..length as usize)?).ok()
        }
    }

    fn process_name(pid: u32) -> String {
        let Some(path)=process_path(pid) else {return String::new();};
        Path::new(&path).file_stem().unwrap_or_default().to_string_lossy().into_owned()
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

#[cfg(windows)]
mod picker {
    use std::{collections::HashMap, mem::size_of, path::Path, ptr, time::{Duration, Instant}};

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    use serde_json::Value;
    use tokio::sync::{Semaphore, mpsc};
    use windows_sys::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
        },
        Storage::FileSystem::GetDriveTypeW,
        UI::{
            Shell::ExtractIconExW,
            WindowsAndMessaging::{
                DestroyIcon, DrawIconEx, DI_NORMAL, GCLP_HICON, GCLP_HICONSM,
                GetWindowThreadProcessId, HICON,
            },
        },
    };

    const SIDE:i32=32;
    const LEN:usize=(SIDE*SIDE*4) as usize;
    const MAX_ROWS:usize=64;
    const MAX_TOTAL:usize=256*1024;
    const BUDGET:Duration=Duration::from_millis(180);
    static BUSY:Semaphore=Semaphore::const_new(1);

    // The DIB belongs to this worker only. This DC never points at a display
    // or a window, and is destroyed on the same thread that allocated it.
    struct Surface {
        dc:HDC,
        bitmap:HBITMAP,
        saved:HGDIOBJ,
        pixels:*mut std::ffi::c_void,
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            // SAFETY: restore the stock bitmap before releasing our objects.
            unsafe {
                if !self.saved.is_null() {SelectObject(self.dc,self.saved);}
                if !self.bitmap.is_null() {DeleteObject(self.bitmap);}
                if !self.dc.is_null() {DeleteDC(self.dc);}
            }
        }
    }

    impl Surface {
        fn new() -> Option<Self> {
            let info=BITMAPINFO{bmiHeader:BITMAPINFOHEADER{
                biSize:size_of::<BITMAPINFOHEADER>() as u32,biWidth:SIDE,biHeight:-SIDE,
                biPlanes:1,biBitCount:32,biCompression:BI_RGB,..Default::default()
            },..Default::default()};
            // SAFETY: a top-down 32-bit bitmap has exactly SIDE*4 bytes per
            // row. The guard owns all resources on intermediate failures.
            unsafe {
                let mut out=Self{dc:CreateCompatibleDC(ptr::null_mut()),bitmap:ptr::null_mut(),
                    saved:ptr::null_mut(),pixels:ptr::null_mut()};
                if out.dc.is_null() {return None;}
                out.bitmap=CreateDIBSection(out.dc,&info,DIB_RGB_COLORS,&mut out.pixels,ptr::null_mut(),0);
                if out.bitmap.is_null() || out.pixels.is_null() {return None;}
                let saved=SelectObject(out.dc,out.bitmap);
                if saved.is_null() || saved as isize == -1 {return None;}
                out.saved=saved;
                Some(out)
            }
        }

        fn paint(&mut self, icon:HICON, background:u8) -> Option<[u8;LEN]> {
            let mut out=[0;LEN];
            // SAFETY: GDI is flushed before accessing the DIB from Rust.
            // Never retain references while GDI can write to the bitmap.
            unsafe {
                if GdiFlush()==0 {return None;}
                ptr::write_bytes(self.pixels.cast::<u8>(),background,LEN);
                if DrawIconEx(self.dc,0,0,icon,SIDE,SIDE,0,ptr::null_mut(),DI_NORMAL)==0
                    || GdiFlush()==0 {return None;}
                ptr::copy_nonoverlapping(self.pixels.cast::<u8>(),out.as_mut_ptr(),LEN);
            }
            Some(out)
        }

        fn png(&mut self, icon:HICON) -> Option<String> {
            if icon.is_null() {return None;}
            // Two mattes recover transparency for both legacy AND masks and
            // 32-bit premultiplied resources. DIB's fourth byte is unreliable.
            let mut rgba=self.paint(icon,0)?;
            let white=self.paint(icon,255)?;
            let mut visible=false;
            for (p,w) in rgba.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
                let alpha=255-(0..3).map(|i|w[i].saturating_sub(p[i])).max()?;
                visible|=alpha>0;
                p.swap(0,2);
                p[3]=alpha;
                for channel in &mut p[..3] {
                    let a=u32::from(alpha);
                    *channel=((u32::from(*channel)*255+a/2)/a.max(1)).min(255) as u8;
                }
            }
            if !visible {return None;}
            let mut bytes=Vec::with_capacity(LEN);
            PngEncoder::new(&mut bytes).write_image(&rgba,SIDE as u32,SIDE as u32,ExtendedColorType::Rgba8).ok()?;
            if bytes.len()>6144 {return None;}
            Some(format!("data:image/png;base64,{}",STANDARD.encode(bytes)))
        }
    }

    struct OwnedIcon(HICON);
    impl Drop for OwnedIcon {
        fn drop(&mut self) {
            // SAFETY: only non-null icons allocated by ExtractIconExW enter here.
            unsafe {DestroyIcon(self.0);}
        }
    }

    fn executable_icon(path:&str) -> Option<OwnedIcon> {
        const DRIVE_FIXED:u32=3;
        // No network volumes, shell associations, device paths or guesses
        // based on the title. Only the running executable's own resources.
        let b=path.as_bytes();
        if b.len()<4 || !b[0].is_ascii_alphabetic() || &b[1..3]!=b":\\"
            || !Path::new(path).extension()?.eq_ignore_ascii_case("exe")
        { return None; }
        let volume=[u16::from(b[0]),58,92,0];
        let wide=path.encode_utf16().chain([0]).collect::<Vec<_>>();
        let mut icon=ptr::null_mut();
        // SAFETY: the volume and filename are NUL terminated. Request one
        // large HICON with no small icon array, and own exactly that result.
        unsafe {
            if GetDriveTypeW(volume.as_ptr())!=DRIVE_FIXED {return None;}
            if ExtractIconExW(wide.as_ptr(),0,&mut icon,ptr::null_mut(),1)!=1 || icon.is_null() {
                return None;
            }
        }
        Some(OwnedIcon(icon))
    }

    fn class_icon(surface:&mut Surface, window:HWND) -> Option<String> {
        // Class handles are borrowed. Never send WM_GETICON, wait for
        // another application's message pump or destroy its shared icon.
        for key in [GCLP_HICON,GCLP_HICONSM] {
            #[cfg(target_pointer_width="64")]
            let icon=unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClassLongPtrW(window,key) };
            #[cfg(target_pointer_width="32")]
            let icon=unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClassLongW(window,key) };
            if let Some(png)=surface.png(icon as HICON) {return Some(png);}
        }
        None
    }

    pub(super) async fn decorate(rows:&mut [Value]) {
        if rows.is_empty() {return;}
        let Ok(permit)=BUSY.try_acquire() else {return;};
        let deadline=Instant::now()+BUDGET;
        let targets=rows.iter().take(MAX_ROWS).enumerate().filter_map(|(index,row)| {
            let pid=u32::try_from(row["pid"].as_u64()?).ok()?;
            let hwnd=row["handle"].as_str()?.parse::<usize>().ok()?;
            (pid>0 && hwnd!=0).then_some((index,pid,hwnd))
        }).collect::<Vec<_>>();
        let (send,mut receive)=mpsc::channel(MAX_ROWS);
        // A slow storage device cannot hold up the picker. Retain the single
        // permit until the worker really exits, even if its caller times out.
        tokio::task::spawn_blocking(move || {
            let _permit=permit;
            let Some(mut surface)=Surface::new() else {return;};
            let mut by_path=HashMap::<String,Option<String>>::new();
            let mut total=0;
            for (index,pid,id) in targets {
                if send.is_closed() || Instant::now()>=deadline {break;}
                let window=id as HWND;
                let mut actual=0;
                // SAFETY: the HWND is checked again after enumeration. No
                // window data other than its class icon is read here.
                if unsafe{GetWindowThreadProcessId(window,&mut actual)}==0 || actual!=pid {continue;}
                let exe=super::platform::process_path(pid).and_then(|path|{
                    by_path.entry(path).or_insert_with_key(|path|{
                        let icon=executable_icon(path)?;
                        surface.png(icon.0)
                    }).clone()
                });
                let Some(icon)=exe.or_else(||class_icon(&mut surface,window)) else {continue;};
                total+=icon.len();
                if total>MAX_TOTAL || send.try_send((index,icon)).is_err() {break;}
            }
        });
        while let Ok(Some((index,icon)))=tokio::time::timeout_at(deadline.into(),receive.recv()).await {
            rows[index]["icon"]=Value::String(icon);
        }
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
