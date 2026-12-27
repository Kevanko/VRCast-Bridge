//! Additional readback of synthetic counters on disposable Windows CI only.
use super::*;
use windows::Graphics::Capture::Direct3D11CaptureFrame;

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
    Some(MotionTrace::default())
}

pub(super) struct MotionMarkers {
    seen: [[u64; 64]; 2],
    valid: u64,
    pub(super) invalid: u64,
    mixed: u64,
    first_mixed: Option<[u16; 4]>,
}

impl Default for MotionMarkers {
    fn default() -> Self {
        Self { seen: [[0; 64]; 2], valid: 0, invalid: 0, mixed: 0, first_mixed: None }
    }
}

impl MotionMarkers {
    pub(super) fn observe(&mut self, rows: Option<[u16; 4]>) {
        let Some(rows) = rows else {
            self.invalid += 1;
            return;
        };
        let first = rows[0];
        if rows.iter().any(|&row| row != first) {
            self.mixed += 1;
            self.first_mixed.get_or_insert(rows);
        } else if first.count_ones() % 2 == 0 {
            let phase = usize::from((first >> 12) & 1);
            let tick = usize::from(first & 0x0fff);
            self.seen[phase][tick / 64] |= 1 << (tick % 64);
            self.valid += 1;
        } else {
            self.invalid += 1;
        }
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
pub(super) struct MotionTrace {
    pub(super) chosen: MotionMarkers,
    pub(super) discarded: MotionMarkers,
    pub(super) pipe: MotionMarkers,
    discard_readback: Option<(u32, u32, ID3D11Texture2D)>,
    last_timestamp: Option<i64>,
    frame_count: u64,
    timestamp_gaps: u64,
    max_gap: i64,
}

impl MotionTrace {
    pub(super) fn timestamp(&mut self, frame: &Direct3D11CaptureFrame, period: Duration) {
        self.frame_count += 1;
        let Ok(time) = frame.SystemRelativeTime() else { return };
        if let Some(previous) = self.last_timestamp.replace(time.Duration) {
            let gap = time.Duration - previous;
            self.max_gap = self.max_gap.max(gap);
            self.timestamp_gaps += (gap > (period.as_nanos() / 100) as i64 * 3 / 2) as u64;
        }
    }

    pub(super) fn discard(&mut self, frame: &Direct3D11CaptureFrame, device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<()> {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let content = frame.ContentSize()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc); }
        if !complete_content(content, &desc) { return Err(windows::core::Error::empty()); }
        if !matches!(&self.discard_readback, Some((w, h, _)) if (*w, *h) == (desc.Width, desc.Height)) {
            let staging = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&staging, None, Some(&mut texture))?; }
            self.discard_readback = texture.map(|texture| (desc.Width, desc.Height, texture));
        }
        let (_, _, readback) = self.discard_readback.as_ref().ok_or_else(windows::core::Error::empty)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopyResource(readback, &source);
            context.Map(readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            self.discarded.observe(motion_marker_bgra(&mapped, content.Width as usize, content.Height as usize));
            context.Unmap(readback, 0);
        }
        Ok(())
    }

    pub(super) fn report(&self) {
        eprintln!("capture_motion wgc_frames={} gaps_over_1_5_periods={} max_gap_us={}",
            self.frame_count, self.timestamp_gaps, self.max_gap / 10);
        self.chosen.report("wgc_cpu");
        self.discarded.report("discarded");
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
