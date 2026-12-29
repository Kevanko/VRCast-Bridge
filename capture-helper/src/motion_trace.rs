//! Additional readback of synthetic counters on disposable Windows CI only.
use super::*;
use std::collections::VecDeque;
use windows::Graphics::Capture::Direct3D11CaptureFrame;

// Measure the cost of waiting a fraction of a tick on an empty pool. The
// WinRT callback never reads a surface or blocks on the encoder thread.
pub(super) struct ArrivalProbe {
    token: i64,
    receiver: std::sync::mpsc::Receiver<()>,
    empty: u32,
    caught: u32,
    total_us: u128,
    worst_us: u128,
}

impl ArrivalProbe {
    pub(super) fn listen(pool: &Direct3D11CaptureFramePool) -> Result<Option<Self>> {
        use windows::{core::IInspectable, Foundation::TypedEventHandler};
        if std::env::var("VRCAST_SYNTHETIC_WGC_ARRIVAL").as_deref()!=Ok("1") {return Ok(None);}
        let (sender,receiver)=std::sync::mpsc::sync_channel(1);
        let handler=TypedEventHandler::<Direct3D11CaptureFramePool,IInspectable>::new(move |_,_| {
            let _=sender.try_send(());
            Ok(())
        });
        let token=pool.FrameArrived(&handler)?;
        Ok(Some(Self{token,receiver,empty:0,caught:0,total_us:0,worst_us:0}))
    }

    pub(super) fn read(&mut self, pool:&Direct3D11CaptureFramePool, deadline:Instant) -> Result<Option<Direct3D11CaptureFrame>> {
        let _=self.receiver.try_recv();
        let first=capture_result(pool.TryGetNextFrame())?;
        if first.is_some() {return Ok(first);}
        let start=Instant::now();
        let remaining=(deadline+Duration::from_millis(3)).saturating_duration_since(start);
        if remaining.is_zero() {return Ok(None);}
        self.empty+=1;
        let arrival=if self.receiver.recv_timeout(remaining).is_ok() {
            capture_result(pool.TryGetNextFrame())?
        }else{None};
        let waited=start.elapsed().as_micros();
        self.total_us+=waited;
        self.worst_us=self.worst_us.max(waited);
        self.caught+=u32::from(arrival.is_some());
        Ok(arrival)
    }

    pub(super) fn stop(&self, pool:&Direct3D11CaptureFramePool) {
        let _=pool.RemoveFrameArrived(self.token);
        eprintln!("capture_motion arrival empty={} caught={} total_us={} worst_us={}",
            self.empty,self.caught,self.total_us,self.worst_us);
    }
}

// Measure only this helper. The producer, stress thread, encoder, viewer
// and compositor are separate processes. Cycles are not elapsed time.
pub(super) struct ProcessCost {
    measured: Instant,
    ticks: u64,
    cycles: u64,
}

impl ProcessCost {
    pub(super) fn read() -> Option<Self> {
        use windows::Win32::{
            Foundation::FILETIME,
            System::{Threading::{GetCurrentProcess, GetProcessTimes}, WindowsProgramming::QueryProcessCycleTime},
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let mut cycles = 0;
        // Process pseudo-handle, valid for these synchronous queries only.
        unsafe {
            let handle = GetCurrentProcess();
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
            QueryProcessCycleTime(handle, &mut cycles).ok()?;
        }
        let count = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        Some(Self { measured: Instant::now(), ticks: count(user) + count(kernel), cycles })
    }

    pub(super) fn report(self) {
        if let Some(end) = Self::read() {
            let report = format!("capture_motion cost wall_us={} cpu_100ns={} cycles={}",
                (end.measured - self.measured).as_micros(), end.ticks.saturating_sub(self.ticks),
                end.cycles.saturating_sub(self.cycles));
            eprintln!("{report}");
        }
    }
}

// Probe the optional Windows 11 24H2 property only on a verified synthetic
// source. A write request alone does not establish the effective rate.
pub(super) fn measure_interval(session: &windows::Graphics::Capture::GraphicsCaptureSession, fps: u32) {
    let ms = match std::env::var("VRCAST_SYNTHETIC_WGC_INTERVAL").as_deref() {
        Ok("1") => 1,
        Ok("12") => 12,
        Ok("15") => 15,
        Ok("default") => 0,
        _ => -1,
    };
    let read = || session.MinUpdateInterval().ok().map(|value| value.Duration);
    let before = read();
    let applied = if ms < 0 {
        super::tune_capture(session, fps);
        before != read()
    } else {
        ms > 0 && before.is_some()
            && session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: ms * 10_000 }).is_ok()
    };
    eprintln!(
        "capture_motion interval_100ns before={before:?} requested_ms={ms} applied={applied} after={:?}",
        read()
    );
}

// Never sample ordinary windows, even when the general capture statistics are enabled.
pub(super) fn synthetic_motion_trace(hwnd: HWND, expected_pid: Option<u32>) -> Option<MotionTrace> {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetPropW};

    if std::env::var("VRCAST_SYNTHETIC_WGC_TRACE").as_deref() != Ok("1")
        || std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
        || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
        || expected_pid.is_none()
    {
        return None;
    }
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    let marked = unsafe { GetPropW(hwnd, windows::core::w!("VRCast.Test.MotionTrace")) }.0 == hwnd.0;
    if !marked || len <= 0 || !String::from_utf16_lossy(&class[..len as usize]).starts_with("VRCast.Test.") {
        return None;
    }
    let skip_discard_readback = std::env::var("VRCAST_SYNTHETIC_WGC_SKIP_DISCARD_READBACK").as_deref() == Ok("1");
    eprintln!("capture_motion discard_readback={}", !skip_discard_readback);
    let check_held = std::env::var("VRCAST_SYNTHETIC_WGC_HELD").as_deref()==Ok("1");
    Some(MotionTrace { skip_discard_readback, check_held, ..Default::default() })
}

// Only a trace-enabled synthetic owner can ask its own capture to lose
// the frame pool. Consume the signal before the replacement helper starts.
pub(super) fn close_requested(hwnd: HWND) -> Result<bool> {
    use windows::Win32::UI::WindowsAndMessaging::{GetPropW, RemovePropW};
    let key = windows::core::w!("VRCast.Test.ClosePool");
    unsafe {
        if GetPropW(hwnd, key).0 != hwnd.0 { return Ok(false); }
        Ok(RemovePropW(hwnd, key)?.0 == hwnd.0)
    }
}

#[derive(Clone, Copy)]
pub(super) struct TraceFrame {
    number: u64,
    size: Option<(u32, u32)>,
    timestamp: Option<i64>,
    dequeue_us: u128,
    age_us: Option<i64>,
    dirty: usize,
}

#[derive(Clone, Copy)]
struct MarkerPoint {
    tick: u16,
    stage: &'static str,
    frame: Option<TraceFrame>,
    observed_us: u128,
}

#[derive(Default)]
struct MarkerTimeline {
    history: [VecDeque<MarkerPoint>; 2],
    reversals: [u64; 2],
}

impl MarkerTimeline {
    fn record(&mut self, phase: usize, stage: &str, point: MarkerPoint) {
        use std::fmt::Write as _;

        let history = &mut self.history[phase];
        let reversed = history.back()
            .is_some_and(|last| (point.tick.wrapping_sub(last.tick) & 0x0fff) > 0x0800);
        if history.len() == 5 { let _ = history.pop_front(); }
        history.push_back(point);
        if !reversed { return; }
        self.reversals[phase] += 1;
        if self.reversals[phase] > 4 { return; }

        let mut points = String::new();
        let mut previous_qpc: Option<i64> = None;
        for sample in history {
            let timestamp = sample.frame.and_then(|frame| frame.timestamp);
            let delta = timestamp.zip(previous_qpc).map(|(now, last)| now.saturating_sub(last) / 10);
            previous_qpc = timestamp;
            let _ = write!(points, " {}[tick={},frame={:?},qpc_us={:?},qpc_delta_us={delta:?},dequeue_us={:?},observed_us={},age_us={:?},dirty={:?}]",
                sample.stage, sample.tick, sample.frame.map(|frame| frame.number),
                timestamp.map(|value|value/10),
                sample.frame.map(|frame| frame.dequeue_us), sample.observed_us,
                sample.frame.and_then(|frame| frame.age_us),sample.frame.map(|frame|frame.dirty));
        }
        let phase = if phase == 0 { "initial" } else { "recovered" };
        eprintln!("capture_motion reverse stage={stage} phase={phase} history={points}");
    }
}

struct MotionMarkers {
    seen: [[u64; 64]; 2],
    valid: u64,
    invalid: u64,
    mixed: u64,
    first_mixed: Option<[u16; 4]>,
    timeline: MarkerTimeline,
}

impl Default for MotionMarkers {
    fn default() -> Self {
        Self { seen: [[0; 64]; 2], valid: 0, invalid: 0, mixed: 0, first_mixed: None, timeline: MarkerTimeline::default() }
    }
}

impl MotionMarkers {
    fn observe(&mut self, stage: &'static str, rows: Option<[u16; 4]>, frame: Option<TraceFrame>, observed_us: u128)
        -> Option<(usize, MarkerPoint)>
    {
        let Some(rows) = rows else {
            self.invalid += 1;
            if let Some(frame) = frame.filter(|_| self.invalid <= 8) {
                eprintln!("capture_motion missing_marker stage={stage} frame={} size={:?} dirty={} qpc_us={:?} dequeue_us={}",
                    frame.number,frame.size,frame.dirty,frame.timestamp.map(|t|t/10),frame.dequeue_us);
            }
            return None;
        };
        let first = rows[0];
        if rows.iter().any(|&row| row != first) {
            self.mixed += 1;
            self.first_mixed.get_or_insert(rows);
            if let Some(frame) = frame.filter(|_| self.mixed <= 4) {
                eprintln!("capture_motion mixed stage={stage} frame={} qpc_us={:?} rows={rows:?}",
                    frame.number, frame.timestamp.map(|value|value/10));
            }
        } else if first.count_ones() % 2 == 0 {
            let phase = usize::from((first >> 12) & 1);
            let tick = first & 0x0fff;
            let index = usize::from(tick);
            self.seen[phase][index / 64] |= 1 << (index % 64);
            self.valid += 1;
            let point = MarkerPoint { tick, stage, frame, observed_us };
            self.timeline.record(phase, stage, point);
            return Some((phase, point));
        } else {
            self.invalid += 1;
        }
        None
    }

    fn report(&self, stage: &str) {
        use std::fmt::Write as _;
        let masks = self.seen.each_ref().map(|phase| {
            let Some(start) = phase.iter().position(|&word| word != 0) else { return "-".to_owned() };
            let end = phase.iter().rposition(|&word| word != 0).unwrap();
            let mut mask = format!("{}:", start * 64);
            for word in &phase[start..=end] {
                let _ = write!(mask, "{word:016x}");
            }
            mask
        });
        eprintln!(
            "capture_motion stage={stage} valid={} invalid={} mixed={} first_mixed={:?} initial={} recovered={}",
            self.valid, self.invalid, self.mixed, self.first_mixed, masks[0], masks[1],
        );
    }
}

#[derive(Default)]
struct DropReasons {
    forced: u64,
    startup: u64,
    age: u64,
    step: u64,
    reversed: u64,
    missing: u64,
}

#[derive(Default)]
pub(super) struct MotionTrace {
    chosen: MotionMarkers,
    discarded: MotionMarkers,
    discarded_unreadable: u64,
    skip_discard_readback: bool,
    check_held: bool,
    checks: u8,
    recheck: Option<(TraceFrame,Option<[u16;4]>,bool)>,
    pipe: MotionMarkers,
    wgc_timeline: MarkerTimeline,
    drop_reasons: DropReasons,
    output_frame: Option<TraceFrame>,
    trace_readback: Option<(u32, u32, ID3D11Texture2D)>,
    last_timestamp: Option<i64>,
    frame_count: u64,
    timestamp_gaps: u64,
    max_gap: i64,
    dirty: [u64;4],
}

impl MotionTrace {
    pub(super) fn frame(&mut self, frame:&Direct3D11CaptureFrame, timestamp: Option<i64>, now:Option<i64>,
                        dequeued: Duration, period: Duration) -> TraceFrame {
        self.frame_count += 1;
        if let Some(timestamp) = timestamp {
            if let Some(previous) = self.last_timestamp.replace(timestamp) {
                let gap = timestamp.saturating_sub(previous);
                self.max_gap = self.max_gap.max(gap);
                self.timestamp_gaps += (gap > (period.as_nanos() / 100) as i64 * 3 / 2) as u64;
            }
        }
        // Only on synthetic test windows. Compare region metadata and age
        // before conversion to see if bad frames can be identified without
        // ever examining a marker in production.
        let content=frame.ContentSize().ok();
        let size=content.filter(|r|r.Width>0 && r.Height>0).map(|r|(r.Width as u32,r.Height as u32));
        let dirty=(|| -> Result<usize> {
            let areas=frame.DirtyRegions()?;
            if areas.Size()?==0 {return Ok(1);}
            let rect=areas.GetAt(0)?;
            Ok(if rect.X==0 && rect.Y==0 && size==Some((rect.Width as u32,rect.Height as u32)) {3}else{2})
        })().unwrap_or(0);
        self.dirty[dirty]+=1;
        let age_us=now.zip(timestamp).map(|(n,t)|n.saturating_sub(t)/10);
        TraceFrame { number: self.frame_count, size, timestamp, dequeue_us: dequeued.as_micros(),age_us,dirty }
    }

    pub(super) fn dropped(&mut self, cadence: &FrameCadence, first: Option<i64>, now: Option<i64>, forced: bool) {
        let reasons = &mut self.drop_reasons;
        match (forced, first, now, cadence.last_output) {
            (true, ..) => reasons.forced += 1,
            (_, None, ..) | (_, _, None, _) => reasons.missing += 1,
            (_, Some(first), Some(now), _) if now < first => reasons.reversed += 1,
            (_, _, _, None) if self.output_frame.is_some_and(|frame| frame.timestamp.is_none()) => reasons.missing += 1,
            (_, _, _, None) => reasons.startup += 1,
            (_, Some(first), _, Some(last)) if first < last => reasons.reversed += 1,
            (_, Some(first), Some(now), _) if now.saturating_sub(first) > cadence.maximum_age => reasons.age += 1,
            _ => reasons.step += 1,
        }
    }

    pub(super) fn chosen(&mut self, rows: Option<[u16; 4]>, frame: TraceFrame) {
        if self.output_frame.and_then(|sample|sample.size)!=frame.size {
            eprintln!("capture_motion first_size frame={} size={:?} dirty={} marker={rows:?} dequeue_us={}",
                frame.number,frame.size,frame.dirty,frame.dequeue_us);
        }
        let earlier = self.chosen.timeline.reversals;
        if let Some((phase, point)) = self.chosen.observe("wgc_cpu", rows, Some(frame), frame.dequeue_us) {
            self.wgc_timeline.record(phase, "wgc_dequeued", point);
        }
        let mixed = rows.is_none_or(|r| r.iter().any(|&v|v!=r[0]));
        let reversed = earlier!=self.chosen.timeline.reversals;
        if self.check_held && self.checks<8 && (mixed || reversed || frame.number==150) {
            self.recheck=Some((frame,rows,mixed || reversed));
        }
    }

    // At most eight diagnostic samples on the private marker window.
    // Keep the frame checked out while the source advances two presents.
    // The second staging texture is independent of the production readback.
    pub(super) fn verify_checkout(&mut self, frame:&Direct3D11CaptureFrame, device:&ID3D11Device, context:&ID3D11DeviceContext) {
        let Some((stamp,first,anomaly))=self.recheck.take() else {return;};
        self.checks+=1;
        let start=Instant::now();
        let mode=frame.DirtyRegionMode().ok().map(|m|m.0);
        let next=self.read_bgra(frame,device,context).ok().flatten();
        std::thread::sleep(Duration::from_millis(40));
        let later=self.read_bgra(frame,device,context).ok().flatten();
        let stable=first.is_some() && next==first && later==first;
        eprintln!("capture_motion held frame={} anomaly={anomaly} mode={mode:?} stable={stable} first={first:?} next={next:?} later={later:?} us={}",
            stamp.number,start.elapsed().as_micros());
    }

    pub(super) fn set_output_frame(&mut self, frame: Option<TraceFrame>) {
        self.output_frame = frame;
    }

    pub(super) fn pipe(&mut self, nv12: &[u8], width:u32, height:u32, written: Duration) {
        // Inspect the previously selected content rectangle on repeats as
        // well. Black letterboxing around a portrait source is not a guard.
        let (w,h)=self.output_frame.and_then(|sample|sample.size).unwrap_or((width,height));
        let area=scaler::destination(w,h,width,height);
        let rows=motion_marker((area.right-area.left) as usize,(area.bottom-area.top) as usize,
            |x,y| nv12[(area.top as usize+y)*width as usize+area.left as usize+x]);
        let _ = self.pipe.observe("pipe", rows, self.output_frame, written.as_micros());
    }

    pub(super) fn chosen_gpu(&mut self, frame: &Direct3D11CaptureFrame, stamp: TraceFrame, device: &ID3D11Device, context: &ID3D11DeviceContext) {
        let rows = self.read_bgra(frame, device, context).ok().flatten();
        self.chosen(rows, stamp);
    }

    pub(super) fn discard(&mut self, frame: &Direct3D11CaptureFrame, stamp: TraceFrame, device: &ID3D11Device, context: &ID3D11DeviceContext) {
        // Dequeue timing and drop reasons are recorded even without this copy.
        if self.skip_discard_readback { return; }
        let Ok(rows) = self.read_bgra(frame, device, context) else {
            // A superseded frame can still be clipped to the old pool.
            // Do not count a rejected read as a decoded marker error.
            self.discarded_unreadable += 1;
            return;
        };
        if let Some((phase, point)) = self.discarded.observe("discarded", rows, Some(stamp), stamp.dequeue_us) {
            self.wgc_timeline.record(phase, "wgc_dequeued", point);
        }
    }

    fn read_bgra(&mut self, frame: &Direct3D11CaptureFrame, device: &ID3D11Device, context: &ID3D11DeviceContext)
        -> Result<Option<[u16; 4]>>
    {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let content = frame.ContentSize()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc); }
        if !complete_content(content, &desc) { return Err(windows::core::Error::empty()); }
        if !matches!(&self.trace_readback, Some((w, h, _)) if (*w, *h) == (desc.Width, desc.Height)) {
            let staging = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&staging, None, Some(&mut texture))?; }
            self.trace_readback = texture.map(|texture| (desc.Width, desc.Height, texture));
        }
        let (_, _, readback) = self.trace_readback.as_ref().ok_or_else(windows::core::Error::empty)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let rows = unsafe {
            context.CopyResource(readback, &source);
            context.Map(readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let rows = motion_marker_bgra(&mapped, content.Width as usize, content.Height as usize);
            context.Unmap(readback, 0);
            rows
        };
        Ok(rows)
    }

    pub(super) fn report(&self) {
        eprintln!("capture_motion dirty unavailable_empty_partial_full={:?}",self.dirty);
        eprintln!("capture_motion wgc_frames={} gaps_over_1_5_periods={} max_gap_us={}",
            self.frame_count, self.timestamp_gaps, self.max_gap / 10);
        let reasons = &self.drop_reasons;
        eprintln!("capture_motion drop_reasons age={} step={} reversed={} missing={} startup={} forced={}",
            reasons.age, reasons.step, reasons.reversed, reasons.missing, reasons.startup, reasons.forced);
        eprintln!("capture_motion reversals initial_recovered wgc_dequeued={:?} wgc_cpu={:?} discarded={:?} pipe={:?}",
            self.wgc_timeline.reversals, self.chosen.timeline.reversals,
            self.discarded.timeline.reversals, self.pipe.timeline.reversals);
        self.chosen.report("wgc_cpu");
        self.discarded.report("discarded");
        eprintln!("capture_motion discarded_unreadable={}", self.discarded_unreadable);
        self.pipe.report("pipe");
    }
}

// Match the synthetic fixture's four rows of sixteen cells. Only the marker
// payload and consistency are recorded. No window pixel values leave the helper.
pub(super) fn motion_marker(width: usize, height: usize, sample: impl Fn(usize, usize) -> u8) -> Option<[u16; 4]> {
    if width < 16 || height < 4 { return None; }
    let mut rows = [0u16; 4];
    for (row, value) in rows.iter_mut().enumerate() {
        let y = (2 * row + 1) * height / 8;
        let left = sample(width / 32, y);
        let right = sample(31 * width / 32, y);
        if !(68..=105).contains(&left) || !(68..=105).contains(&right)
            || (row < 2 && left <= right) || (row >= 2 && left >= right) {
            return None;
        }
        for bit in 0..14 {
            let luma = sample((2 * bit + 3) * width / 32, y);
            if (65..175).contains(&luma) { return None; }
            if (luma >= 175) ^ (row % 2 == 1) { *value |= 1 << bit; }
        }
    }
    Some(rows)
}

pub(super) unsafe fn motion_marker_bgra(mapped: &D3D11_MAPPED_SUBRESOURCE, width: usize, height: usize) -> Option<[u16; 4]> {
    let pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null() || width > pitch / 4 { return None; }
    motion_marker(width, height, |x, y| {
        let pixel = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(y * pitch + x * 4), 4) };
        (16 + (257 * u32::from(pixel[2]) + 504 * u32::from(pixel[1]) + 98 * u32::from(pixel[0])) / 1000) as u8
    })
}
