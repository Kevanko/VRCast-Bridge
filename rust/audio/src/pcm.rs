//! Fixed 48 kHz stereo output. No heap allocation in the steady-state path.

use crate::control::{Controls, Snapshot};
use anyhow::{Result, ensure};
use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::time::{Duration, Instant};

pub const RATE: usize = 48_000;
pub const FRAME_BYTES: usize = 4;
pub const BLOCK: usize = RATE * 80 / 1000;
const CAPACITY: usize = RATE * 400 / 1000;
const MAX_GAP: u128 = 5 * RATE as u128;
const MAX_SKEW: usize = RATE * 35 / 1000;

/// One frame at most per 10 ms of ordinary capture. Even a small difference
/// between the sound-card quartz and the host clock otherwise fills the ring
/// over a long stream. Large gaps and clock catch-up use the normal path.
pub(crate) fn timed_count(available: usize, wanted: usize) -> Option<usize> {
    if !(RATE / 200..BLOCK).contains(&wanted) { return None; }
    let adjustment = (wanted / (RATE / 100)).max(1);
    if available > wanted + MAX_SKEW {
        Some(wanted + adjustment)
    } else if available < wanted && wanted - available <= adjustment {
        Some(available)
    } else {
        None
    }
}

#[derive(Default)]
pub struct Clock {
    written: u128,
}

impl Clock {
    pub fn due(&self, elapsed: Duration) -> Result<usize> {
        let target = elapsed.as_nanos() * RATE as u128 / 1_000_000_000;
        let due = target.saturating_sub(self.written);
        ensure!(due <= MAX_GAP,
            "Audio clock discontinuity: {} ms, restarting capture", due * 1000 / RATE as u128);
        Ok(due.min(BLOCK as u128) as usize)
    }

    pub fn commit(&mut self, frames: usize) {
        self.written += frames as u128;
    }
}

pub struct Ring {
    frames: VecDeque<[i16; 2]>,
}

impl Ring {
    pub fn new() -> Self {
        Self { frames: VecDeque::with_capacity(CAPACITY) }
    }

    pub fn push(&mut self, frame: [i16; 2]) {
        if self.frames.len() == CAPACITY { self.frames.pop_front(); }
        self.frames.push_back(frame);
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    pub fn read(&mut self, output: &mut [u8]) {
        let have = self.frames.len().min(output.len() / FRAME_BYTES);
        let (data, silence) = output.split_at_mut(have * FRAME_BYTES);
        for (frame, bytes) in self.frames.drain(..have).zip(data.chunks_exact_mut(FRAME_BYTES)) {
            bytes[..2].copy_from_slice(&frame[0].to_le_bytes());
            bytes[2..].copy_from_slice(&frame[1].to_le_bytes());
        }
        silence.fill(0);
    }

    pub(crate) fn read_timed(&mut self, output: &mut [u8]) {
        let wanted = output.len() / FRAME_BYTES;
        let Some(count) = timed_count(self.frames.len(), wanted) else {
            self.read(output);
            return;
        };
        // Spread the correction across an entire packet instead of inserting
        // a silent sample or dropping a discontinuous frame at the boundary.
        // Exact endpoint samples keep adjacent packets contiguous.
        for (index, bytes) in output.chunks_exact_mut(FRAME_BYTES).enumerate() {
            let position = index * (count - 1);
            let left = position / (wanted - 1);
            let fraction = (position % (wanted - 1)) as f32 / (wanted - 1) as f32;
            let a = self.frames[left];
            let b = self.frames[(left + 1).min(count - 1)];
            for ch in 0..2 {
                let value = f32::from(a[ch]) + (f32::from(b[ch]) - f32::from(a[ch])) * fraction;
                bytes[2 * ch..2 * ch + 2].copy_from_slice(&(value.round_ties_even() as i16).to_le_bytes());
            }
        }
        drop(self.frames.drain(..count));
    }
}

pub trait Source {
    fn period(&self) -> Duration;
    fn drain(&mut self, controls: Snapshot, output: &mut Ring) -> Result<()>;
}

pub struct Silence;

impl Source for Silence {
    fn period(&self) -> Duration { Duration::from_millis(20) }
    fn drain(&mut self, _: Snapshot, _: &mut Ring) -> Result<()> { Ok(()) }
}

pub fn stream(mut source: impl Source, controls: &Controls, mut output: impl Write) -> Result<()> {
    let mut ring = Ring::new();
    let mut buffer = [0u8; BLOCK * FRAME_BYTES];
    let mut clock = Clock::default();
    let start = Instant::now();
    let period = source.period();
    let mut next = start + period;
    loop {
        let state = controls.wait(next.saturating_duration_since(Instant::now()), None);
        if state.stop { break; }
        source.drain(state, &mut ring)?;
        let frames = clock.due(start.elapsed())?;
        if frames > 0 {
            let bytes = &mut buffer[..frames * FRAME_BYTES];
            ring.read_timed(bytes);
            match output.write_all(bytes).and_then(|_| output.flush()) {
                Ok(()) => clock.commit(frames),
                Err(err) if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => break,
                Err(err) => return Err(err.into()),
            }
        }
        next += period;
        let now = Instant::now();
        if next <= now { next = now + period; }
    }
    Ok(())
}

pub fn sample(value: f32) -> i16 {
    if !value.is_finite() { return 0; }
    (value * 32768.).round_ties_even().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

const SETTLE: usize = RATE * 60 / 1000;
const RAMP: usize = RATE * 100 / 1000;

/// Process loopback supplies 32-bit signed samples after the Windows session
/// fader. Apply inverse gain only after the mixer has settled. Disable it for
/// the entire packet if any sample still reflects the previous level.
#[derive(Default)]
pub struct ProcessPcm {
    revision: Option<u64>,
    settle: usize,
    gain: f32,
    step: f32,
}

impl ProcessPcm {
    pub fn convert(&mut self, packet: Option<&[u8]>, frames: usize, state: Snapshot, out: &mut Ring) {
        let level = state.actual_level.clamp(0.001, 1.);
        let target = 1. / level;
        if self.revision != Some(state.revision) {
            self.revision = Some(state.revision);
            self.settle = SETTLE;
            self.gain = 1.;
            self.step = target.powf(1. / RAMP as f32);
        }
        let limit = level * 2147483648.;
        if target > 1. && packet.is_some_and(|p| p.chunks_exact(4).any(|s| pcm32(s).abs() > limit)) {
            self.gain = 1.;
            self.settle = SETTLE + frames;
        }
        for frame in 0..frames {
            if self.settle > 0 { self.settle -= 1; }
            else if self.gain < target { self.gain = target.min(self.gain * self.step); }
            let pair = packet.and_then(|p| p.get(frame * 8..frame * 8 + 8));
            if let Some(pair) = pair {
                let scale = self.gain * state.gain / 2147483648.;
                out.push([sample(pcm32(&pair[..4]) * scale), sample(pcm32(&pair[4..]) * scale)]);
            } else {
                out.push([0, 0]);
            }
        }
    }
}

fn pcm32(bytes: &[u8]) -> f32 {
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Encoding {
    U8,
    I16,
    I24,
    I32,
    Float,
    Double,
}

impl Encoding {
    fn width(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I24 => 3,
            Self::I32 | Self::Float => 4,
            Self::Double => 8,
        }
    }

    fn decode(self, bytes: &[u8]) -> f32 {
        match self {
            Self::U8 => (bytes[0] as f32 - 128.) / 128.,
            Self::I16 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.,
            Self::I24 => i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) as f32 / 2147483648.,
            Self::I32 => pcm32(bytes) / 2147483648.,
            Self::Float => f32::from_le_bytes(bytes.try_into().unwrap()),
            Self::Double => f64::from_le_bytes(bytes.try_into().unwrap()) as f32,
        }
    }
}

fn matrix(channels: usize, mut mask: u32) -> Vec<[f32; 2]> {
    if channels == 1 { return vec![[1., 1.]]; }
    if channels == 2 { return vec![[1., 0.], [0., 1.]]; }
    if mask.count_ones() as usize != channels {
        mask = match channels {
            3 => 0x7, 4 => 0x33, 5 => 0x37, 6 => 0x3f, 7 => 0x70f, 8 => 0x63f, _ => 0,
        };
    }
    let side = std::f32::consts::FRAC_1_SQRT_2;
    let back = if mask & 0x600 != 0 { 0.5 } else { side };
    let mut sum = [0f32; 2];
    let mut rows = Vec::with_capacity(channels);
    for _ in 0..channels {
        let speaker = mask & mask.wrapping_neg();
        mask ^= speaker;
        let row = match speaker {
            1 => [1., 0.], 2 => [0., 1.],
            4 => [side, side], 8 => [0.5, 0.5],
            16 => [back, 0.], 32 => [0., back],
            64 | 512 => [side, 0.], 128 | 1024 => [0., side],
            _ => [0.5, 0.5],
        };
        sum[0] += row[0];
        sum[1] += row[1];
        rows.push(row);
    }
    let scale = 1. / sum[0].max(sum[1]).max(1.);
    for pair in &mut rows {
        pair[0] *= scale;
        pair[1] *= scale;
    }
    rows
}

/// A fixed polyphase filter avoids drifting at 44.1 kHz. The common 48 kHz
/// device path has no resampler and allocates no coefficient table.
const TAPS: usize = 32;
const PHASES: usize = 256;

struct Resampler {
    rate: usize,
    phase: usize,
    kernels: Vec<[f32; TAPS]>,
    samples: [[f32; 2]; TAPS],
    next: usize,
}

impl Resampler {
    fn new(rate: usize) -> Self {
        let cutoff = (RATE as f64 / rate as f64).min(1.) * 0.94;
        let kernels = (0..PHASES).map(|phase| {
            let mut kernel = [0.; TAPS];
            let mut total = 0f64;
            for (tap, coefficient) in kernel.iter_mut().enumerate() {
                let offset = tap as f64 - (TAPS - 1) as f64 / 2. - phase as f64 / PHASES as f64;
                let x = std::f64::consts::PI * offset * cutoff;
                let sinc = if x.abs() < 1e-10 { 1. } else { x.sin() / x };
                let window = 0.5 - 0.5 * (std::f64::consts::TAU * tap as f64 / (TAPS - 1) as f64).cos();
                total += sinc * window;
                *coefficient = (sinc * window) as f32;
            }
            for coefficient in &mut kernel { *coefficient /= total as f32; }
            kernel
        }).collect();
        Self { rate, phase: 0, kernels, samples: [[0.; 2]; TAPS], next: 0 }
    }

    fn frame(&mut self, frame: [f32; 2], gain: f32, out: &mut Ring) {
        self.samples[self.next] = frame;
        self.next = (self.next + 1) % TAPS;
        self.phase += RATE;
        while self.phase >= self.rate {
            self.phase -= self.rate;
            let phase = self.phase * PHASES / RATE;
            let mut pair = [0.; 2];
            for (tap, coefficient) in self.kernels[phase].iter().enumerate() {
                let index = (self.next + TAPS - 1 - tap) % TAPS;
                pair[0] += self.samples[index][0] * coefficient;
                pair[1] += self.samples[index][1] * coefficient;
            }
            out.push([sample(pair[0] * gain), sample(pair[1] * gain)]);
        }
    }
}

pub struct Mix {
    encoding: Encoding,
    matrix: Vec<[f32; 2]>,
    resampler: Option<Resampler>,
    stride: usize,
}

impl Mix {
    pub fn new(encoding: Encoding, channels: usize, mask: u32, rate: usize, stride: usize) -> Result<Self> {
        ensure!((1..=32).contains(&channels), "Unsupported channel count.");
        ensure!((8_000..=384_000).contains(&rate), "Unsupported audio sample rate.");
        ensure!(stride == encoding.width() * channels, "Invalid audio block alignment.");
        Ok(Self {
            encoding, matrix: matrix(channels, mask), stride,
            resampler: (rate != RATE).then(|| Resampler::new(rate)),
        })
    }

    pub fn convert(&mut self, packet: Option<&[u8]>, frames: usize, gain: f32, out: &mut Ring) {
        for n in 0..frames {
            let mut frame = [0.; 2];
            if let Some(bytes) = packet.and_then(|p| p.get(n * self.stride..(n + 1) * self.stride)) {
                let channels = bytes.chunks_exact(self.encoding.width());
                for (bytes, pair) in channels.zip(&self.matrix) {
                    let value = self.encoding.decode(bytes);
                    if value.is_finite() {
                        frame[0] += pair[0] * value;
                        frame[1] += pair[1] * value;
                    }
                }
            }
            if let Some(resampler) = &mut self.resampler {
                resampler.frame(frame, gain, out);
            } else {
                out.push([sample(frame[0] * gain), sample(frame[1] * gain)]);
            }
        }
    }
}
