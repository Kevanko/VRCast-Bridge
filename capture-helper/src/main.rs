mod scaler;
#[cfg(feature="motion-trace")]
mod motion_trace;
#[cfg(feature="motion-trace")]
use motion_trace::{motion_marker,motion_marker_bgra,synthetic_motion_trace};

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface, Result};
use windows::Graphics::SizeInt32;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, RECT, RO_E_CLOSED};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
};

fn argument(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|value| value == name).and_then(|index| args.get(index + 1).cloned())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Window capture: {error}");
        std::process::exit(1);
    }
}

// Цветность NV12 хранится парами для блоков 2×2.
fn output_dimension(value: u32) -> u32 {
    value.clamp(64, D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION) & !1
}

fn complete_content(size: SizeInt32, texture: &D3D11_TEXTURE2D_DESC) -> bool {
    size.Width > 0 && size.Height > 0
        && size.Width as u32 <= texture.Width && size.Height as u32 <= texture.Height
}

fn next_deadline(previous: Instant, period: Duration, now: Instant) -> Instant {
    let next = previous + period;
    if next + period <= now { now + period } else { next }
}

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

fn performance_counter_frequency() -> Option<i64> {
    let mut frequency = 0;
    let read = unsafe { QueryPerformanceFrequency(&mut frequency) };
    (read != 0 && frequency > 0).then_some(frequency)
}

fn frame_time_now(frequency: i64) -> Option<i64> {
    // WGC SystemRelativeTime is QPC converted to 100 ns units.
    let mut ticks = 0;
    let read = unsafe { QueryPerformanceCounter(&mut ticks) };
    if read == 0 { return None; }
    i64::try_from(i128::from(ticks) * 10_000_000 / i128::from(frequency)).ok()
}

fn frame_time(frame: &Direct3D11CaptureFrame) -> Option<i64> {
    frame.SystemRelativeTime().ok().map(|time| time.Duration).filter(|time| *time > 0)
}

// TryGetNextFrame returns S_OK with a null interface for an empty queue.
// windows-rs represents this as Error::empty(). Failed HRESULTs (notably
// RO_E_CLOSED) need explicit recovery. Replaying a cached picture would
// otherwise keep the media clock alive forever after a lost capture.
fn capture_result<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(frame) => Ok(Some(frame)),
        Err(error) if error.code().0 == 0 => Ok(None),
        Err(error) => Err(error),
    }
}

struct CapturePool {
    frames: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    #[cfg(feature="motion-trace")]
    arrival: Option<motion_trace::ArrivalProbe>,
}

// Two successful in-place recoveries may be needed close together. Keep
// the same long-run ceiling of two attempts per minute, with no polling.
#[derive(Default)]
struct ReopenBudget([Option<Instant>; 2]);

impl ReopenBudget {
    fn reserve(&mut self, now: Instant) -> bool {
        if self.0[0].is_some_and(|t| now.duration_since(t) < Duration::from_secs(60)) {
            return false;
        }
        self.0 = [self.0[1], Some(now)];
        true
    }
}

impl Drop for CapturePool {
    fn drop(&mut self) {
        #[cfg(feature="motion-trace")]
        if let Some(probe)=&self.arrival {probe.stop(&self.frames);}
        // Also release the border on early returns and failed recovery.
        let _ = self.session.Close();
        let _ = self.frames.Close();
    }
}

fn preferred_interval(fps: u32, current: i64) -> Option<i64> {
    // At 60 fps a 16 ms floor rejects adjacent 15.625 ms compositor
    // ticks. Leave faster sessions, lower output rates and platforms
    // without the optional WGC property alone. Units are 100 ns.
    (fps == 60 && current > 150_000).then_some(150_000)
}

fn tune_capture(session: &GraphicsCaptureSession, fps: u32) {
    if fps != 60 { return; }
    if let Ok(interval) = session.MinUpdateInterval() {
        if let Some(duration) = preferred_interval(fps, interval.Duration) {
            let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: duration });
        }
    }
}

struct FrameCadence {
    minimum_step: i64,
    maximum_age: i64,
    last_output: Option<i64>,
}

impl FrameCadence {
    fn new(period: Duration) -> Self {
        let period = (period.as_nanos() / 100) as i64;
        Self { minimum_step: period * 3 / 4, maximum_age: period * 3 / 2, last_output: None }
    }

    fn wants_newer(&self, first: Option<i64>, now: Option<i64>) -> bool {
        let (Some(first), Some(now), Some(last)) = (first, now, self.last_output) else { return true };
        let age = now.saturating_sub(first);
        let step = first.saturating_sub(last);
        // A recent frame near the next output tick is worth using, leaving
        // the other pool slot for the next tick. Faster sources and queued
        // frames older than 1.5 output periods still favor the newest image.
        !(0..=self.maximum_age).contains(&age) || step < self.minimum_step
    }
}

#[derive(Default)]
struct CaptureStats {
    first_ms: Option<u128>,
    submitted: u64,
    repeated: u64,
    queue_replaced: u64,
    incomplete: u64,
    resized: u64,
    late: u64,
    max_capture: Duration,
    max_write: Duration,
    max_frame_age_us: i64,
    #[cfg(feature="motion-trace")]
    tail: [i64;16],
}

impl CaptureStats {
    fn report(&self, stage: &str, elapsed: Duration) {
        eprintln!(
            "capture_stats stage={stage} elapsed_ms={} first_ms={} submitted={} repeated={} queue_replaced={} incomplete={} resized={} late={} max_capture_us={} max_write_us={} max_frame_age_us={}",
            elapsed.as_millis(), self.first_ms.map_or_else(|| "-".to_owned(), |value| value.to_string()),
            self.submitted, self.repeated, self.queue_replaced, self.incomplete, self.resized, self.late,
            self.max_capture.as_micros(), self.max_write.as_micros(), self.max_frame_age_us
        );
    }
}

// WARP is the Direct3D software device supplied by Windows. The desktop
// capture target stays exactly the selected HWND on either rendering path.
fn capture_device(software_only: bool) -> Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
    let create = |driver| -> Result<_> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(None, driver, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        }
        Ok((
            device.ok_or_else(windows::core::Error::empty)?,
            context.ok_or_else(windows::core::Error::empty)?,
            driver == D3D_DRIVER_TYPE_WARP,
        ))
    };
    if !software_only {
        if let Ok(device) = create(D3D_DRIVER_TYPE_HARDWARE) { return Ok(device); }
    }
    create(D3D_DRIVER_TYPE_WARP)
}

fn basic_renderer(vendor:u32, device:u32) -> bool {
    vendor==0x1414 && device==0x008c
}

fn window_device(software_only:bool, prefer_isolation:bool) -> Result<(ID3D11Device,ID3D11DeviceContext,bool)> {
    let primary=capture_device(software_only)?;
    if !primary.2 && prefer_isolation {
        // A Basic Display Adapter can present as HARDWARE without the
        // DXGI software flag. Sharing its render path with a busy window
        // can return mixed or out-of-order pixels even before scaling.
        // Keep output enumeration on the display adapter. Only isolate
        // the WGC consumer, and keep the original device if WARP fails.
        let desc=primary.0.cast::<IDXGIDevice>().and_then(|dxgi|unsafe{
            dxgi.GetAdapter()?.GetDesc()
        });
        if desc.is_ok_and(|d|basic_renderer(d.VendorId,d.DeviceId)) {
            if let Ok(isolated)=capture_device(true) { return Ok(isolated); }
        }
    }
    Ok(primary)
}

// Match the exact desktop coordinates on the default D3D11 adapter used by
// ddagrab. This query never duplicates an output or reads a desktop texture.
fn monitor_index() -> Result<Option<u32>> {
    let number = |name| argument(name).and_then(|v| v.parse::<i32>().ok());
    let (Some(x), Some(y), Some(width), Some(height)) =
        (number("--x"), number("--y"), number("--width"), number("--height"))
    else { return Ok(None); };
    if width <= 0 || height <= 0 { return Ok(None); }
    let name = argument("--device").unwrap_or_default();
    let (device, _, software) = capture_device(false)?;
    if software { return Ok(None); }
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: all interfaces are kept alive by their owning COM references.
    let adapter = unsafe { dxgi.GetAdapter()? };
    let mut matched = None;
    for index in 0..32_u32 {
        let Ok(output) = (unsafe { adapter.EnumOutputs(index) }) else { break; };
        let Ok(desc) = (unsafe { output.GetDesc() }) else { continue; };
        if !desc.AttachedToDesktop.as_bool() { continue; }
        let rect = desc.DesktopCoordinates;
        if rect.left != x || rect.top != y || rect.right.saturating_sub(x) != width
            || rect.bottom.saturating_sub(y) != height
        { continue; }
        let actual = String::from_utf16_lossy(&desc.DeviceName);
        if !name.is_empty() && !actual.trim_end_matches('\0').eq_ignore_ascii_case(&name) { continue; }
        if matched.is_some() { return Ok(None); }
        matched = Some(index);
    }
    Ok(matched)
}

fn selectable(hwnd: HWND, expected_pid: Option<u32>) -> bool {
    let mut pid = 0;
    let mut affinity = 0;
    // SAFETY: all window queries check the result, pointer arguments are
    // valid for these synchronous calls. WGC enforces the final access check.
    unsafe {
        IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && GetWindowThreadProcessId(hwnd, Some(&mut pid)) != 0
            && expected_pid.is_none_or(|p| pid == p)
            && !(GetWindowDisplayAffinity(hwnd,&mut affinity).is_ok() && affinity != 0)
    }
}

fn run() -> Result<()> {
    if std::env::args().any(|value| value == "--monitor-index") {
        if let Some(index) = monitor_index()? { println!("{index}"); }
        else { println!("none"); }
        return Ok(());
    }
    let hwnd_value = argument("--hwnd").and_then(|v| v.parse::<isize>().ok()).filter(|v| *v != 0)
        .ok_or_else(|| windows::core::Error::new(windows::core::HRESULT(0x80070057u32 as i32), "Не указан HWND"))?;
    let hwnd = HWND(hwnd_value as *mut _);
    if std::env::args().any(|value| value == "--check-console") {
        let console = unsafe { windows::Win32::System::Console::GetConsoleWindow() };
        let visible = !console.0.is_null()
            && unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(console).as_bool() };
        println!("console_visible={visible}");
        return Ok(());
    }
    if std::env::args().any(|value| value == "--state") {
        let mut rect = RECT::default();
        let exists = unsafe { IsWindow(Some(hwnd)).as_bool() };
        let minimized = exists && unsafe { IsIconic(hwnd).as_bool() };
        let has_rect = exists && unsafe { GetWindowRect(hwnd, &mut rect).is_ok() };
        println!("{{\"exists\":{},\"minimized\":{},\"x\":{},\"y\":{},\"width\":{},\"height\":{}}}",
            exists, minimized, rect.left, rect.top,
            if has_rect { rect.right - rect.left } else { 0 }, if has_rect { rect.bottom - rect.top } else { 0 });
        return Ok(());
    }
    // Лёгкое наблюдение: ни захвата, ни видеокарты — только сообщения о том,
    // что окно свернули, развернули или закрыли. Нужен, пока окно свёрнуто:
    // захват в это время не идёт, а узнать о возвращении окна как-то надо.
    if std::env::args().any(|value| value == "--watch") {
        let mut последнее = "";
        loop {
            let существует = unsafe { IsWindow(Some(hwnd)).as_bool() };
            let свёрнуто = существует && unsafe { IsIconic(hwnd).as_bool() };
            let состояние = if !существует { "gone" } else if свёрнуто { "minimized" } else { "visible" };
            if состояние != последнее {
                последнее = состояние;
                eprintln!("state={состояние}");
                if !существует { return Ok(()); }
            }
            thread::sleep(Duration::from_millis(400));
        }
    }
    let expected_pid = argument("--owner-pid").and_then(|v| v.parse::<u32>().ok());
    let can_handoff=expected_pid.is_some() && std::env::args().any(|v|v=="--handoff-on-close");
    if !selectable(hwnd, expected_pid) {
        return Err(windows::core::Error::new(windows::core::HRESULT(0x80070005u32 as i32), "Окно недоступно для захвата"));
    }
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)?; }
    let output_width = output_dimension(argument("--width").and_then(|v| v.parse().ok()).unwrap_or(1280));
    let output_height = output_dimension(argument("--height").and_then(|v| v.parse().ok()).unwrap_or(720));
    let fps = argument("--fps").and_then(|v| v.parse::<u32>().ok()).unwrap_or(30).clamp(1, 120);

    #[cfg(feature="motion-trace")]
    let mut motion_trace = (argument("--stats-stage").as_deref() == Some("broadcast"))
        .then(|| synthetic_motion_trace(hwnd, expected_pid)).flatten();
    let prefer_isolation=true;
    #[cfg(feature="motion-trace")]
    let prefer_isolation=prefer_isolation && !(motion_trace.is_some() &&
        std::env::var("VRCAST_SYNTHETIC_WGC_ORIGINAL").as_deref()==Ok("1"));
    let (device, context, software) = window_device(std::env::args().any(|value| value == "--warp"),prefer_isolation)?;
    if software { eprintln!("Windows software rendering (WARP)"); }
    #[cfg(feature="motion-trace")]
    let threading = if motion_trace.is_some() {
        let control: ID3D11Multithread = context.cast()?;
        let before = unsafe { control.GetMultithreadProtected().as_bool() };
        let request = std::env::var("VRCAST_SYNTHETIC_WGC_PROTECT").as_deref() == Ok("1");
        if request { unsafe { let _ = control.SetMultithreadProtected(true); } }
        eprintln!("capture_motion threading before={before} request={request} applied={}",
            unsafe { control.GetMultithreadProtected().as_bool() });
        Some(control)
    } else { None };
    let dxgi_device: IDXGIDevice = device.cast()?;
    #[cfg(feature="motion-trace")]
    if motion_trace.is_some() {
        // Check the actual driver even on a virtual display. No device names.
        use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
        let adapter:IDXGIAdapter1=unsafe{dxgi_device.GetAdapter()?}.cast()?;
        let desc=unsafe{adapter.GetDesc1()?};
        eprintln!("capture_motion adapter warp_requested={software} flags={:#x} vendor={:#x} device={:#x} luid={}:{}",
            desc.Flags,desc.VendorId,desc.DeviceId,desc.AdapterLuid.HighPart,desc.AdapterLuid.LowPart);
    }
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
    let winrt_device: IDirect3DDevice = inspectable.cast()?;

    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
    let item_size = item.Size()?;
    let buffers = 2;
    #[cfg(feature="motion-trace")]
    let buffers = if motion_trace.is_some() {
        std::env::var("VRCAST_SYNTHETIC_WGC_SLOTS").ok()
            .and_then(|n| n.parse::<i32>().ok()).filter(|n| (1..=4).contains(n)).unwrap_or(buffers)
    } else { buffers };
    #[cfg(feature="motion-trace")]
    let trace_enabled = motion_trace.is_some();
    let start_pool = |size| -> Result<CapturePool> {
        let frames = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, buffers, size)?;
        let session = frames.CreateCaptureSession(&item)?;
        let cursor=true;
        #[cfg(feature="motion-trace")]
        let cursor=cursor && !(trace_enabled &&
            std::env::var("VRCAST_SYNTHETIC_WGC_NO_CURSOR").as_deref()==Ok("1"));
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        #[cfg(feature="motion-trace")]
        if trace_enabled {
            eprintln!("capture_motion pool_buffers={buffers} cursor={:?} region_mode={:?}",
                session.IsCursorCaptureEnabled().ok(),session.DirtyRegionMode().ok().map(|m|m.0));
            motion_trace::measure_interval(&session, fps);
        } else {
            tune_capture(&session, fps);
        }
        #[cfg(not(feature="motion-trace"))]
        tune_capture(&session, fps);
        #[cfg(feature="motion-trace")]
        let arrival=if trace_enabled {motion_trace::ArrivalProbe::listen(&frames)?}else{None};
        let pool = CapturePool { frames, session, #[cfg(feature="motion-trace")] arrival };
        pool.session.StartCapture()?;
        Ok(pool)
    };
    let mut pool = start_pool(item_size)?;
    #[cfg(feature="motion-trace")]
    if trace_enabled {
        eprintln!("capture_clock begin pid={} wall_us={}",std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros());
    }
    #[cfg(feature="motion-trace")]
    if let Some(control) = threading {
        eprintln!("capture_motion threading after_start={}",unsafe { control.GetMultithreadProtected().as_bool() });
    }
    let mut reopen_budget = ReopenBudget::default();
    let mut reopened: Option<Instant> = None;

    let mut staging: Option<(u32, u32, ID3D11Texture2D)> = None;
    let mut pool_size = item_size;
    let mut last_visibility_check = Instant::now();

    // Масштабирование и перевод в NV12 отдаём видеокарте. Если она этого не
    // умеет (старый драйвер, программный адаптер), остаётся прежний путь через
    // процессор — он медленнее, но работает везде.
    let init_scaler = |width, height| {
        if software { return None; }
        scaler::Scaler::new(&device, &context, width, height, output_width, output_height).ok()
    };
    let mut gpu = init_scaler(item_size.Width.max(1) as u32, item_size.Height.max(1) as u32);
    if gpu.is_none() { eprintln!("GPU scaling unavailable, using CPU path"); }
    let mut gpu_errors = 0u32;
    let mut последнее_состояние = "visible";
    // Кадр уходит в NV12: яркость плюс вдвое меньшая цветовая плоскость.
    // Это втрое меньше данных через канал, чем сырой BGRA, и ровно тот формат,
    // который нужен кодировщику — лишнего перевода уже не будет.
    let mut latest = vec![0u8; scaler::nv12_size(output_width, output_height)];
    let серый = output_width as usize * output_height as usize;
    for byte in latest[..серый].iter_mut() { *byte = 20; }
    for byte in latest[серый..].iter_mut() { *byte = 128; }
    let mut bgra = Vec::new();
    let mut sampling = Sampling::default();

    // Пока мы держим сессию захвата, Windows рисует вокруг окна жёлтую рамку и
    // сама её убирает, когда сессия закрыта. При жёстком убийстве процесса
    // закрытия не происходит, и рамка оставалась висеть на окне ещё долго после
    // выхода из программы. Поэтому слушаем свой ввод: как только тот, кто нас
    // запустил, закрывает канал, выходим сами — и рамка исчезает вместе с нами.
    let stop = Arc::new(AtomicBool::new(false));
    let trace_cut = Arc::new(AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        let trace_cut = Arc::clone(&trace_cut);
        thread::spawn(move || {
            let mut probe = [0u8; 1];
            let mut input = io::stdin();
            while let Ok(read) = input.read(&mut probe) {
                if read == 0 { break; }
                if probe[0]==b'T' {trace_cut.store(true,Ordering::Relaxed);}
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    let frame_duration = Duration::from_secs_f64(1.0 / fps as f64);
    let counter_frequency = performance_counter_frequency();
    let mut cadence = FrameCadence::new(frame_duration);
    let mut next_frame = Instant::now();
    let capture_started = Instant::now();
    #[cfg(feature="motion-trace")]
    let process_cost = motion_trace.as_ref().and_then(|_| motion_trace::ProcessCost::read());
    let mut resize_after = capture_started;
    let mut resize = None;
    let mut last_report = capture_started;
    let mut stats = std::env::args().any(|value| value == "--stats").then(CaptureStats::default);
    let stats_stage = match argument("--stats-stage").as_deref() {
        Some("broadcast") => "broadcast",
        Some("snapshot") => "snapshot",
        Some("private") => "private",
        _ => "direct",
    };
    #[cfg(feature="motion-trace")]
    let force_drain = motion_trace.is_some()
        && std::env::var("VRCAST_SYNTHETIC_WGC_DRAIN").as_deref() == Ok("1");
    #[cfg(feature="motion-trace")]
    let test_loss = motion_trace.is_some()
        && matches!(std::env::var("VRCAST_SYNTHETIC_WGC_LOSS").as_deref(), Ok("1" | "2" | "3"));
    #[cfg(not(feature="motion-trace"))]
    let force_drain = false;
    #[cfg(feature="motion-trace")]
    if motion_trace.is_some() {
        eprintln!("capture_motion selection={}", if force_drain { "drain" } else { "cadence" });
    }
    let mut has_frame = false;
    let mut announced = false;
    let (mut output_index,mut record_until)=(0u64,0u64);
    // Every raw frame is flushed immediately. A two-frame BufWriter made
    // an extra full-frame copy even when the pipe could accept it directly.
    let mut stdout = io::stdout().lock();
    loop {
        if stop.load(Ordering::Relaxed) { break; }
        let frame_started = stats.as_ref().map(|_| Instant::now());
        let mut fresh = false;
        if last_visibility_check.elapsed() >= Duration::from_millis(250) {
            last_visibility_check = Instant::now();
            // О сворачивании и закрытии окна сообщаем сами. Раньше об этом
            // спрашивал отдельный процесс раз в три секунды — лишний запуск
            // на ровном месте, притом что мы держим окно и знаем о нём всё.
            let существует = unsafe { IsWindow(Some(hwnd)).as_bool() };
            let свёрнуто = существует && unsafe { IsIconic(hwnd).as_bool() };
            let состояние = if !существует { "gone" } else if свёрнуто { "minimized" } else { "visible" };
            if состояние != последнее_состояние {
                последнее_состояние = состояние;
                eprintln!("state={состояние}");
            }
            if !существует || (!свёрнуто && !selectable(hwnd, expected_pid)) { break; }
            // A lost device can stop producing frames altogether. Distinguish
            // removal from an unchanged desktop or a minimized window.
            unsafe { device.GetDeviceRemovedReason()?; }
        }
        #[cfg(feature="motion-trace")]
        if test_loss && motion_trace::close_requested(hwnd)? {
            pool.frames.Close()?;
            eprintln!("capture_motion fault=closed_pool result={:?}",
                pool.frames.TryGetNextFrame().err().map(|error| error.code()));
        }
        #[cfg(feature="motion-trace")]
        let read=if let Some(probe)=&mut pool.arrival {
            probe.read(&pool.frames,next_frame)
        }else{capture_result(pool.frames.TryGetNextFrame())};
        #[cfg(not(feature="motion-trace"))]
        let read=capture_result(pool.frames.TryGetNextFrame());
        let frame = match read {
            Ok(frame) => frame,
            Err(error) if error.code() == RO_E_CLOSED && has_frame
                && reopened.is_none()
                && !stop.load(Ordering::Relaxed) && selectable(hwnd, expected_pid)
                && !unsafe { IsIconic(hwnd).as_bool() }
                && reopen_budget.reserve(Instant::now()) => {
                // Reopen only this capture item, with the original device and
                // dimensions. Keep stdout, FFmpeg and the audio clock alive.
                // Repeat failure or a missing first frame goes to the bounded
                // producer retry path rather than looping on a dead session.
                unsafe { device.GetDeviceRemovedReason()?; }
                reopened = Some(Instant::now());
                drop(pool);
                pool = start_pool(pool_size)?;
                cadence.last_output = None;
                None
            }
            Err(error) if error.code()==RO_E_CLOSED && can_handoff && has_frame
                && !stop.load(Ordering::Relaxed) && selectable(hwnd,expected_pid) => {
                // The in-place budget is exhausted. Keep the existing raw
                // pipe (and the independent audio clock) alive only until
                // the parent switches to a fresh producer or the grace
                // period ends. Never revisit any other window or device.
                eprintln!("capture_pool replace");
                let until=Instant::now()+Duration::from_millis(850);
                while !stop.load(Ordering::Relaxed) && Instant::now()<until && selectable(hwnd,expected_pid) {
                    if stdout.write_all(&latest).and_then(|_|stdout.flush()).is_err() {break;}
                    next_frame=next_deadline(next_frame,frame_duration,Instant::now());
                    thread::sleep(next_frame.saturating_duration_since(Instant::now()));
                }
                break;
            }
            Err(error) => return Err(error),
        };
        if let Some(frame) = frame {
            let mut timestamp = frame_time(&frame);
            let now = counter_frequency.and_then(frame_time_now);
            #[cfg(feature="motion-trace")]
            let mut trace_frame = motion_trace.as_mut()
                .map(|trace| trace.frame(&frame,timestamp,now,capture_started.elapsed(),frame_duration));
            let newer = if force_drain || cadence.wants_newer(timestamp, now) {
                match capture_result(pool.frames.TryGetNextFrame()) {
                    // Finish the valid frame. A closed queue will be
                    // handled by the primary read on the next tick.
                    Err(error) if error.code() == RO_E_CLOSED => None,
                    result => result?,
                }
            } else {
                None
            };
            let frame = match newer {
                Some(newer) => {
                    #[cfg(feature="motion-trace")]
                    let newer_dequeue = motion_trace.as_ref().map(|_| capture_started.elapsed());
                    #[cfg(feature="motion-trace")]
                    if let (Some(trace), Some(stamp)) = (&mut motion_trace, trace_frame) {
                        trace.dropped(&cadence, timestamp, now, force_drain);
                        trace.discard(&frame, stamp, &device, &context);
                    }
                    drop(frame);
                    if let Some(stats) = stats.as_mut() { stats.queue_replaced += 1; }
                    timestamp = frame_time(&newer);
                    #[cfg(feature="motion-trace")]
                    if let (Some(trace), Some(dequeued)) = (&mut motion_trace, newer_dequeue) {
                        trace_frame = Some(trace.frame(&newer,timestamp,counter_frequency.and_then(frame_time_now),
                            dequeued,frame_duration));
                    }
                    newer
                }
                None => frame,
            };
            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let content = frame.ContentSize()?;
            let mut описание = D3D11_TEXTURE2D_DESC::default();
            unsafe { source.GetDesc(&mut описание); }
            if content.Width > 0 && content.Height > 0 {
                resize = (content.Width != pool_size.Width || content.Height != pool_size.Height).then_some(content);
            }
            // WGC clips growing windows to the old pool allocation. Keep the
            // last complete picture until the pool can deliver the whole frame.
            if complete_content(content, &описание) {
                // GPU readback can take several output periods under load.
                // Let the outgoing encoder stop at this capture timestamp
                // before a newer picture overtakes this first surface.
                if can_handoff && !announced && !has_frame {
                    if let Some(time)=timestamp {
                        eprintln!("capture_pending {time}");
                        announced=true;
                    }
                }
                if let Some(масштабатор) = gpu.as_mut() {
                    if описание.Width != масштабатор.source_width() || описание.Height != масштабатор.source_height() {
                        gpu = init_scaler(описание.Width, описание.Height);
                    }
                    let итог = gpu.as_mut().map(|м| м.blit(&device, &context, &source,
                        content.Width as u32, content.Height as u32, &mut latest));
                    match итог {
                        Some(Ok(())) => { fresh = true; gpu_errors = 0; }
                        Some(Err(ошибка)) => {
                            gpu_errors += 1;
                            // Одиночный отказ — это кадр не того размера на стыке,
                            // такой просто пропускаем. Пять подряд означают, что
                            // видеокарта этого не умеет: уходим на процессор.
                            if gpu_errors >= 5 {
                                eprintln!("GPU scaling failed ({ошибка}), switching to CPU path");
                                gpu = None;
                            }
                        }
                        None => {}
                    }
                }
                if gpu.is_none() {
                    let (w, h) = (описание.Width, описание.Height);
                    if !matches!(&staging, Some((sw, sh, _)) if (*sw, *sh) == (w, h)) {
                        let desc = D3D11_TEXTURE2D_DESC {
                            Width: w, Height: h, MipLevels: 1, ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_STAGING,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            ..Default::default()
                        };
                        let mut next = None;
                        unsafe { device.CreateTexture2D(&desc, None, Some(&mut next))?; }
                        staging = next.map(|texture| (w, h, texture));
                    }
                    let (_, _, readback) = staging.as_ref().ok_or_else(windows::core::Error::empty)?;
                    bgra.resize(output_width as usize * output_height as usize * 4, 0);
                    unsafe { context.CopyResource(readback, &source); }
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    // This is a blocking map. A failure is not an empty WGC
                    // queue, even when the device itself is still alive.
                    unsafe { context.Map(readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?; }
                    {
                        let source_width = content.Width as usize;
                        let source_height = content.Height as usize;
                        // Держим ресурс открытым только на время копирования в память процесса.
                        let copied = unsafe {
                            #[cfg(feature="motion-trace")]
                            if let (Some(trace), Some(stamp)) = (&mut motion_trace, trace_frame) {
                                trace.chosen(motion_marker_bgra(&mapped, source_width, source_height), stamp);
                            }
                            let copied = copy_bgra(&mapped, source_width, source_height, output_width, output_height, &mut bgra, &mut sampling);
                            context.Unmap(readback, 0);
                            copied
                        };
                        if !copied { return Err(windows::core::Error::empty()); }
                        bgra_to_nv12(&bgra, output_width as usize, output_height as usize, &mut latest);
                        fresh = true;
                    }
                }
            } else if let Some(stats) = stats.as_mut() {
                stats.incomplete += 1;
            }
            if fresh {
                #[cfg(feature="motion-trace")]
                if let Some(trace) = &mut motion_trace {
                    if let (Some(stamp), true) = (trace_frame, gpu.is_some()) {
                        trace.chosen_gpu(&frame, stamp, &device, &context);
                    }
                    trace.verify_checkout(&frame, &device, &context);
                    trace.set_output_frame(trace_frame);
                }
                cadence.last_output = timestamp;
                if let (Some(stats), Some(now), Some(timestamp)) = (&mut stats, now, timestamp) {
                    stats.max_frame_age_us = stats.max_frame_age_us.max(now.saturating_sub(timestamp) / 10);
                }
            }
        }
        // Recreate only after releasing the frame and its surface. The live
        // pipe keeps its original dimensions and frame rate across the resize.
        if let Some(size) = resize.filter(|_| Instant::now() >= resize_after) {
            // A live drag can report a different size on every frame. Bound
            // the allocation rate of the capture pool and GPU scaler.
            resize_after = Instant::now() + Duration::from_millis(100);
            if let Err(error) = pool.frames.Recreate(&winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, buffers, size) {
                unsafe { device.GetDeviceRemovedReason()?; }
                return Err(error);
            } else {
                resize = None;
                cadence.last_output = None;
                if let Some(stats) = stats.as_mut() { stats.resized += 1; }
                pool_size = size;
                gpu = init_scaler(size.Width as u32, size.Height as u32);
                gpu_errors = 0;
                if gpu.is_some() {
                    staging = None;
                    bgra = Vec::new();
                }
            }
        }
        if let Some(started) = reopened {
            let wait = started.elapsed();
            if fresh {
                eprintln!("capture_pool recovered_ms={}", wait.as_millis());
                reopened = None;
            } else if wait >= Duration::from_secs(2) {
                return Err(windows::core::Error::from_hresult(RO_E_CLOSED));
            }
        }
        has_frame |= fresh;
        if has_frame || capture_started.elapsed() >= Duration::from_secs(1) {
            // Report the first image, and a short series only when the
            // owner is opening a replacement. No per-frame IPC in steady
            // state. These are capture timestamps, not pixel samples.
            if can_handoff {
                if trace_cut.load(Ordering::Relaxed) {
                    trace_cut.store(false,Ordering::Relaxed);
                    record_until=output_index+2*u64::from(fps);
                }
                if output_index==0 || output_index<record_until {
                    if let Some(time)=cadence.last_output {eprintln!("capture_time {output_index} {time}");}
                }
                output_index+=1;
            }
            let write_started = stats.as_ref().map(|_| Instant::now());
            #[cfg(feature="motion-trace")]
            if trace_enabled && stats.as_ref().is_some_and(|s|s.submitted==0) {
                eprintln!("capture_clock first pid={} frame_us={} qpc_us={} wall_us={}",
                    std::process::id(),cadence.last_output.unwrap_or(0)/10,
                    counter_frequency.and_then(frame_time_now).unwrap_or(0)/10,
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros());
            }
            let written = stdout.write_all(&latest).and_then(|_| stdout.flush());
            if let (Some(stats), Some(frame), Some(write)) = (stats.as_mut(), frame_started, write_started) {
                let elapsed = write.elapsed();
                stats.max_write = stats.max_write.max(elapsed);
                if elapsed >= Duration::from_millis(100) {
                    eprintln!("capture_pipe_wait stage={stats_stage} start_ms={} duration_us={} next_frame={} fresh={fresh} ok={}",
                        write.duration_since(capture_started).as_millis(), elapsed.as_micros(), stats.submitted,
                        written.is_ok());
                }
                if written.is_ok() {
                    #[cfg(feature="motion-trace")]
                    if trace_enabled {stats.tail[stats.submitted as usize%16]=cadence.last_output.unwrap_or(0)/10;}
                    stats.submitted += 1;
                    stats.repeated += (!fresh) as u64;
                    if fresh && stats.first_ms.is_none() {
                        stats.first_ms = Some(write.duration_since(capture_started).as_millis());
                    }
                }
                stats.max_capture = stats.max_capture.max(write.duration_since(frame));
            }
            if written.is_err() { break; }
            #[cfg(feature="motion-trace")]
            if let Some(trace) = &mut motion_trace {
                let width = output_width as usize;
                let rows = motion_marker(width, output_height as usize, |x, y| latest[y * width + x]);
                trace.pipe(rows, capture_started.elapsed());
            }
        }
        // Пока нет первого кадра, также соблюдаем частоту эфира.
        let now = Instant::now();
        if let Some(stats) = stats.as_mut() {
            stats.late += (now > next_frame + frame_duration) as u64;
            if now.duration_since(last_report) >= Duration::from_secs(10) {
                stats.report(stats_stage, now.duration_since(capture_started));
                last_report = now;
            }
        }
        next_frame = next_deadline(next_frame, frame_duration, now);
        thread::sleep(next_frame.saturating_duration_since(Instant::now()));
    }
    // Явно закрываем сессию и пул: так Windows снимает жёлтую рамку сразу,
    // а не когда доберётся до окна следующая перерисовка.
    #[cfg(feature="motion-trace")]
    if let Some(cost) = process_cost { cost.report(); }
    drop(pool);
    if let Some(stats) = stats {
        #[cfg(feature="motion-trace")]
        if trace_enabled {
            eprintln!("capture_clock end pid={} count={} tail_us={:?}",std::process::id(),stats.submitted,stats.tail);
        }
        stats.report(stats_stage, capture_started.elapsed());
    }
    #[cfg(feature="motion-trace")]
    if let Some(trace) = motion_trace {
        trace.report();
    }
    Ok(())
}

#[derive(Default)]
struct Sampling {
    source: usize,
    offsets: Vec<usize>,
}

impl Sampling {
    fn offsets(&mut self, source: usize, scaled: usize) -> &[usize] {
        if source == scaled { return &[]; }
        if self.source != source || self.offsets.len() != scaled {
            self.source = source;
            self.offsets.clear();
            self.offsets.extend((0..scaled).map(|x| (x * source / scaled) * 4));
        }
        &self.offsets
    }
}

// Вызывающий код держит текстуру BGRA8 открытой для чтения. Размер
// содержимого ограничен размером текстуры, RowPitch учитывает выравнивание.
unsafe fn copy_bgra(mapped: &D3D11_MAPPED_SUBRESOURCE, source_width: usize, source_height: usize,
                    output_width: u32, output_height: u32, bgra: &mut [u8], sampling: &mut Sampling) -> bool {
    if source_width == 0 || source_height == 0 || mapped.pData.is_null()
        || output_width < 2 || output_height < 2 || (output_width | output_height) & 1 != 0
        || source_width > mapped.RowPitch as usize / 4
        || bgra.len() != output_width as usize * output_height as usize * 4 {
        return false;
    }
    let target = scaler::destination(source_width as u32, source_height as u32, output_width, output_height);
    let scaled_width = (target.right - target.left) as usize;
    let scaled_height = (target.bottom - target.top) as usize;
    let offset_x = target.left as usize;
    let offset_y = target.top as usize;
    if scaled_width != output_width as usize || scaled_height != output_height as usize {
        for pixel in bgra.chunks_exact_mut(4) { pixel.copy_from_slice(&[0x2c, 0x20, 0x24, 0xff]); }
    }
    // Compute the horizontal sampling positions once per size, rather
    // than doing a division per pixel. Reuse duplicated scanlines on upscale.
    let offsets = sampling.offsets(source_width, scaled_width);
    let stride = output_width as usize * 4;
    let mut previous = None;
    for destination_y in 0..scaled_height {
        let source_y = destination_y * source_height / scaled_height;
        let start = (destination_y + offset_y) * stride + offset_x * 4;
        let end = start + scaled_width * 4;
        if previous == Some(source_y) {
            bgra.copy_within(start-stride..end-stride, start);
            continue;
        }
        previous = Some(source_y);
        let source_row = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(source_y * mapped.RowPitch as usize), source_width * 4) };
        if scaled_width == source_width {
            bgra[start..end].copy_from_slice(source_row);
            continue;
        }
        for (dst, &src) in bgra[start..end].chunks_exact_mut(4).zip(offsets) {
            dst.copy_from_slice(&source_row[src..src + 4]);
        }
    }
    true
}

// Limited-range BT.601, matching the original coefficients. Width and
// height are even for NV12. Integer sums avoid four float conversions per
// chroma sample and the row slices let the compiler vectorize the hot loops.
fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, out: &mut [u8]) {
    debug_assert_eq!((width | height) & 1, 0);
    debug_assert_eq!(bgra.len(), width * height * 4);
    debug_assert_eq!(out.len(), width * height * 3 / 2);
    let (luma, chroma) = out.split_at_mut(width * height);
    for (y, p) in luma.iter_mut().zip(bgra.chunks_exact(4)) {
        *y = (16 + (257 * p[2] as u32 + 504 * p[1] as u32 + 98 * p[0] as u32) / 1000) as u8;
    }
    for (rows, uv) in bgra.chunks_exact(width * 8).zip(chroma.chunks_exact_mut(width)) {
        let (top, bottom) = rows.split_at(width * 4);
        for ((a,b), pair) in top.chunks_exact(8).zip(bottom.chunks_exact(8)).zip(uv.chunks_exact_mut(2)) {
            let sum = |i: usize| a[i] as i32 + a[i+4] as i32 + b[i] as i32 + b[i+4] as i32;
            let (blue, green, red) = (sum(0), sum(1), sum(2));
            pair[0] = ((512000 - 148 * red - 291 * green + 439 * blue) / 4000) as u8;
            pair[1] = ((512000 + 439 * red - 368 * green - 71 * blue) / 4000) as u8;
        }
    }
}

#[cfg(test)]
fn reference_bgra_to_nv12(bgra: &[u8], width: usize, height: usize, out: &mut [u8]) {
    let плоскость = width * height;
    for y in 0..height {
        for x in 0..width {
            let p = (y * width + x) * 4;
            let (b, g, r) = (bgra[p] as f32, bgra[p + 1] as f32, bgra[p + 2] as f32);
            let яркость = 16.0 + 0.257 * r + 0.504 * g + 0.098 * b;
            out[y * width + x] = яркость.clamp(0.0, 255.0) as u8;
        }
    }
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let mut сумма = (0.0f32, 0.0f32, 0.0f32);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = ((y + dy).min(height - 1) * width + (x + dx).min(width - 1)) * 4;
                сумма.0 += bgra[p] as f32;
                сумма.1 += bgra[p + 1] as f32;
                сумма.2 += bgra[p + 2] as f32;
            }
            let (b, g, r) = (сумма.0 / 4.0, сумма.1 / 4.0, сумма.2 / 4.0);
            let u = 128.0 - 0.148 * r - 0.291 * g + 0.439 * b;
            let v = 128.0 + 0.439 * r - 0.368 * g - 0.071 * b;
            let сдвиг = плоскость + (y / 2) * width + x;
            out[сдвиг] = u.clamp(0.0, 255.0) as u8;
            out[сдвиг + 1] = v.clamp(0.0, 255.0) as u8;
        }
    }
}

// Проверка обработки кадров без запуска захвата или видеокарты.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_isolate_microsoft_basic_render_devices() {
        assert!(basic_renderer(0x1414,0x008c));
        assert!(!basic_renderer(0x1414,0x008e));
        for vendor in [0x10de,0x1002,0x8086,0] {
            assert!(!basic_renderer(vendor,0x008c));
        }
    }

    #[test]
    fn nv12_integer_path_matches_reference() {
        let time_conversion = |convert: fn(&[u8],usize,usize,&mut [u8]), bgra: &[u8], w, h, out: &mut [u8]| {
            let start = Instant::now();
            convert(std::hint::black_box(bgra),w,h,std::hint::black_box(out));
            start.elapsed().as_micros()
        };
        let sizes = if cfg!(debug_assertions) {
            &[(322usize,182usize)][..]
        } else {
            &[(854usize,480usize),(1280,720),(1920,1080)][..]
        };
        for &(w,h) in sizes {
            let mut bgra = vec![0; w*h*4];
            let mut sample = 117u32;
            for byte in &mut bgra {
                sample = sample.wrapping_mul(1664525).wrapping_add(1013904223);
                *byte = (sample >> 24) as u8;
            }
            let mut expected = vec![0; w*h*3/2];
            let mut actual = vec![0; expected.len()];
            let mut old = vec![];
            let mut new = vec![];
            for i in 0..if cfg!(debug_assertions) { 1 } else { 14 } {
                let mut baseline = || time_conversion(reference_bgra_to_nv12,&bgra,w,h,&mut expected);
                let mut candidate = || time_conversion(bgra_to_nv12,&bgra,w,h,&mut actual);
                if i%2==0 {
                    old.push(baseline());
                    new.push(candidate());
                } else {
                    new.push(candidate());
                    old.push(baseline());
                }
            }
            old.sort_unstable();
            new.sort_unstable();
            let delta = expected.iter().zip(&actual).map(|(a,b)|a.abs_diff(*b)).max().unwrap();
            println!("PIXELS {w}x{h} old_us={} new_us={} max_delta={delta}", old[old.len()/2], new[new.len()/2]);
            assert!(delta<=1);
        }
    }

    #[test]
    #[ignore = "Windows VM, software Direct3D device only"]
    fn warp_texture_readback() -> Result<()> {
        let (device, context, software) = capture_device(true)?;
        assert!(software);
        let (width, height) = (330, 186);
        let mut pixels = vec![0u8; width * height * 4];
        for row in pixels.chunks_exact_mut(width * 4) {
            row[width * 2..].fill(0xff);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32, Height: height as u32, MipLevels: 1, ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(), SysMemPitch: (width * 4) as u32, SysMemSlicePitch: 0
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut texture))?; }
        let texture = texture.ok_or_else(windows::core::Error::empty)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mut bgra = vec![0; pixels.len()];
        unsafe {
            context.Map(&texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            assert!(copy_bgra(&mapped, width, height, width as u32, height as u32, &mut bgra, &mut Sampling::default()));
            context.Unmap(&texture, 0);
        }
        assert_eq!(bgra, pixels);
        let mut nv12 = vec![0; scaler::nv12_size(width as u32, height as u32)];
        bgra_to_nv12(&bgra, width, height, &mut nv12);
        assert_eq!(nv12[0], 16);
        assert!(nv12[width - 1] >= 234);
        Ok(())
    }

    #[test]
    fn capture_pool_recovery_accepts_a_short_burst_but_never_loops() {
        let mut budget = ReopenBudget::default();
        let now = Instant::now();
        assert!(budget.reserve(now));
        assert!(budget.reserve(now + Duration::from_millis(700)));
        assert!(!budget.reserve(now + Duration::from_secs(59)));
        assert!(budget.reserve(now + Duration::from_secs(60)));
        assert!(!budget.reserve(now + Duration::from_millis(60_500)));
        assert!(budget.reserve(now + Duration::from_millis(60_700)));
    }

    #[test]
    fn only_a_slow_60hz_capture_session_needs_tuning() {
        for fps in [24, 30, 50, 90, 120] {
            assert_eq!(preferred_interval(fps, 160_000), None);
        }
        for current in [0, 10_000, 120_000, 150_000] {
            assert_eq!(preferred_interval(60, current), None);
        }
        assert_eq!(preferred_interval(60, 160_000), Some(150_000));
    }

    #[test]
    fn a_closed_pool_is_not_an_empty_queue() {
        use windows::{core::Error, Win32::Foundation::{RO_E_CLOSED, E_FAIL}};
        assert_eq!(capture_result(Ok(7)).unwrap(), Some(7));
        assert!(capture_result::<()>(Err(Error::empty())).unwrap().is_none());
        for code in [RO_E_CLOSED, E_FAIL] {
            assert_eq!(capture_result::<()>(Err(Error::from_hresult(code))).unwrap_err().code(), code);
        }
    }

    #[test]
    fn incomplete_wgc_surface_is_never_scaled_to_a_full_frame() {
        let texture = D3D11_TEXTURE2D_DESC { Width: 641, Height: 361, ..Default::default() };
        for (width, height, complete) in [
            (641, 361, true), (413, 279, true), (642, 361, false),
            (641, 362, false), (640, 0, false), (-1, 359, false),
        ] {
            let size = SizeInt32 { Width: width, Height: height };
            assert_eq!(complete_content(size, &texture), complete, "content {width}x{height}");
        }
    }

    #[test]
    fn nv12_even_dimensions_and_last_pixel() {
        assert_eq!(output_dimension(1), 64);
        assert_eq!(output_dimension(1921), 1920);
        let w = output_dimension(65);
        let h = output_dimension(67);
        let mut frame = vec![0; scaler::nv12_size(w, h)];
        let bgra = vec![0; (w * h * 4) as usize];
        bgra_to_nv12(&bgra, w as usize, h as usize, &mut frame);
        let (y, uv) = frame.split_at((w * h) as usize);
        assert!(y.iter().all(|&b| b == 16));
        assert!(uv.iter().all(|&b| b == 128));
    }

    #[test]
    fn cpu_copy_observes_pitch_and_clears_old_frame_on_resize() {
        let mut pixels = [0xffu8; 24];
        pixels[0..8].fill(1);
        pixels[12..20].fill(2);
        let mapped = D3D11_MAPPED_SUBRESOURCE {
            pData: pixels.as_mut_ptr().cast(), RowPitch: 12, ..Default::default()
        };
        let mut dst = [0u8; 32];
        let mut sampling = Sampling::default();
        // Первая строка растягивается на всю ширину. После смены формата
        // копируем без масштабирования, оставляем поля и пропускаем padding.
        assert!(unsafe { copy_bgra(&mapped, 2, 1, 4, 2, &mut dst, &mut sampling) });
        assert_eq!(dst, [1; 32]);
        assert!(unsafe { copy_bgra(&mapped, 2, 2, 4, 2, &mut dst, &mut sampling) });
        for row in [0, 1] {
            let data = &dst[row * 16..row * 16 + 16];
            assert_eq!(&data[..8], &[row as u8 + 1; 8]);
            assert_eq!(&data[8..12], &[0x2c, 0x20, 0x24, 0xff]);
            assert_eq!(&data[12..16], &data[8..12]);
        }
        let previous = dst;
        assert!(!unsafe { copy_bgra(&mapped, 4, 2, 4, 2, &mut dst, &mut sampling) });
        assert_eq!(dst,previous);
    }

    #[test]
    fn cpu_and_video_processor_share_nv12_edges_without_chroma_bleed() {
        for (sw,sh,w,h,expected) in [
            (4,3,854,480,[106,0,746,480]),
            (9,16,1280,720,[438,0,842,720]),
            (16,9,640,486,[0,62,640,422]),
            (16,9,1920,1080,[0,0,1920,1080]),
        ] {
            let r = scaler::destination(sw,sh,w,h);
            assert_eq!([r.left,r.top,r.right,r.bottom],expected);
            let mut input = [0u8,0,255,255].repeat((sw*sh) as usize);
            let mapped = D3D11_MAPPED_SUBRESOURCE {
                pData:input.as_mut_ptr().cast(), RowPitch:4*sw, ..Default::default()
            };
            let mut bgra = vec![0u8;(w*h*4) as usize];
            assert!(unsafe { copy_bgra(&mapped,sw as usize,sh as usize,w,h,&mut bgra,&mut Sampling::default()) });
            let mut nv12 = vec![0u8;scaler::nv12_size(w,h)];
            bgra_to_nv12(&bgra,w as usize,h as usize,&mut nv12);
            let uv = &nv12[(w*h) as usize..];
            let first = (r.top as usize/2)*w as usize + r.left as usize;
            let picture = &uv[first..first+2];
            let border = &uv[..2];
            if first>0 { assert_ne!(picture,border); }
            for (i,pair) in uv.chunks_exact(2).enumerate() {
                let x = (2*i % w as usize) as i32;
                let y = (2*(2*i / w as usize)) as i32;
                let inside = (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y);
                assert_eq!(pair,if inside {picture}else{border},"chroma at {x},{y} in {w}x{h}");
            }
        }
    }

    #[test]
    fn near_rate_bursts_fill_an_empty_tick_without_discarding_motion() {
        use std::collections::VecDeque;

        for fps in [30, 60] {
            let period = Duration::from_secs_f64(1.0 / fps as f64);
            let ticks = (period.as_nanos() / 100) as i64;
            let start = 2 * ticks;
            let arrivals: [&[i64]; 6] = [&[0], &[], &[1, 2], &[3], &[4], &[]];
            let play = |always_drain| {
                let mut cadence = FrameCadence::new(period);
                let mut queue = VecDeque::new();
                let mut output = Vec::new();
                for (slot, batch) in arrivals.iter().enumerate() {
                    let now = start + slot as i64 * ticks + ticks / 4;
                    queue.extend(batch.iter().map(|tick| start + tick * ticks));
                    assert!(queue.len() <= 2);
                    if let Some(first) = queue.pop_front() {
                        let chosen = if always_drain || cadence.wants_newer(Some(first), Some(now)) {
                            queue.pop_front().unwrap_or(first)
                        } else {
                            first
                        };
                        assert!(now - chosen <= cadence.maximum_age);
                        cadence.last_output = Some(chosen);
                    }
                    output.push((cadence.last_output.unwrap() - start) / ticks);
                }
                output
            };
            assert_eq!(play(false), [0, 0, 1, 2, 3, 4], "{fps} fps");
            assert_eq!(play(true), [0, 0, 2, 3, 4, 4], "{fps} fps");
        }
    }

    #[test]
    fn frame_cadence_drains_fast_sources_stale_frames_and_invalid_timestamps() {
        for fps in [30, 60] {
            let period = Duration::from_secs_f64(1.0 / fps as f64);
            let ticks = (period.as_nanos() / 100) as i64;
            let last = 4 * ticks;
            let mut cadence = FrameCadence::new(period);
            assert!(cadence.wants_newer(Some(last), Some(last + ticks / 4)));
            cadence.last_output = Some(last);

            let fast = last + ticks / 2;
            assert!(cadence.wants_newer(Some(fast), Some(last + ticks)));
            let slow = last + 2 * ticks;
            assert!(!cadence.wants_newer(Some(slow), Some(slow + ticks / 4)));
            assert!(cadence.wants_newer(Some(slow), Some(slow + 2 * ticks)));
            assert!(cadence.wants_newer(Some(last - 1), Some(last + ticks)));
            assert!(cadence.wants_newer(Some(slow), Some(slow - 1)));
            assert!(cadence.wants_newer(None, Some(slow)));
            assert!(cadence.wants_newer(Some(slow), None));
        }
    }

    #[test]
    fn deadline_is_stable_and_does_not_accumulate_stalled_frames() {
        for fps in [5, 30, 60, 120] {
            let period = Duration::from_secs_f64(1.0 / fps as f64);
            let start = Instant::now();
            let mut deadline = start;
            for _ in 0..600 {
                deadline = next_deadline(deadline, period, deadline + period / 3);
            }
            assert_eq!(deadline, start + period * 600);
            let delayed = deadline + period * 10;
            assert_eq!(next_deadline(deadline, period, delayed), delayed + period);
        }
    }
}
