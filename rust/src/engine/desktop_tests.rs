//! Window-capture checks for disposable hosted desktops only. Every selected
//! handle belongs to a process-local generated test pattern. No desktop or
//! other application window is ever selected or recorded.

use super::*;

fn isolated_runner() -> Result<()> {
    ensure!(std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted"),
        "This test needs a disposable GitHub-hosted desktop.");
    Ok(())
}

#[cfg(windows)]
fn exited(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: this is the PID of the capture child just created by this test.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE,0,pid);
        if handle.is_null() { return true; }
        let done = WaitForSingleObject(handle,0) == WAIT_OBJECT_0;
        CloseHandle(handle);
        done
    }
}

#[cfg(target_os = "linux")]
fn exited(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(any(windows, target_os = "linux"))]
async fn private_source(engine: &Engine, config: &Value) -> Result<()> {
    isolated_runner()?;
    ensure!(config["captureMode"] == "window" && config["audioMode"] == "none");
    engine.preview_options(true,false);
    engine.capture_options(true);
    let active = |s:&Value|s["capturePreview"] == true && engine.preview_frame().is_some();
    wait_for(engine, "private source", 8, active).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Frame(960,540,_)));
    let (w,h,bytes) = engine.preview_frame().context("missing private frame")?;
    ensure!((w,h) == (960,540) && bytes.len() == 960*540*4);
    let pid = engine.state.monitor.source_pid().context("capture process missing")?;
    ensure!(!exited(pid) && engine.status()["running"] == false);
    ensure!(engine.preview().await?.starts_with(b"\x89PNG"));
    let jpeg = engine.capture_preview().await?;
    let snapshot = image::load_from_memory(&jpeg)?;
    ensure!((snapshot.width(),snapshot.height()) == (960,540));
    ensure!(engine.state.monitor.source_pid() == Some(pid));
    engine.capture_options(false);
    ensure!(engine.preview_frame().is_none());
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    wait_for(engine,"closed capture child",3,|_|exited(pid)).await?;
    engine.capture_options(true);
    wait_for(engine,"reopened source",8,active).await?;
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Frame(960,540,_)));
    let pid = engine.state.monitor.source_pid().context("capture process missing")?;
    let mut invalid = config.clone();
    invalid["captureWindowHandle"] = json!("");
    engine.configure(invalid).await?;
    ensure!(engine.preview_frame().is_none());
    wait_for(engine,"old capture closed",3,|v|exited(pid) && v["previewError"].is_string()).await?;
    engine.configure(config.clone()).await?;
    wait_for(engine,"hot replacement",8,active).await?;
    let pid = engine.state.monitor.source_pid().context("capture process missing")?;
    engine.preview_options(false,false);
    ensure!(engine.preview_frame().is_none());
    ensure!(matches!(engine.poll_preview(),PreviewUpdate::Clear));
    wait_for(engine,"hidden capture stopped",3,|_|exited(pid)).await?;
    engine.preview_options(true,false);
    engine.capture_options(true);
    engine.capture_options(false);
    sleep(Duration::from_millis(150)).await;
    ensure!(engine.preview_frame().is_none() && engine.state.monitor.source_pid().is_none());
    println!("CAPTURE private 960x540 BGRA, foreground, replacement, hidden shutdown and rapid disable verified");
    Ok(())
}

#[cfg(windows)]
mod win {
    use std::{
        process::Stdio, ptr,
        sync::{Arc, atomic::{AtomicBool, Ordering}},
        thread,
    };

    use tokio::{io::AsyncReadExt, time::timeout};
    use windows_sys::Win32::{
        Foundation::{HINSTANCE,RECT},
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, GetDC, ReleaseDC},
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS, GR_USEROBJECTS},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IDI_INFORMATION,
            LoadIconW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, TranslateMessage,
            UnregisterClassW, WNDCLASSW, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        },
    };

    use super::*;

    struct Registered(Vec<u16>,HINSTANCE);
    impl Drop for Registered {
        fn drop(&mut self) {
            // SAFETY: this test registered the class on this thread. Its
            // window has already been destroyed on every exit path.
            unsafe {UnregisterClassW(self.0.as_ptr(),self.1);}
        }
    }

    pub(super) struct Pattern {
        alive: Arc<AtomicBool>,
        task: Option<thread::JoinHandle<()>>,
        pub hwnd: String,
    }

    impl Drop for Pattern {
        fn drop(&mut self) {
            self.alive.store(false,Ordering::Relaxed);
            if let Some(task) = self.task.take() { let _ = task.join(); }
        }
    }

    impl Pattern {
        pub fn new() -> Result<Self> {
            let alive = Arc::new(AtomicBool::new(true));
            let running = alive.clone();
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let task = thread::spawn(move || {
                let class: Vec<_> = format!("VRCast.Test.{}\0",uuid::Uuid::new_v4()).encode_utf16().collect();
                let title: Vec<_> = "VRCast synthetic capture\0".encode_utf16().collect();
                // SAFETY: all window and brush handles are owned by this
                // thread. They are destroyed before the thread exits.
                unsafe {
                    let instance=GetModuleHandleW(ptr::null());
                    let icon=LoadIconW(ptr::null_mut(),IDI_INFORMATION);
                    if instance.is_null() || icon.is_null() {return;}
                    let definition=WNDCLASSW{lpfnWndProc:Some(DefWindowProcW),
                        hInstance:instance,hIcon:icon,lpszClassName:class.as_ptr(),..Default::default()};
                    if RegisterClassW(&definition)==0 {return;}
                    let class=Registered(class,instance);
                    // WGC rejects tool windows. Exercise the same kind of
                    // visible top-level window offered in the application UI.
                    let hwnd = CreateWindowExW(WS_EX_APPWINDOW,
                        class.0.as_ptr(), title.as_ptr(), WS_VISIBLE | WS_OVERLAPPEDWINDOW, 10, 10, 640, 360,
                        ptr::null_mut(),ptr::null_mut(),instance,ptr::null());
                    if hwnd.is_null() { return; }
                    if send.send((hwnd as usize).to_string()).is_err() {
                        DestroyWindow(hwnd);
                        return;
                    }
                    let mut msg = MSG::default();
                    let dark = CreateSolidBrush(0x00101010);
                    let light = CreateSolidBrush(0x00eeeeee);
                    let start = Instant::now();
                    while running.load(Ordering::Relaxed) {
                        while PeekMessageW(&mut msg,ptr::null_mut(),0,0,PM_REMOVE) != 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let dc = GetDC(hwnd);
                        if !dc.is_null() {
                            let split = 240 + (start.elapsed().as_millis() / 5 % 160) as i32;
                            FillRect(dc, &RECT { left:0,top:0,right:split,bottom:360 }, dark);
                            FillRect(dc, &RECT { left:split,top:0,right:640,bottom:360 }, light);
                            ReleaseDC(hwnd,dc);
                        }
                        thread::sleep(Duration::from_millis(32));
                    }
                    DeleteObject(light);
                    DeleteObject(dark);
                    DestroyWindow(hwnd);
                }
            });
            let mut pattern = Self { alive, task:Some(task), hwnd:String::new() };
            pattern.hwnd = receive.recv_timeout(Duration::from_secs(5))?;
            Ok(pattern)
        }
    }

    pub async fn check_picker(hwnd:&str) -> Result<()> {
        use base64::{Engine as _,engine::general_purpose::STANDARD};
        let pid=std::process::id();
        let rows=vec![
            json!({"handle":hwnd,"id":pid,"pid":pid,"icon":""}),
            json!({"handle":hwnd,"id":pid+1,"pid":pid+1,"icon":""}),
        ];
        let resources=|| {
            // SAFETY: only the current test process is queried.
            unsafe {
                let process=GetCurrentProcess();
                (GetGuiResources(process,GR_GDIOBJECTS),GetGuiResources(process,GR_USEROBJECTS))
            }
        };
        let mut baseline=(0,0);
        for i in 0..12 {
            let result=sources::with_icons(rows.clone()).await;
            ensure!(result.len()==2 && result[1]["icon"]=="","stale icon PID accepted");
            let encoded=result[0]["icon"].as_str().and_then(|s|s.strip_prefix("data:image/png;base64,"))
                .context("missing synthetic picker icon")?;
            ensure!(encoded.len()<=8192);
            let bytes=STANDARD.decode(encoded)?;
            let icon=image::load_from_memory_with_format(&bytes,image::ImageFormat::Png)?.into_rgba8();
            ensure!(icon.dimensions()==(32,32) && icon.pixels().any(|p|p[3]>0));
            if i==1 {baseline=resources();}
        }
        let after=resources();
        ensure!(after.0<=baseline.0+1 && after.1<=baseline.1+1,"picker retained GDI or USER objects");
        println!("WINDOW picker verified 12 refreshes, RGBA PNG, rejected stale PID, bounded GUI resources");
        Ok(())
    }

    pub async fn read(executable: &Path, hwnd: &str, warp: bool) -> Result<()> {
        let mut cmd = ffmpeg::command(executable);
        cmd.args(["--hwnd",hwnd,"--width","320","--height","180","--fps","15"]).stdin(Stdio::piped());
        if warp { cmd.arg("--warp"); }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().context("window capture output")?;
        let mut pixels = vec![0; 320 * 180 * 3 / 2];
        let mut samples = 0;
        let mut splits = vec![];
        let started = Instant::now();
        let read = timeout(Duration::from_secs(7), async {
            while samples < 6 {
                stdout.read_exact(&mut pixels).await?;
                let row = &pixels[90*320..91*320];
                if row[280].saturating_sub(row[40]) > 120 {
                    splits.push(row.iter().position(|v|*v > 120).unwrap_or_default());
                    samples += 1;
                }
            }
            Ok::<_,std::io::Error>(())
        }).await;
        drop(stdin);
        drop(stdout);
        let stopped = timeout(Duration::from_secs(3),child.wait_with_output()).await??;
        let diagnostics = String::from_utf8_lossy(&stopped.stderr);
        ensure!(read.is_ok_and(|r| r.is_ok()) && samples == 6 && stopped.status.success(),
            "No valid WGC samples for warp={warp}. Received {samples}. {diagnostics}");
        ensure!(splits.iter().any(|v| *v != splits[0]), "Capture frozen at the first frame.");
        ensure!(!warp || diagnostics.contains("WARP"), "Software renderer not selected");
        println!("WINDOW warp={warp} valid_frames={samples} elapsed_ms={} implementation={}",
            started.elapsed().as_millis(), if diagnostics.contains("WARP") { "WARP" } else { "hardware-selected" });
        Ok(())
    }
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Windows VM, own window only"]
async fn windows_capture_pipeline() -> Result<()> {
    isolated_runner()?;
    let pattern = win::Pattern::new()?;
    let path = std::path::PathBuf::from(std::env::var_os("VRCAST_CAPTURE_HELPER").context("helper path")?);
    ensure!(path.is_file());
    let mut cmd = ffmpeg::command(&path);
    cmd.args(["--hwnd",&pattern.hwnd,"--check-console"]);
    let result = ffmpeg::collect(cmd,None,5).await?;
    ensure!(result.status.success() && String::from_utf8_lossy(&result.stdout).trim() == "console_visible=false",
        "Window helper opened a console");
    println!("WINDOW console_visible=false");
    sleep(Duration::from_millis(300)).await;
    win::check_picker(&pattern.hwnd).await?;
    let mut cmd = ffmpeg::command(&path);
    cmd.args(["--hwnd",&pattern.hwnd,"--state"]);
    let state: Value = serde_json::from_slice(&ffmpeg::collect(cmd,None,5).await?.stdout)?;
    ensure!(state["exists"] == true && state["minimized"] == false);
    println!("WINDOW visible test rectangle={}x{}", state["width"], state["height"]);
    win::read(&path,&pattern.hwnd,true).await?;
    win::read(&path,&pattern.hwnd,false).await?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Windows VM, own window, FFmpeg and no live audio"]
async fn windows_ffmpeg_pipeline() -> Result<()> {
    isolated_runner()?;
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() == Ok("0"));
    let dir = tempfile::tempdir()?;
    let helper = std::path::PathBuf::from(std::env::var_os("VRCAST_CAPTURE_HELPER").context("helper path")?);
    ensure!(helper.is_file());
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools)?;
    std::fs::copy(&helper,tools.join("VRCast.WindowCapture.exe"))?;
    // This metadata call deliberately names an impossible device and never
    // initiates desktop duplication, even when a GPU is available.
    let mut metadata = ffmpeg::command(&helper);
    metadata.args(["--monitor-index","--x","-200000","--y","-200000","--width","640",
        "--height","360","--device","vrcast-no-such-device"]);
    let answer = ffmpeg::collect(metadata,None,6).await?;
    ensure!(answer.status.success() && String::from_utf8_lossy(&answer.stdout).trim() == "none");
    let pattern = win::Pattern::new()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut config = settings(listener.local_addr()?.port());
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(&pattern.hwnd);
    config["audioProcessId"] = json!(std::process::id());
    ensure!(config["audioMode"] == "none" && config["encoderMode"] == "cpu");
    let engine = Engine::new(dir.path().to_path_buf(),tools,config.clone())?;
    sleep(Duration::from_millis(300)).await;
    let image = engine.capture_preview().await?;
    let preview = image::load_from_memory(&image)?.into_rgb8();
    let (w,h) = preview.dimensions();
    ensure!(preview.get_pixel(w*7/8,h/2)[0].saturating_sub(preview.get_pixel(w/8,h/2)[0]) > 120,
        "Expected synthetic black/white capture preview");
    private_source(&engine,&config).await?;
    engine.preview_options(true,false);
    engine.screen().await?;
    wait_for(&engine,"Windows window broadcast",12,|v| v["running"] == true && v["activeKind"] == "screen"
        && v["playback"]["busy"] == false && v["stream"]["ready"] == true).await?;
    let mut changes = 0;
    let mut last = None;
    let started = Instant::now();
    while changes < 4 && started.elapsed() < Duration::from_secs(10) {
        if let Some((w,h,bytes)) = engine.preview_frame() {
            let offset = (h / 2 * w * 4) as usize;
            let line = &bytes[offset..offset + w as usize * 4];
            let left = line[(w/8*4) as usize];
            let right = line[(w*7/8*4) as usize];
            if right.saturating_sub(left) > 120 {
                let split = line.chunks_exact(4).position(|v| v[0] > 120);
                if split != last { changes += 1; last = split; }
            }
        }
        sleep(Duration::from_millis(75)).await;
    }
    ensure!(changes == 4, "No moving test pattern in the decoded GPUI monitor");
    let active = engine.status()["playback"]["revision"].clone();
    let mut draft = config.clone();
    draft["captureWindowHandle"] = json!("");
    draft["audioMode"] = json!("process");
    draft["audioProcessId"] = json!("");
    engine.configure(draft).await?;
    ensure!(engine.status()["captureDirty"] == true && engine.screen().await.is_err());
    ensure!(engine.status()["playback"]["revision"] == active && engine.status()["audio"]["phase"] == "idle");
    engine.configure(config.clone()).await?;
    ensure!(engine.status()["captureDirty"] == false && engine.status()["playback"]["revision"] == active);
    engine.stop().await?;
    config["audioProcessId"] = json!(std::process::id().saturating_add(1));
    engine.configure(config).await?;
    ensure!(engine.capture_preview().await.is_err(), "A different process reused the selected HWND");
    engine.shutdown().await?;
    drop(pattern);
    println!("WINDOW FFmpeg WGC -> H264/AAC -> HLS and GPUI, private preview {w}x{h}, changes={changes}, wrong PID rejected");
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Linux VM with an isolated Xvfb display"]
async fn x11_capture_pipeline() -> Result<()> {
    use x11rb::{
        COPY_FROM_PARENT, connection::Connection,
        protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, WindowClass},
        wrapper::ConnectionExt as _,
    };
    isolated_runner()?;
    ensure!(std::env::var("VRCAST_NO_GPU").as_deref() == Ok("0"));
    let (connection, screen_id) = x11rb::connect(None)?;
    let display = &connection.setup().roots[screen_id];
    let window = connection.generate_id()?;
    connection.create_window(COPY_FROM_PARENT as u8, window, display.root, 50, 50, 640, 360, 0,
        WindowClass::INPUT_OUTPUT, COPY_FROM_PARENT, &CreateWindowAux::new().background_pixel(display.white_pixel))?.check()?;
    connection.change_property8(x11rb::protocol::xproto::PropMode::REPLACE,window,AtomEnum::WM_NAME,
        AtomEnum::STRING,b"VRCast synthetic window")?.check()?;
    connection.map_window(window)?.check()?;
    let second = connection.generate_id()?;
    connection.create_window(COPY_FROM_PARENT as u8, second, display.root, 760, 50, 480, 270, 0,
        WindowClass::INPUT_OUTPUT, COPY_FROM_PARENT, &CreateWindowAux::new().background_pixel(display.black_pixel))?.check()?;
    connection.change_property8(x11rb::protocol::xproto::PropMode::REPLACE,second,AtomEnum::WM_NAME,
        AtomEnum::STRING,b"VRCast second window")?.check()?;
    connection.map_window(second)?.check()?;
    connection.flush()?;
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut config = settings(listener.local_addr()?.port());
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(window.to_string());
    let engine = Engine::new(dir.path().to_path_buf(), dir.path().join("tools"),config.clone())?;
    let list = engine.windows().await?;
    ensure!(list.as_array().is_some_and(|rows| rows.iter().any(|w| w["handle"] == window.to_string())));
    let preview = engine.capture_preview().await?;
    ensure!(preview.starts_with(&[0xff,0xd8]));
    private_source(&engine,&config).await?;
    engine.screen().await?;
    wait_for(&engine,"X11 producer",10,|s|s["activeKind"]=="screen" && s["playback"]["busy"]==false).await?;
    let mut events = engine.subscribe();
    let first = engine.status()["playback"]["revision"].as_u64().unwrap_or_default();
    connection.unmap_window(window)?.check()?;
    connection.flush()?;
    wait_for(&engine,"minimized",7,|s|s["playback"]["revision"].as_u64().is_some_and(|r| r > first)
        && s["playback"]["busy"] == false).await?;
    let hidden = engine.status()["playback"]["revision"].as_u64().unwrap_or_default();
    connection.map_window(window)?.check()?;
    connection.flush()?;
    wait_for(&engine,"restored",7,|s|s["playback"]["revision"].as_u64().is_some_and(|r| r > hidden)
        && s["playback"]["busy"] == false).await?;
    let center = || engine.preview_frame().map(|(w,h,p)| p[((h/2*w+w/2)*4) as usize]);
    wait_for(&engine,"white original",6,|_|center().is_some_and(|v|v > 220)).await?;
    let original = engine.status()["playback"]["revision"].clone();
    config["captureWindowHandle"] = json!(second.to_string());
    engine.configure(config.clone()).await?;
    sleep(Duration::from_millis(650)).await;
    ensure!(engine.status()["playback"]["revision"] == original && engine.status()["captureDirty"] == true);
    ensure!(center().is_some_and(|v|v > 220), "Draft window published before Apply");
    // Force an encoder restart before confirming the selection.
    config["videoBitrate"] = json!(2500);
    engine.configure(config.clone()).await?;
    wait_for(&engine,"same window after bitrate change",8,|s|s["playback"]["busy"] == false
        && s["playback"]["revision"] != original && s["performance"]["outputProfile"]["bitrateKbps"] == 2500
        && s["captureDirty"] == true).await?;
    sleep(Duration::from_millis(1350)).await;
    ensure!(center().is_some_and(|v|v > 220), "New window leaked on automatic restart");
    engine.screen().await?;
    wait_for(&engine,"black replacement after Apply",8,|s|s["captureDirty"] == false
        && s["playback"]["busy"] == false && center().is_some_and(|v|v < 25)).await?;
    let active = engine.status()["playback"]["revision"].clone();
    for (field, value) in [("captureWindowHandle",json!("")),("audioMode",json!("process"))] {
        let mut draft = config.clone();
        draft[field] = value;
        engine.configure(draft).await?;
        ensure!(engine.status()["captureDirty"] == true && engine.screen().await.is_err(), "Invalid selection accepted");
        ensure!(engine.status()["playback"]["revision"] == active && engine.status()["activeKind"] == "screen");
        ensure!(engine.status()["audio"]["phase"] == "idle");
    }
    engine.configure(config).await?;
    ensure!(engine.status()["captureDirty"] == false && engine.status()["playback"]["revision"] == active);
    while let Ok(event) = events.try_recv() {
        ensure!(!matches!(event, Event::Failed(_, _)), "X11 producer failed");
    }
    engine.stop().await?;
    engine.shutdown().await?;
    connection.destroy_window(window)?.check()?;
    connection.destroy_window(second)?.check()?;
    println!("X11 capture, preview, minimize, restore, deferred window Apply, bitrate restart and invalid drafts verified in Xvfb");
    Ok(())
}
