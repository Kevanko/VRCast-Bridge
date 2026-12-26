mod scaler;

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface, Result};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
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

fn next_deadline(previous: Instant, period: Duration, now: Instant) -> Instant {
    let next = previous + period;
    if next + period <= now { now + period } else { next }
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
    if !selectable(hwnd, expected_pid) {
        return Err(windows::core::Error::new(windows::core::HRESULT(0x80070005u32 as i32), "Окно недоступно для захвата"));
    }
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)?; }
    let output_width = output_dimension(argument("--width").and_then(|v| v.parse().ok()).unwrap_or(1280));
    let output_height = output_dimension(argument("--height").and_then(|v| v.parse().ok()).unwrap_or(720));
    let fps = argument("--fps").and_then(|v| v.parse::<u32>().ok()).unwrap_or(30).clamp(1, 120);

    let (device, context, software) = capture_device(std::env::args().any(|value| value == "--warp"))?;
    if software { eprintln!("Windows software rendering (WARP)"); }
    let dxgi_device: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
    let winrt_device: IDirect3DDevice = inspectable.cast()?;

    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
    let item_size = item.Size()?;
    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, item_size)?;
    let session = frame_pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsCursorCaptureEnabled(true);
    session.StartCapture()?;

    let mut staging: Option<(u32, u32, ID3D11Texture2D)> = None;
    let mut pool_size = item_size;
    let mut last_size_check = Instant::now();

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

    // Пока мы держим сессию захвата, Windows рисует вокруг окна жёлтую рамку и
    // сама её убирает, когда сессия закрыта. При жёстком убийстве процесса
    // закрытия не происходит, и рамка оставалась висеть на окне ещё долго после
    // выхода из программы. Поэтому слушаем свой ввод: как только тот, кто нас
    // запустил, закрывает канал, выходим сами — и рамка исчезает вместе с нами.
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let mut probe = [0u8; 1];
            let mut input = io::stdin();
            while let Ok(read) = input.read(&mut probe) {
                if read == 0 { break; }
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    let frame_duration = Duration::from_secs_f64(1.0 / fps as f64);
    let mut next_frame = Instant::now();
    let capture_started = Instant::now();
    let mut has_frame = false;
    let mut stdout = io::BufWriter::with_capacity(latest.len() * 2, io::stdout().lock());
    loop {
        if stop.load(Ordering::Relaxed) { break; }
        // Окно поменяло размер — пересоздаём только пул кадров и приёмник.
        // Раньше про это узнавала программа снаружи и перезапускала захват
        // целиком: новый процесс, новый кодировщик, разрыв в эфире на секунду.
        // Здесь же смена размера обходится одним кадром.
        // Размер спрашиваем не чаще четырёх раз в секунду. Этот вопрос уходит
        // в поток чужого окна, и пока окно тащат за угол, ответа можно ждать
        // долго — цикл захвата вставал вместе с ним, и эфир замирал на всё
        // время перетаскивания.
        let пора_проверить = last_size_check.elapsed() >= Duration::from_millis(250);
        if пора_проверить {
            last_size_check = Instant::now();
            // О сворачивании и закрытии окна сообщаем сами. Раньше об этом
            // спрашивал отдельный процесс раз в три секунды — лишний запуск
            // на ровном месте, притом что мы держим окно и знаем о нём всё.
            let существует = unsafe { IsWindow(Some(hwnd)).as_bool() };
            let свёрнуто = существует && unsafe { IsIconic(hwnd).as_bool() };
            let состояние = if !существует { "gone" } else if свёрнуто { "minimized" } else { "visible" };
            if !свёрнуто && !selectable(hwnd, expected_pid) { break; }
            if состояние != последнее_состояние {
                последнее_состояние = состояние;
                eprintln!("state={состояние}");
                if !существует { break; }
            }
        }
        if пора_проверить {
            if let Ok(current) = item.Size() {
                if (current.Width != pool_size.Width || current.Height != pool_size.Height)
                    && current.Width > 0 && current.Height > 0
                    && frame_pool.Recreate(&winrt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, current).is_ok()
                {
                    pool_size = current;
                    gpu = init_scaler(current.Width as u32, current.Height as u32);
                    gpu_errors = 0;
                    if gpu.is_some() {
                        staging = None;
                        bgra = Vec::new();
                    }
                }
            }
        }
        if let Ok(frame) = frame_pool.TryGetNextFrame() {
            // В пуле два кадра. Если окно обновляется чаще эфира, масштабируем
            // только самый свежий, иначе очередь добавляет задержку.
            let frame = frame_pool.TryGetNextFrame().unwrap_or(frame);
            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let content = frame.ContentSize()?;
            // После пересоздания пула возможен кадр прежнего размера. Для
            // обоих путей важен размер текстуры, а не размеры окна или контента.
            let mut описание = D3D11_TEXTURE2D_DESC::default();
            unsafe { source.GetDesc(&mut описание); }
            if let Some(масштабатор) = gpu.as_mut() {
                if описание.Width != масштабатор.source_width() || описание.Height != масштабатор.source_height() {
                    gpu = init_scaler(описание.Width, описание.Height);
                }
                let итог = gpu.as_mut().map(|м| м.blit(&device, &context, &source,
                    content.Width.max(1) as u32, content.Height.max(1) as u32, &mut latest));
                match итог {
                    Some(Ok(())) => { has_frame = true; gpu_errors = 0; }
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
                if unsafe { context.Map(readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_ok() {
                    let source_width = (content.Width.max(1) as u32).min(w) as usize;
                    let source_height = (content.Height.max(1) as u32).min(h) as usize;
                    // Держим ресурс открытым только на время копирования в память процесса.
                    unsafe {
                        copy_bgra(&mapped, source_width, source_height, output_width, output_height, &mut bgra);
                        context.Unmap(readback, 0);
                    }
                    bgra_to_nv12(&bgra, output_width as usize, output_height as usize, &mut latest);
                    has_frame = true;
                }
            }
        }
        if has_frame || capture_started.elapsed() >= Duration::from_secs(1) {
            if stdout.write_all(&latest).is_err() || stdout.flush().is_err() { break; }
        }
        // Пока нет первого кадра, также соблюдаем частоту эфира.
        next_frame = next_deadline(next_frame, frame_duration, Instant::now());
        thread::sleep(next_frame.saturating_duration_since(Instant::now()));
    }
    // Явно закрываем сессию и пул: так Windows снимает жёлтую рамку сразу,
    // а не когда доберётся до окна следующая перерисовка.
    let _ = session.Close();
    let _ = frame_pool.Close();
    Ok(())
}

// Вызывающий код держит текстуру BGRA8 открытой для чтения. Размер
// содержимого ограничен размером текстуры, RowPitch учитывает выравнивание.
unsafe fn copy_bgra(mapped: &D3D11_MAPPED_SUBRESOURCE, source_width: usize, source_height: usize,
                    output_width: u32, output_height: u32, bgra: &mut [u8]) {
    let scale = (output_width as f64 / source_width as f64).min(output_height as f64 / source_height as f64);
    let scaled_width = ((source_width as f64 * scale).round() as usize).max(1).min(output_width as usize);
    let scaled_height = ((source_height as f64 * scale).round() as usize).max(1).min(output_height as usize);
    let offset_x = (output_width as usize - scaled_width) / 2;
    let offset_y = (output_height as usize - scaled_height) / 2;
    if scaled_width != output_width as usize || scaled_height != output_height as usize {
        for pixel in bgra.chunks_exact_mut(4) { pixel.copy_from_slice(&[0x2c, 0x20, 0x24, 0xff]); }
    }
    for destination_y in 0..scaled_height {
        let source_y = destination_y * source_height / scaled_height;
        let source_row = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(source_y * mapped.RowPitch as usize), source_width * 4) };
        let destination_row = (destination_y + offset_y) * output_width as usize * 4;
        if scaled_width == source_width {
            let start = destination_row + offset_x * 4;
            bgra[start..start + source_row.len()].copy_from_slice(source_row);
            continue;
        }
        for destination_x in 0..scaled_width {
            let source_x = destination_x * source_width / scaled_width;
            let source_offset = source_x * 4;
            let destination_offset = destination_row + (destination_x + offset_x) * 4;
            bgra[destination_offset..destination_offset + 4].copy_from_slice(&source_row[source_offset..source_offset + 4]);
        }
    }
}

// Запасной путь: перевод BGRA в NV12 на процессоре по BT.601 — тем же
// уравнением, каким это сделал бы ffmpeg, если бы получал сырой BGRA.
fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, out: &mut [u8]) {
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
            copy_bgra(&mapped, width, height, width as u32, height as u32, &mut bgra);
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
        // Первая строка растягивается на всю ширину. После смены формата
        // копируем без масштабирования, оставляем поля и пропускаем padding.
        unsafe { copy_bgra(&mapped, 2, 1, 4, 2, &mut dst); }
        assert_eq!(dst, [1; 32]);
        unsafe { copy_bgra(&mapped, 2, 2, 4, 2, &mut dst); }
        for row in [0, 1] {
            let data = &dst[row * 16..row * 16 + 16];
            assert_eq!(&data[0..4], &[0x2c, 0x20, 0x24, 0xff]);
            assert_eq!(&data[4..12], &[row as u8 + 1; 8]);
            assert_eq!(&data[12..16], &data[0..4]);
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
