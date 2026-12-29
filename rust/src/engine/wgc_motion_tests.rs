//! Decode the same live HLS connection across a manual WGC video recovery.

use super::*;
use std::{
    sync::{Arc, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}},
    thread,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdout},
    sync::mpsc,
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;
use windows_sys::Win32::{
    Foundation::{HWND as RawWindow, RECT},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GdiFlush, GetDC, GetPixel, HDC, ReleaseDC,
        SRCCOPY, StretchDIBits,
    },
};

#[path = "wgc_desktop_observer.rs"]
mod observer;

const COLS: usize = 16;
const ROWS: usize = 4;
const WIDTH: usize = 160;
const HEIGHT: usize = 40;
const COUNT_MASK: u32 = (1 << 12) - 1;
const PHASE_BIT: u32 = COUNT_MASK + 1;
const SOURCE_CODES: usize = (PHASE_BIT * 2) as usize;
const ERROR_SAMPLES: usize = 12;

struct MotionCase {
    source_fps: u32,
    stream_fps: u32,
    seconds: u32,
}

impl MotionCase {
    fn from_env() -> Result<Self> {
        let read = |key: &str, default| -> Result<u32> {
            match std::env::var(key) {
                Ok(value) => value.parse().with_context(|| format!("invalid {key}")),
                Err(std::env::VarError::NotPresent) => Ok(default),
                Err(error) => Err(error).with_context(|| format!("invalid {key}")),
            }
        };
        let source_fps = read("VRCAST_WGC_MOTION_SOURCE_FPS", 30)?;
        let stream_fps = read("VRCAST_WGC_MOTION_FPS", 30)?;
        let seconds = read("VRCAST_WGC_MOTION_SECONDS", 4)?;
        ensure!(matches!(source_fps, 30 | 60) && matches!(stream_fps, 30 | 60),
            "WGC motion source and stream FPS must be 30 or 60");
        ensure!((4..=20).contains(&seconds), "WGC motion phase must be 4 to 20 seconds");
        Ok(Self { source_fps, stream_fps, seconds })
    }
}

#[derive(Default)]
struct PaintTiming {
    completed_us: AtomicU32,
    present_us: AtomicU32,
}

#[derive(Default)]
struct SourceWait {
    count: AtomicU32,
    total_us: AtomicU64,
    max_wait_us: AtomicU32,
    max_overrun_us: AtomicU32,
}

struct Paints {
    // Completion on the source thread is independent of compositor delivery.
    timings: [PaintTiming; SOURCE_CODES],
    failed: AtomicU32,
    overflow: AtomicBool,
    waits: [SourceWait; 2],
}

impl Paints {
    fn time(&self, code: u32) -> Option<u32> {
        self.timings[code as usize].completed_us.load(Ordering::Acquire).checked_sub(1)
    }

    fn report_source(&self, label: &str, recovered: bool, first_tick: u32, last_tick: u32) -> (f64, u32) {
        let phase = if recovered { PHASE_BIT } else { 0 };
        let (mut first, mut previous) = (None, None);
        let (mut count, mut max_gap_us) = (0u32, 0u32);
        let (mut presents, mut sum_present_us, mut max_present_us) = (0u32, 0u64, 0u32);
        for tick in first_tick..=last_tick {
            let code = tick | phase;
            let Some(time) = self.time(code) else { continue; };
            count += 1;
            first.get_or_insert(time);
            if let Some(last) = previous.replace(time) {
                max_gap_us = max_gap_us.max(time.saturating_sub(last));
            }
            if let Some(present_us) = self.timings[code as usize].present_us.load(Ordering::Relaxed).checked_sub(1) {
                presents += 1;
                sum_present_us += u64::from(present_us);
                max_present_us = max_present_us.max(present_us);
            }
        }
        let span_us = previous.unwrap_or_default().saturating_sub(first.unwrap_or_default());
        let actual_fps = if span_us == 0 { 0.0 } else { f64::from(count - 1) * 1_000_000.0 / f64::from(span_us) };
        let wait = &self.waits[usize::from(recovered)];
        let waits = wait.count.load(Ordering::Relaxed);
        println!("WGC_MOTION {label} source_timing painted={count} actual_fps={actual_fps:.2} \
            source_peak_gap_us={max_gap_us} presents={presents} present_mean_us={} present_peak_us={max_present_us} \
            wait_calls_phase_to_date={waits} wait_mean_us={} wait_peak_us={} wait_overrun_peak_us={}",
            sum_present_us / u64::from(presents.max(1)),
            wait.total_us.load(Ordering::Relaxed) / u64::from(waits.max(1)),
            wait.max_wait_us.load(Ordering::Relaxed), wait.max_overrun_us.load(Ordering::Relaxed));
        (actual_fps, max_gap_us)
    }
}

pub(super) struct Source {
    hold_dc: bool,
    fence_gdi: bool,
    epoch: Instant,
    recovered: Arc<AtomicBool>,
    last: Option<(u32, i32, i32)>,
    paints: Arc<Paints>,
    renderer: Renderer,
    fps: u32,
}

enum Renderer {
    Dxgi(dxgi::Presenter),
    Gdi,
}

impl Renderer {
    fn name(&self) -> &'static str {
        match self {
            Self::Dxgi(_) => "dxgi",
            Self::Gdi => "gdi",
        }
    }
}

impl Source {
    pub(super) unsafe fn paint(&mut self, window: RawWindow, rect: RECT) {
        let tick = (self.epoch.elapsed().as_nanos() * u128::from(self.fps) / 1_000_000_000) as u32;
        if tick > COUNT_MASK {
            if !self.paints.overflow.swap(true, Ordering::Relaxed) {
                eprintln!("WGC_MOTION source exhausted the 12-bit marker counter");
            }
            return;
        }
        let code = tick
            | if self.recovered.load(Ordering::Relaxed) {
                PHASE_BIT
            } else {
                0
            };
        // A WM_SIZE can arrive between two source ticks. The old client
        // bitmap no longer describes the new area, even for the same marker.
        let key = (code, rect.right, rect.bottom);
        if self.last == Some(key) {
            return;
        }
        let initial = self.last.is_none();
        let resized = self.last.is_some_and(|(_, w, h)| (w, h) != (rect.right, rect.bottom));
        let same_tick = self.last.is_some_and(|(previous, ..)| previous == code);
        self.last = Some(key);

        let payload = code | ((code.count_ones() & 1) << 13);
        let mut pixels = [0u32; COLS * ROWS];
        for (row, cells) in pixels.chunks_exact_mut(COLS).enumerate() {
            let (left, right) = if row < 2 {
                (0x00e02020, 0x002040e0)
            } else {
                (0x002040e0, 0x00e02020)
            };
            cells[0] = left;
            cells[COLS - 1] = right;
            for (bit, pixel) in cells[1..COLS - 1].iter_mut().enumerate() {
                let light = (payload & (1 << bit) != 0) ^ (row % 2 == 1);
                *pixel = if light { 0x00eeeeee } else { 0x00101010 };
            }
        }
        // A flip-model producer has no reason to acquire an HWND's GDI
        // redirection surface for every Present. Keep the old path only as a
        // paired lab control. Never change a real application's presentation.
        let dc = if self.hold_dc || matches!(&self.renderer, Renderer::Gdi) {
            unsafe { GetDC(window) }
        } else { std::ptr::null_mut() };
        let result = match &mut self.renderer {
            Renderer::Dxgi(presenter) => presenter.present(window, rect, &pixels, tick).map(|elapsed| {
                if resized {
                    println!("WGC_RESIZE source_paint={}x{} same_tick={same_tick} marker={code}",rect.right,rect.bottom);
                }
                Some(elapsed)
            }),
            Renderer::Gdi if dc.is_null() => Err(anyhow::anyhow!("Synthetic producer GetDC failed")),
            Renderer::Gdi => Self::paint_gdi(dc, rect, &pixels, self.fence_gdi).and_then(|()| {
                if resized || (initial && self.fence_gdi) {
                    // Read back the first paint and each resize independently of
                    // the decoder, which still checks every transmitted frame.
                    let marker = identify_cells(|row, col| {
                        let x = rect.right * (2 * col + 1) as i32 / (2 * COLS) as i32;
                        let y = rect.bottom * (2 * row + 1) as i32 / (2 * ROWS) as i32;
                        // SAFETY: this thread still holds the client DC. COLORREF is 0x00BBGGRR.
                        let [r, g, b, _] = unsafe { GetPixel(dc, x, y) }.to_le_bytes();
                        [r, g, b]
                    }).map_err(|error| anyhow::anyhow!("source readback after resize: {error}"))?;
                    ensure!(marker == code, "source marker {marker} after resize, expected {code}");
                    let stage=if initial {"initial_paint"}else{"source_paint"};
                    println!("WGC_RESIZE {stage}={}x{} same_tick={same_tick} marker={marker}", rect.right, rect.bottom);
                }
                Ok(None)
            }),
        };
        let released = dc.is_null() || unsafe { ReleaseDC(window,dc) } != 0;
        // Finish the synthetic paint and return the DC before waiting
        // for the compositor. Never fence the application being captured.
        let result = result.and_then(|timing| {
            if self.fence_gdi && matches!(&self.renderer, Renderer::Gdi) {
                ensure!(released, "synthetic ReleaseDC failed");
                let hr = unsafe { windows_sys::Win32::Graphics::Dwm::DwmFlush() };
                ensure!(hr>=0, "GDI source DwmFlush failed {hr}");
            }
            Ok(timing)
        });
        match result {
            Ok(_) if same_tick => {} // Preserve the original marker's presentation time.
            Ok(present_elapsed) => {
                let timing = &self.paints.timings[code as usize];
                if let Some(elapsed) = present_elapsed {
                    timing.present_us.store(elapsed.as_micros() as u32 + 1, Ordering::Relaxed);
                }
                timing.completed_us.store(
                    self.epoch.elapsed().as_micros() as u32 + 1,
                    Ordering::Release,
                );
            }
            Err(error) => {
                if self.paints.failed.fetch_add(1, Ordering::Relaxed) == 0 {
                    eprintln!("WGC_MOTION source renderer={} first_paint_error={error:#}", self.renderer.name());
                }
            }
        }
    }

    pub(super) fn wait(&self) {
        let Some((last, ..)) = self.last else {
            thread::sleep(Duration::from_millis(8));
            return;
        };
        if self.paints.overflow.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(8));
            return;
        }
        let next_tick = u64::from((last & COUNT_MASK) + 1);
        let deadline = self.epoch + Duration::from_nanos((next_tick * 1_000_000_000).div_ceil(u64::from(self.fps)));
        let started = Instant::now();
        let remaining = deadline.saturating_duration_since(started);
        if remaining.is_zero() {
            return;
        }
        // Keep servicing HWND messages while waiting for the next source tick.
        let requested = remaining.min(Duration::from_millis(8));
        thread::sleep(requested);
        let actual = started.elapsed();
        let us = actual.as_micros() as u32;
        let wait = &self.paints.waits[usize::from(last & PHASE_BIT != 0)];
        wait.total_us.fetch_add(u64::from(us), Ordering::Relaxed);
        wait.count.fetch_add(1, Ordering::Relaxed);
        wait.max_wait_us.fetch_max(us, Ordering::Relaxed);
        wait.max_overrun_us.fetch_max(actual.saturating_sub(requested).as_micros() as u32, Ordering::Relaxed);
    }

    fn paint_gdi(dc: HDC, rect: RECT, pixels: &[u32; COLS * ROWS], fence: bool) -> Result<()> {
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: COLS as i32,
                biHeight: -(ROWS as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the caller holds the synthetic window's DC. The top-down
        // array matches the uncompressed 32-bit bitmap; GDI borrows it here.
        let rows = unsafe {
            StretchDIBits(
                dc,
                0,
                0,
                rect.right,
                rect.bottom,
                0,
                0,
                COLS as i32,
                ROWS as i32,
                pixels.as_ptr().cast(),
                &bitmap,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        ensure!(rows != 0 && rows != -1, "StretchDIBits returned {rows}");
        if fence {
            // Only drain the synthetic presenter's command batch.
            ensure!(unsafe { GdiFlush() } != 0, "source GdiFlush failed");
        }
        Ok(())
    }
}

mod dxgi {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
    use windows::{
        Win32::{
            Foundation::{HMODULE, HWND, S_OK},
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
                Direct3D11::{
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
                    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
                },
                Dxgi::{
                    Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                    DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_PRESENT, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1,
                    DXGI_SCALING_STRETCH, DXGI_SWAP_EFFECT_DISCARD, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    IDXGIAdapter1, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
                },
            },
        },
        core::Interface,
    };

    #[derive(Default)]
    pub(super) struct Presenter(Option<std::result::Result<SwapChain, String>>);

    struct SwapChain {
        chain: IDXGISwapChain1,
        stretch: bool,
        sync_interval: u32,
        flush_present: bool,
        audit: Option<PresentAudit>,
        verify: Option<SourceReadback>,
        frame_ready: Option<OwnedHandle>,
        context: ID3D11DeviceContext,
        width: usize,
        height: usize,
        upload: Vec<u32>,
    }

    struct SourceReadback {
        staging: ID3D11Texture2D,
        checked: u32,
    }

    impl SourceReadback {
        fn check(&mut self, ctx:&ID3D11DeviceContext, buffer:&ID3D11Texture2D,
            width:usize, image:&[u32], tick:u32) -> Result<()> {
            // SAFETY: exactly matching single-sample BGRA textures, confined
            // to the synthetic window thread. Never include mapped padding.
            let mut mapped=D3D11_MAPPED_SUBRESOURCE::default();
            let valid=unsafe {
                ctx.CopyResource(&self.staging,buffer);
                ctx.Map(&self.staging,0,D3D11_MAP_READ,0,Some(&mut mapped))?;
                let pitch=mapped.RowPitch as usize;
                let valid=!mapped.pData.is_null() && pitch>=width*4 &&
                    image.chunks_exact(width).enumerate().all(|(y,row)| {
                        let source=mapped.pData.cast::<u8>().add(pitch*y);
                        std::slice::from_raw_parts(source,width*4)==
                            std::slice::from_raw_parts(row.as_ptr().cast::<u8>(),width*4)
                    });
                ctx.Unmap(&self.staging,0);
                valid
            };
            ensure!(valid,"unexpected DXGI back buffer before Present at tick {tick}");
            self.checked+=1;
            Ok(())
        }
    }

    impl Drop for SourceReadback {
        fn drop(&mut self) {
            println!("WGC_SOURCE_PIXELS verified_before_present={}",self.checked);
        }
    }

    // Present(1) acknowledges submission, not display. Associate the
    // compositor's most recent presentation ID with our original marker.
    // Unavailable/invalid statistics are counted separately from movement.
    #[derive(Default)]
    struct PresentAudit {
        submitted: std::collections::VecDeque<(u32,u32)>,
        last: Option<(u32,u32)>,
        errors: u32,
        unmapped: u32,
        samples: u32,
        backwards: u32,
        jumps: u32,
    }

    impl PresentAudit {
        fn record(&mut self, chain:&IDXGISwapChain1, tick:u32) {
            let mut stats=windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS::default();
            // SAFETY: this is the same swap chain owned by the paint thread.
            unsafe {
                let Ok(id)=chain.GetLastPresentCount() else {self.errors+=1;return;};
                if self.submitted.len()>=32 {self.submitted.pop_front();}
                self.submitted.push_back((id,tick));
                if chain.GetFrameStatistics(&mut stats).is_err(){self.errors+=1;return;}
            }
            if self.last.is_some_and(|(id,_)|id==stats.PresentCount){return;}
            let Some(&(id,shown))=self.submitted.iter().rev().find(|row| row.0==stats.PresentCount) else {
                self.unmapped+=1;return;
            };
            if let Some((prior,prior_tick))=self.last {
                self.backwards+=u32::from(shown<prior_tick || id<prior);
                self.jumps+=id.saturating_sub(prior).saturating_sub(1);
            }
            self.last=Some((id,shown));
            self.samples+=1;
        }
    }

    impl Drop for PresentAudit {
        fn drop(&mut self) {
            println!("WGC_PRESENT distinct={} backwards={} unsampled_ids={} unmapped={} unavailable={}",
                self.samples,self.backwards,self.jumps,self.unmapped,self.errors);
        }
    }

    impl Presenter {
        pub(super) fn present(&mut self, window: RawWindow, rect: RECT, pixels: &[u32; COLS * ROWS], tick:u32) -> Result<Duration> {
            let width = (rect.right - rect.left) as usize;
            let height = (rect.bottom - rect.top) as usize;
            let swap = self.0.get_or_insert_with(|| SwapChain::create(window, width, height)
                .map_err(|error| format!("{error:#}")));
            match swap {
                Ok(swap) => swap.present(width, height, pixels, tick),
                Err(error) => anyhow::bail!("{error}"),
            }
        }
    }

    impl SwapChain {
        fn create(window: RawWindow, width: usize, height: usize) -> Result<Self> {
            ensure!(width >= COLS && height >= ROWS, "synthetic DXGI window is too small");
            let mut device = None;
            let mut context = None;
            // SAFETY: this is the synthetic window's handle on its owning
            // thread. Device, factory and swap chain are used on this thread.
            let waitable = std::env::var("VRCAST_WGC_WAITABLE_SOURCE").as_deref()==Ok("1");
            let sync_interval = if waitable && std::env::var("VRCAST_WGC_LATEST_SOURCE").as_deref()==Ok("1") {0} else {1};
            let stretch = std::env::var("VRCAST_WGC_RESIZE").as_deref()==Ok("1");
            let swap = std::env::var("VRCAST_WGC_SWAP").unwrap_or_default();
            let blt = swap == "blt";
            // Hold the queue at two presents while varying only the time
            // before a draw target can be reused by our WARP test source.
            let buffers = match swap.as_str() {
                "blt" => 1,
                "triple" => 3,
                "spare" => 5,
                _ => 2,
            };
            let sequential = swap == "sequential";
            let verify_pixels=std::env::var("VRCAST_WGC_SOURCE_PIXELS").as_deref()==Ok("1");
            let primary=std::env::var("VRCAST_WGC_PRIMARY_SOURCE").as_deref()==Ok("1");
            ensure!(!blt || !waitable, "a waitable swap chain requires flip presentation");
            let (chain, frame_ready, context, verify) = unsafe {
                let hwnd = HWND(window);
                ensure!(!hwnd.0.is_null(), "missing synthetic DXGI window");
                D3D11CreateDevice(
                    None, if primary {D3D_DRIVER_TYPE_HARDWARE}else{D3D_DRIVER_TYPE_WARP},
                    HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context),
                ).context("create synthetic D3D11 device")?;
                let device = device.context("missing synthetic D3D11 device")?;
                let context = context.context("missing synthetic D3D11 immediate context")?;
                let dxgi_device: IDXGIDevice = device.cast()?;
                let adapter: IDXGIAdapter1 = dxgi_device.GetAdapter()?.cast()?;
                let adapter_desc = adapter.GetDesc1()?;
                ensure!(primary || adapter_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
                    "DXGI source adapter is not software");
                println!("WGC_ADAPTER primary_requested={primary} flags={:#x} vendor={:#x} device={:#x} luid={}:{}",
                    adapter_desc.Flags,adapter_desc.VendorId,adapter_desc.DeviceId,
                    adapter_desc.AdapterLuid.HighPart,adapter_desc.AdapterLuid.LowPart);
                let factory: IDXGIFactory2 = adapter.GetParent()?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: width as u32,
                    Height: height as u32,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: buffers,
                    Scaling: if blt || stretch {DXGI_SCALING_STRETCH} else {DXGI_SCALING_NONE},
                    SwapEffect: if blt {DXGI_SWAP_EFFECT_DISCARD} else if sequential {DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL}
                        else {DXGI_SWAP_EFFECT_FLIP_DISCARD},
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: if waitable { DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32 } else { 0 },
                    ..Default::default()
                };
                let chain = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                    .context("create synthetic HWND swap chain")?;
                let actual = chain.GetDesc1()?;
                ensure!(actual.SwapEffect == desc.SwapEffect && actual.Format == desc.Format
                    && actual.BufferCount == desc.BufferCount && actual.SampleDesc == desc.SampleDesc
                    && actual.Scaling == desc.Scaling && (actual.Width, actual.Height) == (desc.Width, desc.Height),
                    "unexpected DXGI swap chain: {actual:?}");
                let frame_ready = if waitable {
                    let chain2: IDXGISwapChain2 = chain.cast()?;
                    let latency = if buffers >= 3 {2} else {1};
                    chain2.SetMaximumFrameLatency(latency)?;
                    ensure!(chain2.GetMaximumFrameLatency()? == latency, "unexpected DXGI frame latency");
                    let wait = chain2.GetFrameLatencyWaitableObject();
                    ensure!(!wait.is_invalid(), "missing frame latency handle");
                    // This is a new handle owned and closed by this presenter.
                    Some(OwnedHandle::from_raw_handle(wait.0))
                } else { None };
                let verify=if verify_pixels {
                    let staging_desc=D3D11_TEXTURE2D_DESC {
                        Width:actual.Width, Height:actual.Height, MipLevels:1, ArraySize:1,
                        Format:actual.Format, SampleDesc:actual.SampleDesc, Usage:D3D11_USAGE_STAGING,
                        CPUAccessFlags:D3D11_CPU_ACCESS_READ.0 as u32, ..Default::default()
                    };
                    let mut staging=None;
                    device.CreateTexture2D(&staging_desc,None,Some(&mut staging))?;
                    Some(SourceReadback{staging:staging.context("DXGI source staging texture")?,checked:0})
                }else{None};
                let effect=if blt {"blt"} else if sequential {"flip_sequential"} else {"flip_discard"};
                println!("WGC_MOTION DXGI adapter_flags={:#x} effect={effect} buffers={} client={}x{} sync_interval={sync_interval} waitable={waitable} readback={verify_pixels}",
                    adapter_desc.Flags, actual.BufferCount, actual.Width, actual.Height);
                (chain, frame_ready, context, verify)
            };
            let audit=(verify_pixels || std::env::var("VRCAST_SYNTHETIC_WGC_HELD").as_deref()==Ok("1")).then(PresentAudit::default);
            let flush_present=std::env::var("VRCAST_WGC_SOURCE_FLUSH").as_deref()==Ok("1");
            Ok(Self { chain, stretch, sync_interval, flush_present, audit, verify, frame_ready, context, width, height, upload: vec![0; width * height] })
        }

        fn present(&mut self, width: usize, height: usize, pixels: &[u32; COLS * ROWS], tick:u32) -> Result<Duration> {
            ensure!(self.stretch || (width, height) == (self.width, self.height),
                "synthetic DXGI client size changed to {width}x{height}");
            // Present a complete back buffer even during a resize. DXGI
            // scales it to the real client area. The subscriber must still
            // resolve all eight geometries and every marker independently.
            let (width,height)=(self.width,self.height);
            // Bound queued source work independently of WGC. Include the
            // first frame, and fail if the VM cannot service the wait.
            if let Some(frame_ready) = &self.frame_ready {
                // SAFETY: OwnedHandle keeps the DXGI event alive for the entire wait.
                let status = unsafe { WaitForSingleObject(frame_ready.as_raw_handle(), 250) };
                ensure!(status==WAIT_OBJECT_0, "source frame latency wait returned {status}");
            }
            for (row, cells) in pixels.chunks_exact(COLS).enumerate() {
                let top = (row * height).div_ceil(ROWS) * width;
                let bottom = ((row + 1) * height).div_ceil(ROWS) * width;
                let (first, rest) = self.upload[top..bottom].split_at_mut(width);
                for (col, value) in cells.iter().enumerate() {
                    let left = (col * width).div_ceil(COLS);
                    let right = ((col + 1) * width).div_ceil(COLS);
                    first[left..right].fill(*value | 0xff00_0000);
                }
                for dest in rest.chunks_exact_mut(width) {
                    dest.copy_from_slice(first);
                }
            }
            // SAFETY: buffer 0 is the DXGI draw target. Upload covers all of
            // its BGRA texels before Present, with no reads of discarded
            // contents and no GDI drawing into the swap-chain window.
            let present_elapsed = unsafe {
                let back_buffer: ID3D11Texture2D = self.chain.GetBuffer(0)?;
                self.context.UpdateSubresource(
                    &back_buffer, 0, None, self.upload.as_ptr().cast(), (width * 4) as u32, 0,
                );
                if let Some(verify)=&mut self.verify {
                    verify.check(&self.context,&back_buffer,width,&self.upload,tick)?;
                }
                let present_started = Instant::now();
                let status = self.chain.Present(self.sync_interval, DXGI_PRESENT(0));
                status.ok().context("DXGI Present")?;
                ensure!(status == S_OK, "DXGI Present did not queue the frame: {status:?}");
                // This fence covers only this synthetic presenter's work.
                // It cannot synchronize an arbitrary captured application.
                if self.flush_present {
                    let result=windows_sys::Win32::Graphics::Dwm::DwmFlush();
                    ensure!(result>=0,"source DwmFlush failed {result}");
                }
                present_started.elapsed()
            };
            if let Some(audit)=&mut self.audit {audit.record(&self.chain,tick);}
            Ok(present_elapsed)
        }
    }
}

enum Invalid {
    RedGuard { row: usize, col: usize, rgb: [u8; 3] },
    BlueGuard { row: usize, col: usize, rgb: [u8; 3] },
    DataLevel { row: usize, col: usize, rgb: [u8; 3] },
    RowMismatch { row: usize, bits: u32, first: u32 },
    Parity { row: usize, bits: u32 },
    WrongPhase { code: u32 },
}

fn sample(frame: &[u8], row: usize, col: usize) -> [u8; 3] {
    let x = WIDTH * (2 * col + 1) / (2 * COLS);
    let y = HEIGHT * (2 * row + 1) / (2 * ROWS);
    let i = (y * WIDTH + x) * 3;
    [frame[i], frame[i + 1], frame[i + 2]]
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::RedGuard { row, col, rgb } => write!(f, "red_guard row={row} col={col} rgb={rgb:?}"),
            Self::BlueGuard { row, col, rgb } => write!(f, "blue_guard row={row} col={col} rgb={rgb:?}"),
            Self::DataLevel { row, col, rgb } => write!(f, "data_level row={row} col={col} rgb={rgb:?}"),
            Self::RowMismatch { row, bits, first } => write!(f, "row_mismatch row={row} bits={bits:#06x} first={first:#06x}"),
            Self::Parity { row, bits } => write!(f, "parity row={row} bits={bits:#06x}"),
            Self::WrongPhase { code } => write!(f, "wrong_phase code={code:#06x} tick={}", code & COUNT_MASK),
        }
    }
}

fn identify(frame: &[u8]) -> std::result::Result<u32, Invalid> {
    identify_cells(|row,col| sample(frame,row,col))
}

fn identify_cells(sample: impl Fn(usize,usize)->[u8;3]) -> std::result::Result<u32, Invalid> {
    let mut payload = None;
    for row in 0..ROWS {
        let (red, blue) = if row < 2 {
            (0, COLS - 1)
        } else {
            (COLS - 1, 0)
        };
        let rgb @ [r, g, b] = sample(row, red);
        if r < 150 || g > 100 || b > 100 {
            return Err(Invalid::RedGuard { row, col: red, rgb });
        }
        let rgb @ [r, g, b] = sample(row, blue);
        if b < 150 || g > 120 || r > 100 {
            return Err(Invalid::BlueGuard { row, col: blue, rgb });
        }
        let mut bits = 0u32;
        for col in 1..COLS - 1 {
            let rgb @ [r, g, b] = sample(row, col);
            let low = r.min(g).min(b);
            let high = r.max(g).max(b);
            if high - low > 24 || (low < 175 && high > 75) {
                return Err(Invalid::DataLevel { row, col, rgb });
            }
            if (low >= 175) ^ (row % 2 == 1) {
                bits |= 1 << (col - 1);
            }
        }
        if let Some(first) = payload && first != bits {
            return Err(Invalid::RowMismatch { row, bits, first });
        }
        if bits.count_ones() % 2 != 0 {
            return Err(Invalid::Parity { row, bits });
        }
        payload = Some(bits);
    }
    Ok(payload.unwrap_or_default() & (COUNT_MASK | PHASE_BIT))
}

fn log_cells(frame: &[u8]) {
    for row in 0..ROWS {
        let rgb = (0..COLS).map(|col| {
            let [r, g, b] = sample(frame, row, col);
            format!("{r:02x}{g:02x}{b:02x}")
        }).collect::<Vec<_>>().join(" ");
        println!("WGC_MOTION cells row={row} RGB={rgb}");
    }
}

struct Viewer {
    child: Child,
    pipe: ChildStdout,
    timestamps: mpsc::Receiver<f64>,
    _video_stats: AbortOnDropHandle<()>,
    _audio_stats: AbortOnDropHandle<()>,
    pixels: [u8; WIDTH * HEIGHT * 3],
    decoded: usize,
    frame_errors: usize,
    sound: std::path::PathBuf,
    audio_pts: Arc<std::sync::Mutex<Vec<(i64, usize)>>>,
}

impl Viewer {
    /// Validate the geometry at the subscriber, independent of the helper's
    /// texture stride and padding implementation. The four corners have
    /// opposite red/blue guards. All four binary rows must agree as well.
    fn resized_code(&self,(w,h):(i32,i32))->std::result::Result<u32,Invalid>{
        let aspect=(w as f64/h as f64)/(16./9.);
        let inside=(WIDTH as f64*aspect.min(1.),HEIGHT as f64*(1./aspect).min(1.));
        identify_cells(|row,col|{
            let mid=|k:usize,n:usize,len:usize,visible:f64|{
                ((len as f64-visible)*0.5+(k as f64+0.5)/n as f64*visible).floor() as usize
            };
            let offset=3*(mid(row,ROWS,HEIGHT,inside.1)*WIDTH+mid(col,COLS,WIDTH,inside.0));
            self.pixels[offset..offset+3].try_into().unwrap()
        })
    }

    async fn resize_sequence(&mut self,pattern:&win::Pattern,case:&MotionCase,onset:usize)->Result<()> {
        let mut size=(640,360);
        let mut first=None;
        let mut prior=None;
        let mut last_change=0.;
        let mut peak_hold=0_f64;
        let (mut invalid,mut green,mut backwards,mut out_of_order)=(0,0,0,0);
        let mut last=0.;
        for target in [size,(531,469),(407,545),(795,343),(517,581),(749,419),(493,603),(640,360)] {
            if target!=size {pattern.resize(target.0,target.1)?;}
            let mut in_view=0;
            let mut unique=0;
            let mut observed=0;
            let before=self.decoded;
            while in_view<case.stream_fps/2 || unique<5 {
                let pts=timeout(Duration::from_secs(6),async {
                    let pts=self.timestamps.recv().await.context("missing resize PTS")?;
                    self.pipe.read_exact(&mut self.pixels).await?;
                    Ok::<f64,anyhow::Error>(pts)
                }).await.with_context(||format!("no resize packet for {target:?} after {observed} frames"))??;
                observed+=1;
                // A stream of blank frames used to consume the entire job's
                // timeout and hide which source/geometry stopped progressing.
                ensure!(observed<=case.stream_fps*6,
                    "no resize progress target={target:?} received={observed} matching={in_view} unique={unique} invalid={invalid} prior={prior:?} pts={pts:.4}");
                if first.is_some(){
                    ensure!((pts-last-1./f64::from(case.stream_fps)).abs()<0.0001,"resize PTS {last}->{pts}");
                }
                last=pts;
                let expected=self.resized_code(target);
                let (code,new)=match expected {
                    Ok(code)=>(code,true),
                    Err(error) if first.is_none()=>{
                        if observed==1 || observed==case.stream_fps {
                            println!("WGC_RESIZE waiting={error} target={target:?} received={observed} pts={pts:.4}");
                        }
                        continue;
                    }
                    Err(error)=>match self.resized_code(size){
                        Ok(code) if size!=target=>(code,false),
                        previous=>{
                            invalid+=1;
                            let pixels=self.pixels.chunks_exact(3)
                                .filter(|p|p[1]>p[0].saturating_add(55) && p[1]>p[2].saturating_add(55)).count();
                            if pixels>0 {green+=1;}
                            if invalid<=6 {
                                let old_error=previous.err().map(|e|e.to_string());
                                println!("WGC_RESIZE invalid={error} prior_error={old_error:?} prior_code={prior:?} old={size:?} new={target:?} pts={pts:.4} green_pixels={pixels}");
                            }
                            continue;
                        }
                    }
                };
                first.get_or_insert(pts);
                if new {in_view+=1;} else if in_view>0 {out_of_order+=1;}
                if prior.is_some_and(|p|code<p) {
                    backwards+=1;
                    if backwards<=6 {
                        println!("WGC_RESIZE reversal prior={prior:?} code={code} frame={} old={size:?} target={target:?} new={new} in_view={in_view} pts={pts:.4}",
                            self.decoded);
                    }
                }
                if prior.is_some(){peak_hold=peak_hold.max(pts-last_change);}
                if prior!=Some(code){
                    last_change=pts;
                    if new{unique+=1;}
                }
                prior=Some(code);
                self.decoded+=1;
            }
            println!("WGC_RESIZE target={target:?} observed={} new_frames={in_view} unique={unique}",self.decoded-before);
            size=target;
        }
        self.child.kill().await?;
        println!("WGC_RESIZE frames={} invalid={invalid} green={green} backwards={backwards} stale_size={out_of_order} hold_ms={:.2}",
            self.decoded,peak_hold*1000.);
        self.check_sound(first.context("no resize frame")?+1.,last,0,Some(onset))?;
        ensure!(invalid+green+backwards+out_of_order==0 && peak_hold<0.35,"corrupt or stalled picture during resize");
        Ok(())
    }

    async fn open(tools: &Tools, url: &str) -> Result<Self> {
        let mut cmd = tools.ffmpeg();
        let sound = tools.data.join("decoded-synthetic-tone.pcm");
        // Never synchronize rawvideo reads on a mixed diagnostic log. A
        // single missing line can leave both ends waiting on a full pipe.
        // FFmpeg emits a dedicated, ordered record per decoded output frame.
        let video = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let audio = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let video_url = format!("tcp://{}?tcp_nodelay=1",video.local_addr()?);
        let audio_url = format!("tcp://{}?tcp_nodelay=1",audio.local_addr()?);
        cmd.stderr(std::process::Stdio::inherit());
        cmd.env_remove("http_proxy");
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "error",
            "-xerror",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            // Correlate a decoded reversal with the engine's exact 90 kHz
            // CAPTURE_CUT timestamp, even if the HLS reader joined late.
            "-copyts",
            "-live_start_index",
            "0",
            "-analyzeduration",
            "1000000",
            "-probesize",
            "1500000",
            "-i",
            url,
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "scale=160:40:flags=area,format=rgb24",
            "-enc_time_base:v", "filter",
            "-stats_enc_pre:v", &video_url, "-stats_enc_pre_fmt:v", "{n} {t}",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "pipe:1",
            "-map", "0:a:0", "-vn",
            "-af", "aformat=sample_fmts=s16:sample_rates=48000:channel_layouts=mono,asettb=1/48000",
            "-stats_enc_pre:a", &audio_url, "-stats_enc_pre_fmt:a", "{n} {pts} {tb} {samp}",
            "-c:a", "pcm_s16le", "-flush_packets", "1", "-f", "s16le",
        ]).arg(&sound);
        let mut child = cmd.spawn()?;
        let pipe = child.stdout.take().context("missing decoded video pipe")?;
        let (send, timestamps) = mpsc::channel(64);
        let audio_pts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let times = audio_pts.clone();
        let video_stats = tokio::spawn(async move {
            let Ok((socket,_)) = video.accept().await else { return };
            let mut lines = BufReader::new(socket).lines();
            let mut next = 0;
            while let Ok(Some(line)) = lines.next_line().await {
                let mut fields = line.split_ascii_whitespace();
                if fields.next().and_then(|s|s.parse::<usize>().ok()) != Some(next) { break; }
                let Some(pts) = fields.next().and_then(|s|s.parse::<f64>().ok()).filter(|p|p.is_finite()) else { break };
                if send.send(pts).await.is_err() { break; }
                next+=1;
            }
        });
        let audio_stats = tokio::spawn(async move {
            let Ok((socket,_)) = audio.accept().await else { return };
            let mut lines = BufReader::new(socket).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut fields = line.split_ascii_whitespace();
                let n = fields.next().and_then(|v|v.parse::<usize>().ok());
                let pts = fields.next().and_then(|v|v.parse::<i64>().ok());
                let timebase = fields.next();
                let count = fields.next().and_then(|v|v.parse::<usize>().ok());
                let mut out = times.lock().unwrap();
                if n != Some(out.len()) || timebase != Some("1/48000") || pts.is_none() || count.is_none() {
                    eprintln!("WGC_AUDIO invalid timestamp row at index {}",out.len());
                    break;
                }
                out.push((pts.unwrap(),count.unwrap()));
            }
        });
        Ok(Self {
            child,
            pipe,
            timestamps,
            _video_stats: AbortOnDropHandle::new(video_stats),
            _audio_stats: AbortOnDropHandle::new(audio_stats),
            pixels: [0; WIDTH * HEIGHT * 3],
            decoded: 0,
            frame_errors: 0,
            sound,
            audio_pts,
        })
    }

    fn check_sound(&self, before: f64, after: f64, losses: i32, onset:Option<usize>) -> Result<()> {
        // The same FFmpeg instance reads both tracks. Never fill gaps with
        // silence or discard timestamps just because PCM arrived contiguously.
        let bytes = std::fs::read(&self.sound)?;
        let mut offset = 0;
        let mut previous_end: Option<i64> = None;
        let mut selected = Vec::new();
        let mut start = None;
        let mut attack = None;
        let mut peak_gap = 0;
        let from = ((before - 1.) * 48000.).round() as i64;
        let to = ((after - 0.6) * 48000.).round() as i64;
        for &(pts, count) in self.audio_pts.lock().unwrap().iter() {
            let Some(frame) = bytes.get(offset..offset + count * 2) else { break; };
            offset += count * 2;
            if pts >= to { break; }
            if onset.is_none() && pts < from { continue; }
            start.get_or_insert((pts,offset/2-count,count));
            if onset.is_some() && attack.is_none()
                && let Some(n)=frame.chunks_exact(2).position(|s|i16::from_le_bytes([s[0],s[1]]).unsigned_abs()>=90) {
                attack=Some((selected.len()+n,pts+n as i64,n));
            }
            let expected = previous_end.unwrap_or(from);
            if previous_end.is_some() {
                peak_gap = peak_gap.max((pts - expected).abs());
            }
            previous_end = Some(pts + count as i64);
            selected.extend(frame.chunks_exact(2).map(|p| i16::from_le_bytes([p[0],p[1]])));
        }
        ensure!(previous_end.is_some_and(|v| v >= to) && selected.len() as i64 >= to-from-2048,
            "incomplete audio across WGC recovery: expected {from}..{to}, got {previous_end:?} samples={}",selected.len());
        // The resize test starts with genuine silent standby packets.
        // Check the *first* signal against the actual independent encode
        // and the first decoded picture, including a straddling AAC unit.
        // No subsequent silence is excluded, even in the first 10 ms.
        let selected=if let Some(control)=onset {
            let (index,pts,in_packet)=attack.context("tone never started")?;
            println!("WGC_ONSET reference={control} actual={in_packet} relative_to_picture_samples={}",pts-from);
            ensure!(in_packet.abs_diff(control)<=48 && in_packet<=512,"unexpected cold AAC attack");
            ensure!(pts.abs_diff(from)<=1024,"initial audio and picture differ by more than one AAC unit");
            &selected[index..]
        }else{selected.as_slice()};
        let mut missing = 0;
        let mut longest = 0;
        let mut quiet = 0;
        let mut silent = 0;
        let mut peak_at = 0;
        let mut index = 0;
        for block in selected.chunks_exact(480) {
            // 10 ms contains exactly ten cycles of the input. Reject
            // non-silent garbage as well as a lost or muted audio track.
            let (mut x, mut y) = (0.,0.);
            for (n, &sample) in block.iter().enumerate() {
                let phase = (n % 48) as f64 * std::f64::consts::TAU / 48.;
                x += sample as f64 * phase.cos();
                y += sample as f64 * phase.sin();
                quiet = if sample.unsigned_abs() < 90 { quiet+1 } else { 0 };
                index+=1;
                if quiet>silent {silent=quiet;peak_at=index-quiet;}
            }
            missing = if x.hypot(y) < 480.*350. { missing+1 } else { 0 };
            longest = longest.max(missing);
        }
        println!("WGC_AUDIO losses={losses} checked_ms={} peak_pts_error_samples={peak_gap} max_missing_tone_ms={} max_quiet_ms={:.3}",
            selected.len()/48, longest*10, silent as f64 / 48.);
        println!("WGC_TONE requested_pts={from} first_pts_offset_count={start:?} quiet_at={peak_at} first_signal={:?}",
            selected.iter().position(|v|v.unsigned_abs()>=90));
        ensure!(peak_gap <= 2, "audio timestamp discontinuity of {peak_gap} samples");
        let (blocks,samples) = if hard_stop() && losses==3 {(100,48000)} else {(0,240)};
        ensure!(longest<=blocks && silent<=samples, "lost decoded recovery tone for {} ms ({} quiet samples)", longest*10,silent);
        Ok(())
    }

    async fn phase(
        &mut self,
        epoch: Instant,
        previous_phase: Option<(u32, f64)>,
        paints: &Paints,
        case: &MotionCase,
    ) -> Result<(u32, f64)> {
        let recovered = previous_phase.is_some();
        let label = if recovered { "recovered" } else { "initial" };
        let trace = std::env::var("VRCAST_SYNTHETIC_WGC_TRACE").as_deref() == Ok("1");
        let mut first_pts = None;
        let mut first_tick = 0;
        let mut last_pts = 0.0;
        let mut last_change = 0.0;
        let mut previous = 0;
        let (mut frames, mut unique, mut missing, mut corrupt) = (0, 0, 0, 0);
        let mut reversals = 0usize;
        let mut missing_ticks = Vec::new();
        let (mut painted_missing, mut decoded_without_paint) = (0, 0);
        let (mut preroll, mut preroll_other_phase) = (0, 0);
        let (mut preroll_first, mut preroll_last) = (None, None);
        let mut transition = previous_phase;
        let (mut peak_hold,mut peak_transition_step) = (0_f64,0_f64);
        let mut boundary_errors = 0;
        let mut transition_ticks=std::collections::VecDeque::with_capacity(64);
        let mut invalid_reasons = [0; 6];
        let (mut max_repeat, mut max_gap) = (0.0f64, 0.0f64);
        let mut latency = Vec::new();
        let mut paint_age = Vec::new();
        let mut last_arrival = Instant::now();
        let mut max_arrival_gap = Duration::ZERO;
        let expected_frames = case.stream_fps * case.seconds;
        let min_frames = (expected_frames * 9).div_ceil(10).max(110);
        let expected_motion = case.source_fps.min(case.stream_fps) * case.seconds;
        timeout(Duration::from_secs(14 + u64::from(case.seconds)), async {
            loop {
                let pts = self.timestamps.recv().await.context("decoder stopped reporting timestamps")?;
                self.pipe.read_exact(&mut self.pixels).await.context("decoder stopped producing pictures")?;
                let now = Instant::now();
                self.decoded += 1;
                let raw = identify(&self.pixels);
                if first_pts.is_none()
                    && let (Some((tick,changed)), Ok(code)) = (transition, &raw)
                {
                    let new_tick = code & COUNT_MASK;
                    peak_hold = peak_hold.max(pts-changed);
                    peak_transition_step = peak_transition_step.max(pts-preroll_last.unwrap_or(previous_phase.unwrap().1));
                    if transition_ticks.len()==64 {transition_ticks.pop_front();}
                    transition_ticks.push_back(((pts*90000.).round() as i64,new_tick));
                    if new_tick < tick {
                        if boundary_errors<3 {
                            println!("WGC_REVERSE outgoing_tick={tick} observed_tick={new_tick} pts={pts:.6} before_new_paint={} elapsed_ms={}",
                                code&PHASE_BIT==0,now.duration_since(epoch).as_millis());
                        }
                        boundary_errors += 1;
                    }
                    if new_tick > tick { transition=Some((new_tick,pts)); }
                }
                let marker = raw.and_then(|code| {
                    if (code & PHASE_BIT != 0) == recovered {
                        Ok(code)
                    } else {
                        Err(Invalid::WrongPhase { code })
                    }
                });
                // Standby pictures and queued pictures from the previous
                // producer can precede the first marked picture in each phase.
                if let Err(reason) = &marker {
                    let reason_index = match reason {
                        Invalid::RedGuard { .. } => 0,
                        Invalid::BlueGuard { .. } => 1,
                        Invalid::DataLevel { .. } => 2,
                        Invalid::RowMismatch { .. } => 3,
                        Invalid::Parity { .. } => 4,
                        Invalid::WrongPhase { .. } => 5,
                    };
                    let phase_started = first_pts.is_some();
                    if phase_started {
                        invalid_reasons[reason_index] += 1;
                    } else {
                        preroll += 1;
                        preroll_other_phase += usize::from(reason_index == 5);
                        preroll_first.get_or_insert(pts);
                        preroll_last = Some(pts);
                    }
                    if (phase_started && (corrupt as usize) < ERROR_SAMPLES) || (!phase_started && preroll <= 3) {
                        println!("WGC_MOTION {label} invalid decoded_frame={} phase_frame={} pts={pts:.6} \
                            elapsed_ms={} previous_tick={previous} started={phase_started} reason={reason}",
                            self.decoded, frames + 1, now.duration_since(epoch).as_millis());
                        log_cells(&self.pixels);
                    }
                    if !phase_started {
                        continue;
                    }
                }
                if frames == 0 {
                    let code = marker.as_ref().copied().unwrap_or_default();
                    first_tick = code & COUNT_MASK;
                    println!("WGC_MOTION {label} boundary pre_frames={preroll} pre_other_phase={preroll_other_phase} \
                        pre_first_pts={preroll_first:?} pre_last_pts={preroll_last:?} decoded_frame={} first_pts={pts:.6} \
                        first_tick={} painted_us={:?} elapsed_ms={}",
                        self.decoded, code & COUNT_MASK, paints.time(code), now.duration_since(epoch).as_millis());
                    log_cells(&self.pixels);
                    if let Some((old_tick, old_pts)) = previous_phase {
                        let tick = code & COUNT_MASK;
                        ensure!(tick > old_tick && pts > old_pts,
                            "timestamp or source counter reset at recovery: pts={old_pts}->{pts} tick={old_tick}->{tick}");
                        println!("WGC_MOTION recovery source_delta_ticks={} pts_delta_ms={:.1}",
                            tick - old_tick, (pts - old_pts) * 1000.);
                        println!("WGC_BOUNDARY motion_gap_ms={:.2} pts_step_ms={:.2} standby_or_invalid={} reversed={boundary_errors}",
                            peak_hold*1000.,peak_transition_step*1000.,preroll-preroll_other_phase);
                        if trace || boundary_errors!=0 {println!("WGC_HANDOFF (pts90k,marker) {transition_ticks:?}");}
                    }
                }
                let start = *first_pts.get_or_insert(pts);
                if frames > 0 {
                    ensure!(pts > last_pts, "{label}: presentation time reversed or repeated ({last_pts} -> {pts})");
                    max_gap = max_gap.max(pts - last_pts);
                    max_arrival_gap = max_arrival_gap.max(now - last_arrival);
                }
                last_pts = pts;
                last_arrival = now;
                if let Ok(code) = marker {
                    let tick = code & COUNT_MASK;
                    if frames > 0 && tick < previous {
                        if reversals < 4 {
                            println!("WGC_MOTION {label} source counter reversed ({previous} -> {tick}) pts={pts:.6} frame={frames}");
                        }
                        reversals += 1;
                    } else if frames == 0 || tick > previous {
                        if frames > 0 {
                            max_repeat = max_repeat.max(pts - last_change);
                            missing += tick - previous - 1;
                            if trace {
                                missing_ticks.extend(previous + 1..tick);
                            }
                            let phase = code & PHASE_BIT;
                            painted_missing += (previous + 1..tick)
                                .filter(|t| paints.time(*t | phase).is_some()).count();
                        }
                        last_change = pts;
                        previous = tick;
                        unique += 1;
                    }
                    latency.push(now.duration_since(epoch).as_secs_f64() - f64::from(tick) / f64::from(case.source_fps));
                    if let Some(painted_us) = paints.time(code) {
                        paint_age.push(now.duration_since(epoch).as_secs_f64() * 1000. - f64::from(painted_us) / 1000.);
                    } else {
                        decoded_without_paint += 1;
                    }
                } else {
                    corrupt += 1;
                }
                frames += 1;
                if pts - start >= f64::from(case.seconds) {
                    max_repeat = max_repeat.max(pts - last_change);
                    break;
                }
                ensure!(frames < expected_frames * 2, "{label}: exceeded the bounded video sample");
            }
            Ok::<_, anyhow::Error>(())
        }).await.with_context(|| format!("{label}: decoder timed out after {frames} frames ({unique} unique), \
            pre_frames={preroll} pre_other_phase={preroll_other_phase} pre_first_pts={preroll_first:?} \
            pre_last_pts={preroll_last:?}"))??;

        latency.sort_by(f64::total_cmp);
        paint_age.sort_by(f64::total_cmp);
        let (actual_source_fps, source_peak_gap_us) = paints.report_source(label, recovered, first_tick, previous);
        let motion_percent = f64::from(unique - 1) * 100.0 / f64::from((frames - 1).max(1));
        println!("WGC_MOTION {label} cadence source_fps={} stream_fps={} seconds={} expected_frames={expected_frames} \
            motion_percent={motion_percent:.1} expected_motion={expected_motion}", case.source_fps, case.stream_fps, case.seconds);
        println!(
            "WGC_MOTION {label} invalid_counts red_guard={} blue_guard={} data_level={} row_mismatch={} \
             parity={} wrong_phase={} skipped_painted_ticks={painted_missing} skipped_unpainted_ticks={} \
             decoded_without_successful_paint={decoded_without_paint} total_failed_paints={} median_paint_age_ms={:?}",
            invalid_reasons[0], invalid_reasons[1], invalid_reasons[2], invalid_reasons[3],
            invalid_reasons[4], invalid_reasons[5], missing as usize - painted_missing,
            paints.failed.load(Ordering::Relaxed), paint_age.get(paint_age.len() / 2),
        );
        println!(
            "WGC_MOTION {label} frames={frames} unique={unique} repeated={} skipped_source_ticks={missing} corrupt={corrupt} reversed={reversals} \
             max_motion_gap_ms={:.1} max_pts_gap_ms={:.1} max_arrival_gap_ms={} median_source_age_ms={:.1}",
            frames - unique - corrupt - reversals as u32,
            max_repeat * 1000.,
            max_gap * 1000.,
            max_arrival_gap.as_millis(),
            latency[latency.len() / 2] * 1000.,
        );
        if trace {
            let phase = if recovered { PHASE_BIT } else { 0 };
            let (painted, unpainted): (Vec<_>, Vec<_>) = missing_ticks
                .into_iter()
                .partition(|tick| paints.time(*tick | phase).is_some());
            println!("WGC_MOTION_TRACE phase={label} unseen_painted={painted:?} unseen_unpainted={unpainted:?}");
        }
        // Hosted software capture can repeat a paint on adjacent encoded
        // frames. Gate visible progress and gross freezes, not a 1:1 cadence.
        // Keep collecting the second phase even if the first was corrupt.
        // Each bad frame still fails this trial, after both helpers report.
        self.frame_errors += corrupt as usize + reversals;
        // Include all pictures between the two sample windows even for a
        // manual restart. Only exhausting the reopen budget can use standby.
        if recovered {
            self.frame_errors+=boundary_errors;
            if !hard_stop() {
                self.frame_errors+=preroll-preroll_other_phase;
            }
        }
        if recovered && std::env::var("VRCAST_WGC_MOTION_EDIT").is_ok_and(|s|!s.is_empty()) {
            ensure!(peak_hold<0.2 && peak_transition_step<0.1, "WGC quality change interrupted movement");
        }
        if recovered && matches!(std::env::var("VRCAST_SYNTHETIC_WGC_LOSS").as_deref(), Ok("1" | "2")) {
            ensure!(preroll == preroll_other_phase,
                "in-place recovery inserted {} non-source frames", preroll - preroll_other_phase);
        }
        ensure!(
            frames >= min_frames && unique * 2 >= expected_motion
                && max_repeat < 0.5 && max_gap < 0.25,
            "{label}: sustained video pacing or motion regression"
        );
        ensure!(actual_source_fps >= f64::from(case.source_fps) * 0.8 && source_peak_gap_us < 250_000,
            "{label}: synthetic source did not sustain requested cadence");
        Ok((previous, last_pts))
    }
}

struct CpuPressure {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<(Duration, Option<Duration>)>>,
}

impl CpuPressure {
    fn start() -> Result<Option<Self>> {
        match std::env::var("VRCAST_WGC_MOTION_PRESSURE").as_deref() {
            Ok("1") => {}
            Ok("0") | Err(std::env::VarError::NotPresent) => return Ok(None),
            _ => anyhow::bail!("VRCAST_WGC_MOTION_PRESSURE must be 0 or 1"),
        }
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let worker = thread::Builder::new().name("wgc-motion-pressure".into()).spawn(move || {
            let started = Instant::now();
            let mut work = 1u64;
            while !signal.load(Ordering::Relaxed) {
                let cycle = Instant::now();
                while cycle.elapsed() < Duration::from_millis(8) && !signal.load(Ordering::Relaxed) {
                    work = std::hint::black_box(work.wrapping_mul(3).wrapping_add(1));
                }
                let deadline = cycle + Duration::from_millis(20);
                while !signal.load(Ordering::Relaxed) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::park_timeout(remaining);
                }
            }
            (started.elapsed(), Self::thread_cpu())
        })?;
        println!("WGC_MOTION pressure one_worker target_duty_percent=40");
        Ok(Some(Self { stop, worker: Some(worker) }))
    }

    fn thread_cpu() -> Option<Duration> {
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentThread, GetThreadTimes},
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: the four outputs are distinct and the pseudo-handle is for
        // this pressure worker, which is still running.
        let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut creation, &mut exit, &mut kernel, &mut user) };
        let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        (ok != 0).then(|| Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
    }
}

impl Drop for CpuPressure {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if let Ok((wall, cpu)) = worker.join() {
                let actual = cpu.map(|elapsed| 100.0 * elapsed.as_secs_f64() / wall.as_secs_f64());
                println!("WGC_MOTION pressure wall_ms={} effective_core_percent={actual:?}", wall.as_millis());
            }
        }
    }
}

fn hard_stop()->bool {
    std::env::var("VRCAST_SYNTHETIC_WGC_HARD_STOP").as_deref()==Ok("1")
}

// Keep a direct control for tone onset. This is the identical PCM, AAC
// encoder and limiter without the window, relay, mux or any source changes.
async fn isolated_tone_start(tools:&Tools)->Result<usize> {
    let input=screen::test_tone_block().repeat(50);
    for drop_first in [false,true] {
        let mut encode=tools.ffmpeg();
        encode.args(["-v","error","-nostdin","-f","s16le","-ar","48000","-ac","2","-i","pipe:0",
            "-af","aresample=48000:async=1:first_pts=0:min_hard_comp=0.100,volume=1.000,alimiter=limit=0.97:level=disabled:latency=1",
            "-c:a","aac","-b:a","128k","-ar","48000","-ac","2"]);
        if drop_first {encode.args(["-bsf:a","noise=drop='eq(n,0)'"]);}
        encode.args(["-f","adts","pipe:1"]);
        let encoded=ffmpeg::collect(encode,Some(&input),6).await?;
        ensure!(encoded.status.success(),"isolated tone encoding failed");
        let mut decode=tools.ffmpeg();
        decode.args(["-v","error","-nostdin","-f","aac","-i","pipe:0","-ac","1","-ar","48000",
            "-f","s16le","pipe:1"]);
        let audio=ffmpeg::collect(decode,Some(&encoded.stdout),6).await?;
        ensure!(audio.status.success() && audio.stdout.len()>=96000,"isolated tone decoding failed");
        let signal=audio.stdout.chunks_exact(2).position(|s|i16::from_le_bytes([s[0],s[1]]).unsigned_abs()>=90)
            .context("missing isolated tone")?;
        println!("WGC_CONTROL drop_first={drop_first} first_signal={signal} samples={}",audio.stdout.len()/2);
        if drop_first {return Ok(signal);}
    }
    anyhow::bail!("no isolated tone control")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "GitHub-hosted Windows VM, synthetic WGC window and loopback HLS only"]
async fn windows_hls_motion_recovery() -> Result<()> {
    isolated_runner()?;
    for (name, value) in [
        ("VRCAST_NO_GPU", "0"),
        ("VRCAST_OFFLINE", "1"),
        ("VRCAST_NO_TOOL_DOWNLOAD", "1"),
    ] {
        ensure!(
            std::env::var(name).as_deref() == Ok(value),
            "Expected {name}={value}"
        );
    }
    let dir = tempfile::tempdir()?;
    let tools = Tools {
        data: dir.path().to_path_buf(),
        directory: dir.path().join("tools"),
    };
    let helper =
        std::path::PathBuf::from(std::env::var_os("VRCAST_CAPTURE_HELPER").context("helper path")?);
    std::fs::create_dir(&tools.directory)?;
    std::fs::copy(&helper, tools.directory.join("VRCast.WindowCapture.exe"))?;
    let onset=if std::env::var("VRCAST_WGC_RESIZE").as_deref()==Ok("1") {
        Some(isolated_tone_start(&tools).await?)
    }else{None};
    let renderer = match std::env::var("VRCAST_WGC_MOTION_SOURCE").as_deref() {
        Ok("dxgi") | Err(std::env::VarError::NotPresent) => Renderer::Dxgi(dxgi::Presenter::default()),
        Ok("gdi") => Renderer::Gdi,
        _ => anyhow::bail!("VRCAST_WGC_MOTION_SOURCE must be dxgi or gdi"),
    };
    let case = MotionCase::from_env()?;
    println!("WGC_MOTION source renderer={}", renderer.name());
    let _pressure = CpuPressure::start()?;
    let epoch = Instant::now();
    let recovered = Arc::new(AtomicBool::new(false));
    let paints = Arc::new(Paints {
        timings: std::array::from_fn(|_| PaintTiming::default()),
        failed: AtomicU32::new(0),
        overflow: AtomicBool::new(false),
        waits: [SourceWait::default(), SourceWait::default()],
    });
    let pattern = win::Pattern::motion(Source {
        hold_dc: std::env::var("VRCAST_WGC_SOURCE_DC").as_deref()==Ok("1"),
        fence_gdi: std::env::var("VRCAST_WGC_GDI_FENCE").as_deref()==Ok("1"),
        epoch,
        recovered: recovered.clone(),
        last: None,
        paints: paints.clone(),
        renderer,
        fps: case.source_fps,
    })?;
    let listener = output::fixture_http_listener()?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    let height = std::env::var("VRCAST_WGC_MOTION_HEIGHT").unwrap_or_else(|_|"480".into());
    let bitrate = match height.as_str() {
        "480" => if case.stream_fps == 60 { 2200 } else { 1500 },
        "720" => if case.stream_fps == 60 { 4800 } else { 2500 },
        "1080" => if case.stream_fps == 60 { 8000 } else { 5000 },
        _ => anyhow::bail!("unsupported WGC fixture height"),
    };
    let quality = format!("{height}p");
    config["quality"] = json!(quality);
    config["mediaQuality"] = json!(quality);
    config["fps"] = json!(case.stream_fps);
    config["mediaFps"] = json!(case.stream_fps);
    config["videoBitrate"] = json!(bitrate);
    config["autoQuality"] = json!(false);
    config["captureMode"] = json!("window");
    config["fixtureWgcTone"] = json!(true);
    if std::env::var("VRCAST_WGC_TIMED_PCM").as_deref()==Ok("1") {
        config["fixtureTimedPcm"]=json!(true);
        config["audioMode"]=json!("system");
    }
    config["captureWindowHandle"] = json!(&pattern.hwnd);
    config["audioProcessId"] = json!(std::process::id());
    let engine = Engine::new(tools.data.clone(), tools.directory.clone(), config.clone())?;
    let routes = engine.routes();
    let _server =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, routes).await },
        ));
    let url = format!("http://127.0.0.1:{port}/stream/live.m3u8");
    // The helper accepts marker sampling only from this explicitly marked,
    // disposable CI window and verifies its class and owner PID as well.
    let trace_window = if std::env::var("VRCAST_SYNTHETIC_WGC_TRACE").as_deref() == Ok("1") {
        let hwnd = pattern.hwnd.parse::<usize>()? as windows_sys::Win32::Foundation::HWND;
        let key = windows_sys::w!("VRCast.Test.MotionTrace");
        ensure!(unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetPropW(hwnd, key, hwnd) } != 0,
            "mark synthetic WGC trace window: {}", std::io::Error::last_os_error());
        Some((hwnd, key))
    } else {
        None
    };
    let observer = if std::env::var("VRCAST_WGC_OBSERVER").as_deref() == Ok("1") {
        ensure!(trace_window.is_some(), "desktop observer needs the paired raw WGC trace");
        Some(observer::Observer::start(pattern.hwnd.parse()?)?)
    } else {
        None
    };
    let result = async {
        engine.screen().await?;
        wait_for(&engine, "first HLS segment", 8, |s| {
            s["stream"]["ready"] == true
        })
        .await?;
        let mut viewer = Viewer::open(&tools, &url).await?;
        if let Some(onset)=onset {
            let active=engine.status()["playback"]["revision"].clone();
            timeout(Duration::from_secs(55),viewer.resize_sequence(&pattern,&case,onset)).await??;
            ensure!(paints.failed.load(Ordering::Relaxed) == 0, "source paint or readback failed during resize");
            ensure!(engine.status()["playback"]["revision"]==active && engine.status()["localPlaybackUrl"]==url);
            return Ok(());
        }
        let first = viewer.phase(epoch, None, &paints, &case).await?;
        let active = engine.status();
        ensure!(active["localPlaybackUrl"] == url && active["activeKind"] == "screen");
        let profile = &active["performance"]["outputProfile"];
        ensure!(
            profile["quality"] == quality
                && profile["fps"] == case.stream_fps
                && profile["encoderMode"] == "cpu"
                && profile["bitrateKbps"] == bitrate,
            "unexpected WGC motion profile: {profile}"
        );
        let revision = active["playback"]["revision"]
            .as_u64()
            .context("missing capture revision")?;
        let losses = match std::env::var("VRCAST_SYNTHETIC_WGC_LOSS").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            Ok("3") => 3,
            _ => 0,
        };
        let in_place = matches!(losses, 1 | 2);
        let loss = losses != 0;
        let edit=std::env::var("VRCAST_WGC_MOTION_EDIT").unwrap_or_default();
        let mut after=MotionCase{source_fps:case.source_fps,stream_fps:case.stream_fps,seconds:case.seconds};
        let mut next_rate=bitrate;
        let mut next_quality=quality.clone();
        let requested = Instant::now();
        if !edit.is_empty() {
            ensure!(!loss && matches!(edit.as_str(),"rate"|"fps"|"height"|"all"));
            if matches!(edit.as_str(),"fps"|"all") {after.stream_fps=90-case.stream_fps;}
            if edit=="height" { next_quality="720p".into(); }
            if edit=="all" { next_quality="1080p".into(); }
            if edit=="rate" {next_rate=3200;}
            if edit=="all" {next_rate=if after.stream_fps==60 {8000}else{5000};}
            for key in ["fps","mediaFps"]{config[key]=json!(after.stream_fps);}
            for key in ["quality","mediaQuality"]{config[key]=json!(next_quality);}
            config["videoBitrate"]=json!(next_rate);
            engine.configure(config).await?;
        } else if loss {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetPropW, SetPropW};
            let (hwnd, _) = trace_window.context("loss trial needs a synthetic trace window")?;
            let key = windows_sys::w!("VRCast.Test.ClosePool");
            for attempt in 1..=losses {
                if attempt > 1 {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                ensure!(unsafe { SetPropW(hwnd, key, hwnd) } != 0, "could not signal synthetic capture loss");
                timeout(Duration::from_secs(2), async {
                    while !unsafe { GetPropW(hwnd, key) }.is_null() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await.context("capture helper did not consume the fault request")?;
                println!("WGC_FAULT closed_pool=true attempt={attempt} previous_revision={revision}");
            }
        } else {
            engine.recover_video(revision).await?;
        }
        let resumed = wait_for(&engine, "WGC recovery with expected producer", 6, |s| {
            s["playback"]["busy"] == false
                && (s["playback"]["revision"] == revision) == in_place
                && s["activeKind"] == "screen"
                && s["performance"]["quality"]["manualRestarts"] == u64::from(!loss && edit.is_empty())
        })
        .await?;
        ensure!(resumed["localPlaybackUrl"] == url);
        let output=&resumed["performance"]["outputProfile"];
        ensure!(output["quality"]==next_quality && output["bitrateKbps"]==next_rate && output["fps"]==after.stream_fps,
            "unexpected profile after change: {output}");
        if edit.is_empty() {
            ensure!(output == profile);
        } else {
            println!("WGC_EDIT field={edit} quality={next_quality} fps={} kbps={next_rate}",after.stream_fps);
        }
        println!("WGC_RECOVERY automatic={loss} in_place={in_place} control_ms={} same_url=true",requested.elapsed().as_millis());
        recovered.store(true, Ordering::Relaxed);
        let last = viewer.phase(epoch, Some(first), &paints, &after).await?;
        ensure!(engine.status()["localPlaybackUrl"] == url);
        ensure!(engine.status()["playback"]["revision"] == resumed["playback"]["revision"],
            "capture producer changed during the recovered phase");
        viewer.child.kill().await?;
        viewer.check_sound(first.1,last.1,losses,None)?;
        ensure!(viewer.frame_errors==0, "{} invalid or reversed decoded frames",viewer.frame_errors);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    // Collect the last WGC and pipe samples even if the viewer detected
    // damage before the first restart. Preserve the original failure.
    drop(observer);
    let stopped = engine.stop().await;
    if std::env::var("VRCAST_SYNTHETIC_WGC_TRACE").as_deref()==Ok("1") {
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    let shutdown = engine.shutdown().await;
    if let Some((hwnd, key)) = trace_window {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::RemovePropW(hwnd, key) };
    }
    ensure!(!paints.overflow.load(Ordering::Relaxed), "synthetic source marker counter exhausted before teardown");
    ensure!(paints.failed.load(Ordering::Relaxed)==0,"a source paint failed before capture");
    result?;
    stopped?;
    shutdown?;
    Ok(())
}
