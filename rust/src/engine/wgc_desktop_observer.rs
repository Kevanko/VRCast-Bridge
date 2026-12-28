//! CI-only second view of the synthetic motion window through DXGI duplication.

use super::{COLS, COUNT_MASK, Invalid, ROWS, SOURCE_CODES, identify_cells};
use anyhow::{Context, Result, ensure};
use std::{
    fmt::Write as _,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    thread,
};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC},
                CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
                IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
            },
        },
        System::Performance::QueryPerformanceFrequency,
    },
    core::Interface,
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{ClientToScreen, MONITOR_DEFAULTTONULL, MonitorFromWindow},
    UI::WindowsAndMessaging::{GetClientRect, WindowFromPoint},
};

pub(super) struct Observer {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Observer {
    pub(super) fn start(window: usize) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let thread = thread::Builder::new().name("wgc-desktop-observer".into()).spawn(move || {
            if let Err(error) = observe(window as HWND, &running) {
                println!("WGC_OBSERVER outcome=inconclusive error={error:#}");
            }
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() && thread.join().is_err() {
            println!("WGC_OBSERVER outcome=inconclusive error=observer_thread_panicked");
        }
    }
}

fn output_for(window: HWND) -> Result<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> {
    // Both output and adapter must describe the monitor showing the test HWND.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    ensure!(!monitor.is_null(), "synthetic window is off screen");
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    for index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            result => result?,
        };
        for index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(index) } {
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                result => result?,
            };
            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor.0 == monitor && desc.AttachedToDesktop.as_bool() {
                return Ok((adapter, output.cast()?, desc));
            }
        }
    }
    anyhow::bail!("no DXGI output for the synthetic window's monitor")
}

fn client(window: HWND) -> Result<RECT> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: the test retains its process-local HWND and both buffers are live.
    ensure!(unsafe { GetClientRect(window, &mut client) != 0 && ClientToScreen(window, &mut origin) != 0 },
        "cannot locate the synthetic window's client area");
    Ok(RECT {
        left: origin.x, top: origin.y, right: origin.x + client.right, bottom: origin.y + client.bottom,
    })
}

#[derive(Clone, Copy)]
enum Marker {
    Code(u32),
    Mixed,
    Invalid,
    Accumulated,
    Masked,
    Occluded,
}

struct Readback {
    duplication: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    region: D3D11_BOX,
    client: RECT,
}

impl Readback {
    fn next(&self, window: HWND) -> Result<Option<(i64, Marker)>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: this thread alone acquires and releases the output image.
        match unsafe { self.duplication.AcquireNextFrame(40, &mut info, &mut resource) } {
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            result => result.context("AcquireNextFrame")?,
        }
        // Drop the duplicated resource handle before returning it to DXGI.
        let observation: Result<Option<(i64, Marker)>> = (|| {
            if info.LastPresentTime <= 0 {
                return Ok(None); // Pointer-only update.
            }
            let marker = if info.AccumulatedFrames != 1 {
                Marker::Accumulated
            } else if info.ProtectedContentMaskedOut.as_bool() {
                Marker::Masked
            } else {
                let center = POINT {
                    x: (self.client.left + self.client.right) / 2,
                    y: (self.client.top + self.client.bottom) / 2,
                };
                let area = client(window)?;
                if (area.left, area.top, area.right, area.bottom)
                    != (self.client.left, self.client.top, self.client.right, self.client.bottom)
                    || unsafe { WindowFromPoint(center) } != window
                {
                    Marker::Occluded
                } else {
                    let desktop: ID3D11Texture2D = resource.as_ref().context("missing DXGI image")?.cast()?;
                    self.marker(&desktop)?
                }
            };
            Ok(Some((info.LastPresentTime, marker)))
        })();
        drop(resource);
        let released = unsafe { self.duplication.ReleaseFrame() }.context("ReleaseFrame");
        let observation = observation?;
        released?;
        Ok(observation)
    }

    fn marker(&self, desktop: &ID3D11Texture2D) -> Result<Marker> {
        let width = (self.region.right - self.region.left) as usize;
        let height = (self.region.bottom - self.region.top) as usize;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: unrotated BGRA output and matching staging texture, with
        // the copy bounded to the client of the disposable test window.
        let marker = unsafe {
            self.context.CopySubresourceRegion(&self.texture, 0, 0, 0, 0, desktop, 0, Some(&self.region));
            self.context.Map(&self.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let marker = if mapped.pData.is_null() || pitch < width * 4 {
                Marker::Invalid
            } else {
                match identify_cells(|row, col| {
                    let y = height * (2 * row + 1) / (2 * ROWS);
                    let x = width * (2 * col + 1) / (2 * COLS);
                    let pixel = mapped.pData.cast::<u8>().add(y * pitch + x * 4);
                    [*pixel.add(2), *pixel.add(1), *pixel]
                }) {
                    Ok(code) => Marker::Code(code),
                    Err(Invalid::RowMismatch { .. }) => Marker::Mixed,
                    Err(_) => Marker::Invalid,
                }
            };
            self.context.Unmap(&self.texture, 0);
            marker
        };
        Ok(marker)
    }
}

fn observe(window: HWND, stop: &AtomicBool) -> Result<()> {
    let (adapter, output, desc) = output_for(window)?;
    let ids = unsafe { adapter.GetDesc1()? };
    println!("WGC_OBSERVER adapter vendor={:#x} device={:#x} flags={:#x}", ids.VendorId, ids.DeviceId, ids.Flags);
    let adapter: IDXGIAdapter = adapter.cast()?;
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION,
            Some(&mut device), None, Some(&mut context))?;
    }
    let device = device.context("observer's D3D11 device")?;
    let duplication = match unsafe { output.DuplicateOutput(&device) } {
        Err(error) if error.code() == DXGI_ERROR_UNSUPPORTED => {
            println!("WGC_OBSERVER outcome=unsupported api=DuplicateOutput hresult={:#010x}", error.code().0 as u32);
            return Ok(());
        }
        result => result.context("DuplicateOutput")?,
    };
    let mode = unsafe { duplication.GetDesc() };
    ensure!(mode.Rotation == DXGI_MODE_ROTATION_IDENTITY && mode.ModeDesc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
        "observer requires unrotated BGRA desktop duplication");
    let refresh = mode.ModeDesc.RefreshRate;
    println!("WGC_OBSERVER setup refresh_num={} refresh_den={}", refresh.Numerator, refresh.Denominator);
    let client = client(window)?;
    let bounds = desc.DesktopCoordinates;
    let left = u32::try_from(client.left - bounds.left)?;
    let top = u32::try_from(client.top - bounds.top)?;
    let right = u32::try_from(client.right - bounds.left)?;
    let bottom = u32::try_from(client.bottom - bounds.top)?;
    ensure!(left < right && top < bottom && right <= mode.ModeDesc.Width && bottom <= mode.ModeDesc.Height,
        "synthetic window does not fit within the duplicated output");
    let staging = D3D11_TEXTURE2D_DESC {
        Width: right - left, Height: bottom - top, MipLevels: 1, ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    let mut frequency = 0;
    unsafe {
        device.CreateTexture2D(&staging, None, Some(&mut texture))?;
        QueryPerformanceFrequency(&mut frequency)?;
    }
    ensure!(frequency > 0, "invalid QPC frequency");
    let readback = Readback {
        duplication, context: context.context("observer's D3D11 context")?,
        texture: texture.context("observer's staging texture")?,
        region: D3D11_BOX { left, top, front: 0, right, bottom, back: 1 }, client,
    };
    // Record numeric marker/QPC pairs only. Defer printing until the trial
    // ends so CI output cannot block capture or the viewer mid-broadcast.
    let mut samples = Vec::with_capacity(SOURCE_CODES);
    let mut interruption = None;
    while !stop.load(Ordering::Relaxed) && samples.len() < SOURCE_CODES {
        match readback.next(window) {
            Ok(Some((qpc, marker))) => {
                let qpc_us = (i128::from(qpc) * 1_000_000 / i128::from(frequency)) as i64;
                samples.push((qpc_us, marker));
            }
            Ok(None) => {}
            Err(error) => { interruption = Some(error); break; }
        }
    }
    report(&samples);
    if let Some(error) = interruption {
        return Err(error);
    }
    Ok(())
}

fn report(samples: &[(i64, Marker)]) {
    let (mut valid, mut mixed, mut invalid, mut accumulated, mut masked, mut occluded, mut reversed) = (0, 0, 0, 0, 0, 0, 0);
    let mut previous = None;
    for batch in samples.chunks(64) {
        let base_us = batch[0].0;
        let mut rows = String::new();
        for &(qpc_us, marker) in batch {
            let _ = write!(rows, " {}:", qpc_us - base_us);
            if let Marker::Code(code) = marker {
                valid += 1;
                if let Some((last_qpc, last_code)) = previous
                    && (last_code ^ code) <= COUNT_MASK && code < last_code
                {
                    reversed += 1;
                    if reversed <= 4 {
                        println!("WGC_OBSERVER reverse prior_qpc_us={last_qpc} prior_code={last_code} qpc_us={qpc_us} code={code}");
                    }
                }
                previous = Some((qpc_us, code));
                let _ = write!(rows, "{code}");
                continue;
            }
            previous = None;
            rows.push(match marker {
                Marker::Mixed => { mixed += 1; 'M' }
                Marker::Invalid => { invalid += 1; 'I' }
                Marker::Accumulated => { accumulated += 1; 'A' }
                Marker::Masked => { masked += 1; 'P' }
                Marker::Occluded => { occluded += 1; 'O' }
                Marker::Code(_) => unreachable!(),
            });
        }
        println!("WGC_OBSERVER qpc_base_us={base_us} delta_us:marker={rows}");
    }
    let outcome = if valid > 1 { "collected" } else { "inconclusive" };
    println!("WGC_OBSERVER outcome={outcome} samples={} valid={valid} reversed={reversed} mixed={mixed} invalid={invalid} accumulated={accumulated} masked={masked} occluded={occluded} capped={}",
        samples.len(), samples.len() == SOURCE_CODES);
}
