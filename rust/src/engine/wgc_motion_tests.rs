//! Decode the same live HLS connection across a manual WGC video recovery.

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdout},
    sync::mpsc,
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HDC, SRCCOPY, StretchDIBits,
    },
};

const FPS: u32 = 30;
const COLS: usize = 16;
const ROWS: usize = 4;
const WIDTH: usize = 160;
const HEIGHT: usize = 40;
const COUNT_MASK: u32 = (1 << 12) - 1;
const PHASE_BIT: u32 = COUNT_MASK + 1;
const SOURCE_CODES: usize = (PHASE_BIT * 2) as usize;
const ERROR_SAMPLES: usize = 12;

struct Paints {
    // Zero means this marker never completed a paint or buffer swap. This is completion
    // on the source thread, independent of compositor delivery or WGC.
    completed_us: [AtomicU32; SOURCE_CODES],
    failed: AtomicU32,
}

impl Paints {
    fn time(&self, code: u32) -> Option<u32> {
        self.completed_us[code as usize].load(Ordering::Acquire).checked_sub(1)
    }
}

pub(super) struct Source {
    epoch: Instant,
    recovered: Arc<AtomicBool>,
    last: Option<u32>,
    paints: Arc<Paints>,
    renderer: Renderer,
}

#[derive(Clone, Copy, Debug)]
enum Renderer {
    Wgl,
    Gdi,
}

impl Source {
    pub(super) unsafe fn paint(&mut self, dc: HDC, rect: RECT) {
        let tick = (self.epoch.elapsed().as_millis() * u128::from(FPS) / 1000) as u32 & COUNT_MASK;
        let code = tick
            | if self.recovered.load(Ordering::Relaxed) {
                PHASE_BIT
            } else {
                0
            };
        if self.last == Some(code) {
            return;
        }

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
        let result = match self.renderer {
            Renderer::Wgl => wgl::present(dc, rect, &pixels),
            Renderer::Gdi => Self::paint_gdi(dc, rect, &pixels),
        };
        match result {
            Ok(()) => {
                self.last = Some(code);
                self.paints.completed_us[code as usize].store(
                    self.epoch.elapsed().as_micros() as u32 + 1,
                    Ordering::Release,
                );
            }
            Err(error) => {
                if self.paints.failed.fetch_add(1, Ordering::Relaxed) == 0 {
                    eprintln!("WGC_MOTION source renderer={:?} first_paint_error={error:#}", self.renderer);
                }
            }
        }
    }

    fn paint_gdi(dc: HDC, rect: RECT, pixels: &[u32; COLS * ROWS]) -> Result<()> {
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
        Ok(())
    }
}

mod wgl {
    use super::*;
    use std::{
        cell::OnceCell,
        ffi::{CStr, c_void},
        mem::size_of,
        ptr,
    };
    use windows_sys::Win32::{
        Graphics::Gdi::WindowFromDC,
        UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongW, SetWindowLongW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS},
    };

    const PFD_DOUBLEBUFFER: u32 = 0x0000_0001;
    const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
    const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;
    const PFD_TYPE_RGBA: u8 = 0;
    const GL_BACK: u32 = 0x0405;
    const GL_RGBA: u32 = 0x1908;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;
    const GL_RENDERER: u32 = 0x1f01;

    // Test-only bindings for the Win32 pixel format and OpenGL 1.1 entry
    // points. Keep the legacy renderer out of application dependencies.
    #[repr(C)]
    #[derive(Default)]
    struct PixelFormat {
        size: u16,
        version: u16,
        flags: u32,
        pixel_type: u8,
        color_bits: u8,
        red_bits: u8,
        red_shift: u8,
        green_bits: u8,
        green_shift: u8,
        blue_bits: u8,
        blue_shift: u8,
        alpha_bits: u8,
        alpha_shift: u8,
        accum_bits: u8,
        accum_red_bits: u8,
        accum_green_bits: u8,
        accum_blue_bits: u8,
        accum_alpha_bits: u8,
        depth_bits: u8,
        stencil_bits: u8,
        aux_buffers: u8,
        layer_type: u8,
        reserved: u8,
        layer_mask: u32,
        visible_mask: u32,
        damage_mask: u32,
    }

    const _: () = assert!(size_of::<PixelFormat>() == 40);

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn ChoosePixelFormat(dc: HDC, requested: *const PixelFormat) -> i32;
        fn DescribePixelFormat(dc: HDC, format: i32, size: u32, actual: *mut PixelFormat) -> i32;
        fn SetPixelFormat(dc: HDC, format: i32, requested: *const PixelFormat) -> i32;
        fn SwapBuffers(dc: HDC) -> i32;
    }

    #[link(name = "opengl32")]
    unsafe extern "system" {
        fn wglCreateContext(dc: HDC) -> *mut c_void;
        fn wglDeleteContext(context: *mut c_void) -> i32;
        fn wglMakeCurrent(dc: HDC, context: *mut c_void) -> i32;
        fn glDrawBuffer(buffer: u32);
        fn glViewport(x: i32, y: i32, width: i32, height: i32);
        fn glRasterPos2i(x: i32, y: i32);
        fn glPixelZoom(x: f32, y: f32);
        fn glDrawPixels(width: i32, height: i32, format: u32, kind: u32, pixels: *const c_void);
        fn glGetError() -> u32;
        fn glGetString(name: u32) -> *const u8;
    }

    struct Context(*mut c_void);

    thread_local! {
        // Pattern owns and services one HWND on this thread. Never transfer its
        // rendering context or retry SetPixelFormat on the same window.
        static CONTEXT: OnceCell<std::result::Result<Context, String>> = const { OnceCell::new() };
    }

    impl Drop for Context {
        fn drop(&mut self) {
            // SAFETY: this is our thread-local context, unbound after each draw.
            unsafe { wglDeleteContext(self.0) };
        }
    }

    struct Current;

    impl Current {
        fn bind(dc: HDC, context: &Context) -> Result<Self> {
            // SAFETY: the DC belongs to the same window and pixel format.
            ensure!(unsafe { wglMakeCurrent(dc, context.0) } != 0,
                "wglMakeCurrent: {}", std::io::Error::last_os_error());
            Ok(Self)
        }
    }

    impl Drop for Current {
        fn drop(&mut self) {
            // SAFETY: disassociate the current context before the window
            // thread releases its client DC, including on an error path.
            if unsafe { wglMakeCurrent(ptr::null_mut(), ptr::null_mut()) } == 0 {
                eprintln!("WGC_MOTION wglMakeCurrent unbind: {}", std::io::Error::last_os_error());
            }
        }
    }

    impl Context {
        fn create(dc: HDC) -> Result<Self> {
            let size = size_of::<PixelFormat>();
            let required = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
            let requested = PixelFormat {
                size: size as u16,
                version: 1,
                flags: required,
                pixel_type: PFD_TYPE_RGBA,
                color_bits: 24,
                ..Default::default()
            };
            let mut actual = PixelFormat::default();
            // SAFETY: called with the synthetic HWND's client DC exclusively
            // on its owner thread. Win32 receives fixed-size ABI structures.
            unsafe {
                let hwnd = WindowFromDC(dc);
                ensure!(!hwnd.is_null(), "missing synthetic WGL window");
                let original = GetWindowLongW(hwnd, GWL_STYLE);
                let clipped = original | (WS_CLIPCHILDREN | WS_CLIPSIBLINGS) as i32;
                ensure!(original != 0 && SetWindowLongW(hwnd, GWL_STYLE, clipped) != 0,
                    "set WGL window style: {}", std::io::Error::last_os_error());
                let format = ChoosePixelFormat(dc, &requested);
                ensure!(format != 0 && DescribePixelFormat(dc, format, size as u32, &mut actual) != 0,
                    "choose WGL pixel format: {}", std::io::Error::last_os_error());
                ensure!(actual.flags & required == required && actual.pixel_type == PFD_TYPE_RGBA
                    && actual.color_bits >= 24,
                    "WGL pixel format {format} is not double-buffered RGB (flags={:#x}, bits={})",
                    actual.flags, actual.color_bits);
                ensure!(SetPixelFormat(dc, format, &actual) != 0,
                    "SetPixelFormat: {}", std::io::Error::last_os_error());
                let handle = wglCreateContext(dc);
                ensure!(!handle.is_null(), "wglCreateContext: {}", std::io::Error::last_os_error());
                let context = Self(handle);
                let _current = Current::bind(dc, &context)?;
                let name = glGetString(GL_RENDERER);
                if !name.is_null() {
                    println!("WGC_MOTION wgl format={format} flags={:#x} color_bits={} renderer={}",
                        actual.flags, actual.color_bits, CStr::from_ptr(name.cast()).to_string_lossy());
                }
                Ok(context)
            }
        }

        fn present(&self, dc: HDC, rect: RECT, pixels: &[u32; COLS * ROWS]) -> Result<()> {
            // Desktop OpenGL draw-pixel rows start at the bottom. Expand every
            // code cell into its full rectangle, using an opaque RGBA bitmap.
            let mut rgba = [[0u8; 4]; COLS * ROWS];
            for (dst, src) in rgba.chunks_exact_mut(COLS).zip(pixels.rchunks_exact(COLS)) {
                for (out, pixel) in dst.iter_mut().zip(src) {
                    let [b, g, r, _] = pixel.to_le_bytes();
                    *out = [r, g, b, 255];
                }
            }
            let _current = Current::bind(dc, self)?;
            // SAFETY: the WGL context is current, the array contains exactly
            // COLS * ROWS contiguous RGBA pixels, and drawing uses the back
            // buffer until the one SwapBuffers call for this complete marker.
            unsafe {
                glDrawBuffer(GL_BACK);
                glViewport(0, 0, rect.right, rect.bottom);
                glRasterPos2i(-1, -1);
                glPixelZoom(rect.right as f32 / COLS as f32, rect.bottom as f32 / ROWS as f32);
                glDrawPixels(COLS as i32, ROWS as i32, GL_RGBA, GL_UNSIGNED_BYTE, rgba.as_ptr().cast());
                let error = glGetError();
                ensure!(error == 0, "OpenGL back-buffer draw failed: {error:#x}");
                ensure!(SwapBuffers(dc) != 0, "SwapBuffers: {}", std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    pub(super) fn present(dc: HDC, rect: RECT, pixels: &[u32; COLS * ROWS]) -> Result<()> {
        CONTEXT.with(|slot| {
            match slot.get_or_init(|| Context::create(dc).map_err(|error| format!("{error:#}"))) {
                Ok(context) => context.present(dc, rect, pixels),
                Err(error) => anyhow::bail!("{error}"),
            }
        })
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
    let mut payload = None;
    for row in 0..ROWS {
        let (red, blue) = if row < 2 {
            (0, COLS - 1)
        } else {
            (COLS - 1, 0)
        };
        let rgb @ [r, g, b] = sample(frame, row, red);
        if r < 150 || g > 100 || b > 100 {
            return Err(Invalid::RedGuard { row, col: red, rgb });
        }
        let rgb @ [r, g, b] = sample(frame, row, blue);
        if b < 150 || g > 120 || r > 100 {
            return Err(Invalid::BlueGuard { row, col: blue, rgb });
        }
        let mut bits = 0u32;
        for col in 1..COLS - 1 {
            let rgb @ [r, g, b] = sample(frame, row, col);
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
    _logs: AbortOnDropHandle<()>,
    pixels: [u8; WIDTH * HEIGHT * 3],
    decoded: usize,
}

impl Viewer {
    fn open(tools: &Tools, url: &str) -> Result<Self> {
        let mut cmd = tools.ffmpeg();
        cmd.env_remove("http_proxy");
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "info",
            "-xerror",
            "-threads",
            "2",
            "-filter_threads",
            "1",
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
            "scale=160:40:flags=area,format=rgb24,showinfo=checksum=0",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let mut child = cmd.spawn()?;
        let pipe = child.stdout.take().context("missing decoded video pipe")?;
        let stderr = child
            .stderr
            .take()
            .context("missing decoder timestamp pipe")?;
        let (send, timestamps) = mpsc::channel(64);
        let logs = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("Parsed_showinfo") {
                    if let Some(pts) = line
                        .split_whitespace()
                        .find_map(|field| field.strip_prefix("pts_time:")?.parse::<f64>().ok())
                    {
                        if send.send(pts).await.is_err() {
                            break;
                        }
                    }
                } else if line.contains("Error") || line.contains("Invalid") {
                    eprintln!("WGC_MOTION decoder {line}");
                }
            }
        });
        Ok(Self {
            child,
            pipe,
            timestamps,
            _logs: AbortOnDropHandle::new(logs),
            pixels: [0; WIDTH * HEIGHT * 3],
            decoded: 0,
        })
    }

    async fn phase(
        &mut self,
        epoch: Instant,
        previous_phase: Option<(u32, f64)>,
        paints: &Paints,
    ) -> Result<(u32, f64)> {
        let recovered = previous_phase.is_some();
        let label = if recovered { "recovered" } else { "initial" };
        let trace = std::env::var("VRCAST_SYNTHETIC_WGC_TRACE").as_deref() == Ok("1");
        let mut first_pts = None;
        let mut last_pts = 0.0;
        let mut last_change = 0.0;
        let mut previous = 0;
        let (mut frames, mut unique, mut missing, mut corrupt) = (0, 0, 0, 0);
        let mut missing_ticks = Vec::new();
        let (mut painted_missing, mut decoded_without_paint) = (0, 0);
        let (mut preroll, mut preroll_other_phase) = (0, 0);
        let (mut preroll_first, mut preroll_last) = (None, None);
        let mut invalid_reasons = [0; 6];
        let (mut max_repeat, mut max_gap) = (0.0f64, 0.0f64);
        let mut latency = Vec::new();
        let mut paint_age = Vec::new();
        let mut last_arrival = Instant::now();
        let mut max_arrival_gap = Duration::ZERO;
        timeout(Duration::from_secs(18), async {
            loop {
                let pts = self.timestamps.recv().await.context("decoder stopped reporting timestamps")?;
                self.pipe.read_exact(&mut self.pixels).await.context("decoder stopped producing pictures")?;
                let now = Instant::now();
                self.decoded += 1;
                let marker = identify(&self.pixels).and_then(|code| {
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
                    if (phase_started && corrupt < ERROR_SAMPLES) || (!phase_started && preroll <= 3) {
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
                    ensure!(frames == 0 || tick >= previous, "{label}: source counter reversed ({previous} -> {tick})");
                    if frames == 0 || tick != previous {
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
                    latency.push(now.duration_since(epoch).as_secs_f64() - f64::from(tick) / f64::from(FPS));
                    if let Some(painted_us) = paints.time(code) {
                        paint_age.push(now.duration_since(epoch).as_secs_f64() * 1000. - f64::from(painted_us) / 1000.);
                    } else {
                        decoded_without_paint += 1;
                    }
                } else {
                    corrupt += 1;
                }
                frames += 1;
                if pts - start >= 4.0 {
                    max_repeat = max_repeat.max(pts - last_change);
                    break;
                }
                ensure!(frames < 240, "{label}: exceeded the bounded 480p30 sample");
            }
            Ok::<_, anyhow::Error>(())
        }).await.with_context(|| format!("{label}: decoder timed out after {frames} frames ({unique} unique), \
            pre_frames={preroll} pre_other_phase={preroll_other_phase} pre_first_pts={preroll_first:?} \
            pre_last_pts={preroll_last:?}"))??;

        latency.sort_by(f64::total_cmp);
        paint_age.sort_by(f64::total_cmp);
        println!(
            "WGC_MOTION {label} invalid_counts red_guard={} blue_guard={} data_level={} row_mismatch={} \
             parity={} wrong_phase={} skipped_painted_ticks={painted_missing} skipped_unpainted_ticks={} \
             decoded_without_successful_paint={decoded_without_paint} total_failed_paints={} median_paint_age_ms={:?}",
            invalid_reasons[0], invalid_reasons[1], invalid_reasons[2], invalid_reasons[3],
            invalid_reasons[4], invalid_reasons[5], missing as usize - painted_missing,
            paints.failed.load(Ordering::Relaxed), paint_age.get(paint_age.len() / 2),
        );
        println!(
            "WGC_MOTION {label} frames={frames} unique={unique} repeated={} skipped_source_ticks={missing} corrupt={corrupt} \
             max_motion_gap_ms={:.1} max_pts_gap_ms={:.1} max_arrival_gap_ms={} median_source_age_ms={:.1}",
            frames - unique - corrupt,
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
        ensure!(
            corrupt == 0,
            "{label}: invalid chroma, orientation or source counter"
        );
        ensure!(
            frames >= 110 && unique >= 40 && max_repeat < 0.5 && max_gap < 0.25,
            "{label}: sustained video pacing or motion regression"
        );
        Ok((previous, last_pts))
    }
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
    let renderer = match std::env::var("VRCAST_WGC_MOTION_SOURCE").as_deref() {
        Ok("wgl") | Err(std::env::VarError::NotPresent) => Renderer::Wgl,
        Ok("gdi") => Renderer::Gdi,
        _ => anyhow::bail!("VRCAST_WGC_MOTION_SOURCE must be wgl or gdi"),
    };
    println!("WGC_MOTION source renderer={renderer:?}");
    let epoch = Instant::now();
    let recovered = Arc::new(AtomicBool::new(false));
    let paints = Arc::new(Paints {
        completed_us: std::array::from_fn(|_| AtomicU32::new(0)),
        failed: AtomicU32::new(0),
    });
    let pattern = win::Pattern::motion(Source {
        epoch,
        recovered: recovered.clone(),
        last: None,
        paints: paints.clone(),
        renderer,
    })?;
    let listener = output::fixture_http_listener()?;
    let port = listener.local_addr()?.port();
    let mut config = settings(port);
    config["captureMode"] = json!("window");
    config["captureWindowHandle"] = json!(&pattern.hwnd);
    config["audioProcessId"] = json!(std::process::id());
    let engine = Engine::new(tools.data.clone(), tools.directory.clone(), config)?;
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
    let result = async {
        engine.screen().await?;
        wait_for(&engine, "first HLS segment", 8, |s| {
            s["stream"]["ready"] == true
        })
        .await?;
        let mut viewer = Viewer::open(&tools, &url)?;
        let first = viewer.phase(epoch, None, &paints).await?;
        let active = engine.status();
        ensure!(active["localPlaybackUrl"] == url && active["activeKind"] == "screen");
        let profile = &active["performance"]["outputProfile"];
        ensure!(
            profile["quality"] == "480p"
                && profile["fps"] == 30
                && profile["encoderMode"] == "cpu"
                && profile["bitrateKbps"] == 1500,
            "unexpected WGC motion profile: {profile}"
        );
        let revision = active["playback"]["revision"]
            .as_u64()
            .context("missing capture revision")?;
        engine.recover_video(revision).await?;
        let resumed = wait_for(&engine, "manual WGC recovery", 6, |s| {
            s["playback"]["busy"] == false
                && s["activeKind"] == "screen"
                && s["performance"]["quality"]["manualRestarts"] == 1
        })
        .await?;
        ensure!(resumed["localPlaybackUrl"] == url && resumed["playback"]["revision"] != revision);
        ensure!(resumed["performance"]["outputProfile"] == active["performance"]["outputProfile"]);
        recovered.store(true, Ordering::Relaxed);
        viewer.phase(epoch, Some(first), &paints).await?;
        ensure!(engine.status()["localPlaybackUrl"] == url);
        viewer.child.kill().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let shutdown = engine.shutdown().await;
    if let Some((hwnd, key)) = trace_window {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::RemovePropW(hwnd, key) };
    }
    result?;
    shutdown?;
    Ok(())
}
