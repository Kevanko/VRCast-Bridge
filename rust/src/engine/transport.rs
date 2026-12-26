//! The encoder writes one video or AAC access unit per PES. Keep complete units
//! across reads and across source changes: an arbitrary OS pipe read can end in
//! the middle of a 188-byte packet, an H.264 NAL, or a PES header.

use anyhow::{Result, bail, ensure};
use bytes::{Buf, Bytes, BytesMut};

pub(super) const TICKS: i64 = 90_000;
pub(super) const AUDIO_TICKS: i64 = 1024 * TICKS / 48_000;
const WRAP: i64 = 1 << 33;
const SIZE: usize = 188;
const MAX_UNIT: usize = 4 * 1024 * 1024;
const MAX_UNTIMED: usize = 512 * 1024;
const VIDEO: u16 = 256;
const AUDIO: u16 = 257;
const PAT: u16 = 0;
const PMT: u16 = 4096;

pub(super) fn unwrap(ticks: i64, reference: i64) -> i64 {
    reference + (ticks - reference + WRAP / 2).rem_euclid(WRAP) - WRAP / 2
}

fn pid(packet: &[u8]) -> u16 {
    u16::from_be_bytes([packet[1] & 31, packet[2]])
}

fn pts(p: &[u8]) -> i64 {
    (i64::from(p[0] & 14) << 29)
        | (i64::from(p[1]) << 22)
        | (i64::from(p[2] & 254) << 14)
        | (i64::from(p[3]) << 7)
        | i64::from(p[4] >> 1)
}

fn set_pts(p: &mut [u8], ticks: i64) {
    let v = ticks.rem_euclid(WRAP);
    p[0] = (p[0] & 0xf0) | (((v >> 30) as u8 & 7) << 1) | 1;
    p[1] = (v >> 22) as u8;
    p[2] = ((v >> 14) as u8 & 254) | 1;
    p[3] = (v >> 7) as u8;
    p[4] = ((v as u8) << 1) | 1;
}

fn shift_pcr(p: &mut [u8], delta: i64) {
    let base = i64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]])) * 2 + i64::from(p[4] >> 7);
    let shifted = (base + delta).rem_euclid(WRAP);
    p[..4].copy_from_slice(&((shifted >> 1) as u32).to_be_bytes());
    p[4] = (p[4] & 0x7f) | ((shifted as u8) << 7);
}

fn payload(packet: &[u8]) -> Option<usize> {
    if packet[3] & 0x10 == 0 { return None; }
    let at = if packet[3] & 0x20 != 0 { 5 + packet[4] as usize } else { 4 };
    (at < SIZE).then_some(at)
}

fn pes(packet: &[u8]) -> Option<usize> {
    let at = payload(packet)?;
    if packet[1] & 0x40 == 0 || at + 14 > SIZE
        || packet[at..at + 3] != [0, 0, 1]
        || packet[at + 7] & 0x80 == 0
        || at + 9 + packet[at + 8] as usize > SIZE
        || packet[at + 8] < if packet[at + 7] & 0x40 != 0 { 10 } else { 5 }
    {
        return None;
    }
    Some(at)
}

#[derive(Clone, Debug)]
pub(super) struct Frame {
    pub pts: i64,
    pub video: bool,
    pub key: bool,
    packets: Bytes,
}

#[derive(Default)]
pub(super) struct Parser {
    input: BytesMut,
    pat: Bytes,
    pmt: Bytes,
    unit: BytesMut,
    declared: Option<usize>,
    remaining: usize,
    timestamp: Option<i64>,
    current_pid: u16,
    key: bool,
    reference: Option<i64>,
    untimed: usize,
}

impl Parser {
    fn finish(&mut self, out: &mut Vec<Frame>) -> Result<()> {
        if let Some(pts) = self.timestamp.take() {
            ensure!(self.declared.is_none() || self.remaining == 0, "Оборванный пакет MPEG-TS.");
            out.push(Frame {
                pts, video: self.current_pid == VIDEO, key: self.key,
                packets: self.unit.split().freeze(),
            });
        }
        Ok(())
    }

    pub fn end(&mut self) -> Result<Vec<Frame>> {
        ensure!(self.input.is_empty(), "Неполный пакет MPEG-TS.");
        let mut frames = Vec::new();
        self.finish(&mut frames)?;
        Ok(frames)
    }

    pub fn read(&mut self, chunk: &[u8]) -> Result<Vec<Frame>> {
        self.input.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while self.input.len() >= SIZE {
            // Resynchronise only on a complete boundary. Never count the byte
            // 0x47 in compressed picture data as a packet by itself.
            if self.input[0] != 0x47 {
                if self.input.len() < SIZE * 2 { break; }
                let skip = (1..self.input.len() - SIZE)
                    .find(|&i| self.input[i] == 0x47 && self.input[i + SIZE] == 0x47)
                    .unwrap_or(self.input.len() - SIZE);
                self.input.advance(skip);
                self.untimed += skip;
                ensure!(self.untimed < MAX_UNTIMED, "Нет синхронизации MPEG-TS.");
                continue;
            }
            let packet = self.input.split_to(SIZE);
            let id = pid(&packet);
            ensure!(packet[1] & 0x80 == 0, "Повреждён пакет MPEG-TS.");
            if self.timestamp.is_none() {
                self.untimed += SIZE;
                ensure!(self.untimed <= MAX_UNTIMED, "Поток не содержит меток времени.");
            }
            if id == PAT {
                self.pat = Bytes::copy_from_slice(&packet);
                continue;
            }
            if id == PMT {
                self.pmt = Bytes::copy_from_slice(&packet);
                continue;
            }
            if id != VIDEO && id != AUDIO { continue; }
            let Some(payload_start) = payload(&packet) else { continue; };
            if packet[1] & 0x40 != 0 {
                self.finish(&mut frames)?;
                let Some(at) = pes(&packet) else { bail!("Повреждён заголовок PES."); };
                let first = pts(&packet[at + 9..]);
                let time = self.reference.map_or(first, |last| unwrap(first, last));
                self.timestamp = Some(time);
                self.reference = Some(time);
                self.current_pid = id;
                self.key = id == VIDEO && packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x40 != 0;
                let len = u16::from_be_bytes([packet[at + 4], packet[at + 5]]) as usize;
                self.declared = (len > 0).then_some(len + 6);
                self.remaining = self.declared.unwrap_or_default();
                self.untimed = 0;
                if self.key {
                    ensure!(!self.pat.is_empty() && !self.pmt.is_empty(), "Нет таблиц PAT/PMT.");
                    self.unit.extend_from_slice(&self.pat);
                    self.unit.extend_from_slice(&self.pmt);
                }
            }
            if self.timestamp.is_none() || self.current_pid != id { continue; }
            self.unit.extend_from_slice(&packet);
            ensure!(self.unit.len() <= MAX_UNIT, "Кадр MPEG-TS превышает лимит.");
            if self.declared.is_some() {
                self.remaining = self.remaining.saturating_sub(SIZE - payload_start);
                if self.remaining == 0 { self.finish(&mut frames)?; }
            }
        }
        Ok(frames)
    }
}

/// One sequence of counters per output, not per producer. Commit the counters
/// only when emitting packets; prefetch and cancelled sources never consume one.
pub(super) struct Mux {
    continuity: [u8; 8192],
    pub video: Option<i64>,
    pub audio: Option<i64>,
}

impl Default for Mux {
    fn default() -> Self {
        Self { continuity: [15; 8192], video: None, audio: None }
    }
}

impl Mux {
    pub fn next(&self, frame_ticks: i64) -> i64 {
        // A 12 second 48 kHz clip contains 562.5 AAC packets. Advancing
        // both tracks to the end of the last padded packet adds a variable
        // gap to every video cut. Keep the two cadence grids independent.
        let sound = self.audio.map_or(0, |a| a + AUDIO_TICKS);
        self.video.map_or(sound, |v| (v + frame_ticks).max(sound - TICKS / 10))
    }

    /// Return the slot on the continuous 1024-sample grid nearest to a new
    /// encoder's timestamp. A previous frame can already own this slot when
    /// a source changes, in which case writing it twice would delay the audio.
    pub fn audio_slot(&self, desired: i64) -> Option<i64> {
        let Some(last) = self.audio else { return Some(desired); };
        let slots = (desired - last + AUDIO_TICKS / 2).div_euclid(AUDIO_TICKS);
        (slots > 0).then_some(last + slots * AUDIO_TICKS)
    }

    pub fn emit(&mut self, frame: Frame, time: i64) -> Bytes {
        let delta = time - frame.pts;
        if frame.video { self.video = Some(time); } else { self.audio = Some(time); }
        let mut bytes = frame.packets.try_into_mut().unwrap_or_else(|b| BytesMut::from(&b[..]));
        for packet in bytes.chunks_exact_mut(SIZE) {
            let counter = &mut self.continuity[usize::from(pid(packet))];
            if packet[3] & 0x10 != 0 { *counter = (*counter + 1) & 15; }
            packet[3] = (packet[3] & 0xf0) | *counter;
            if packet[3] & 0x20 != 0 && (7..=183).contains(&packet[4]) && packet[5] & 0x10 != 0 {
                shift_pcr(&mut packet[6..11], delta);
            }
            if let Some(at) = pes(packet) {
                let pts = pts(&packet[at + 9..]);
                set_pts(&mut packet[at + 9..], pts + delta);
                if packet[at + 7] & 0x40 != 0 {
                    let dts = self::pts(&packet[at + 14..]);
                    set_pts(&mut packet[at + 14..], dts + delta);
                }
            }
        }
        bytes.freeze()
    }
}

/// Extract the elementary unit for the RTSP publisher without re-encoding AAC.
/// 'data' contains exactly one complete PES with optional leading program tables.
pub(super) fn elementary(data: &[u8]) -> Option<Frame> {
    let mut buffer = BytesMut::with_capacity(data.len());
    let mut header = None;
    for packet in data.chunks_exact(SIZE) {
        let id = pid(packet);
        if id != VIDEO && id != AUDIO { continue; }
        let mut at = payload(packet)?;
        if let Some(p) = pes(packet) {
            let key = id == VIDEO && packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x40 != 0;
            header = Some((id == VIDEO, key, pts(&packet[p + 9..])));
            at = p + 9 + packet[p + 8] as usize;
        }
        if header.is_some() { buffer.extend_from_slice(&packet[at..]); }
    }
    let (video, key, pts) = header?;
    Some(Frame { video, key, pts, packets: buffer.freeze() })
}

impl AsRef<[u8]> for Frame {
    fn as_ref(&self) -> &[u8] {
        &self.packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_aac_tails_never_shift_the_next_video_frame() {
        for period in [1500_i64, 3000] {
            let mut mux = Mux::default();
            let mut expected = 0;
            for cut in 0..1024_i64 {
                let target = mux.next(period);
                assert_eq!(target, expected);
                let duration = (7 + cut % 43) * period;
                let mut relative = 0;
                while relative < duration {
                    if let Some(slot) = mux.audio_slot(target + relative) {
                        assert!((slot - target - relative).abs() <= AUDIO_TICKS / 2);
                        if let Some(previous) = mux.audio {
                            assert_eq!(slot - previous, AUDIO_TICKS);
                        }
                        mux.audio = Some(slot);
                    }
                    relative += AUDIO_TICKS;
                }
                expected += duration;
                mux.video = Some(expected - period);
            }
        }
    }

    fn packet(id: u16, time: i64, key: bool) -> [u8; SIZE] {
        let mut bytes = [0xff; SIZE];
        bytes[..6].copy_from_slice(&[0x47, 0x40 | (id >> 8) as u8, id as u8, 0x30, 7, if key { 0x50 } else { 0x10 }]);
        bytes[6..11].fill(0);
        shift_pcr(&mut bytes[6..11], time);
        bytes[12..21].copy_from_slice(&[0, 0, 1, 0xe0, 0, 170, 0x80, 0xc0, 10]);
        set_pts(&mut bytes[21..], time);
        set_pts(&mut bytes[26..], time - 40);
        bytes
    }

    #[test]
    fn exact_wrap_roundtrip_for_all_timestamp_fields() {
        for value in [-WRAP - 1, -6, 0, 1, 63, 128, 16452, WRAP - 1, WRAP + 19] {
            let mut field = [0x2f; 5];
            set_pts(&mut field, value);
            assert_eq!(field[0] & 0xf0, 0x20);
            assert_eq!(unwrap(pts(&field), value), value);
            let mut pcr = [0, 0, 0, 0, 0x7f];
            shift_pcr(&mut pcr, value);
            shift_pcr(&mut pcr, -value);
            assert_eq!(pcr, [0, 0, 0, 0, 0x7f]);
        }
    }

    #[test]
    fn arbitrary_pipe_splits_cannot_affect_the_wire() {
        let raw = [packet(PAT, 0, false), packet(PMT, 0, false), packet(VIDEO, WRAP - 100, true),
            packet(AUDIO, 220, false), packet(VIDEO, 2900, false)].concat();
        for split in [1, 5, 187, 188, 189, 1024] {
            let mut parser = Parser::default();
            let mut frames = Vec::new();
            for chunk in raw.chunks(split) { frames.extend(parser.read(chunk).unwrap()); }
            frames.extend(parser.end().unwrap());
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[1].pts, WRAP + 220);
            assert_eq!(frames[2].pts, WRAP + 2900);
            let mut mux = Mux::default();
            for offset in [0, 3_000, 6_000] {
                let key = mux.emit(frames[0].clone(), offset);
                assert_eq!(key[2 * SIZE + 3] & 15, (offset / 3_000) as u8);
                assert_eq!(pts(&key[2 * SIZE + 21..]), offset);
                assert_eq!(unwrap(pts(&key[2 * SIZE + 26..]), offset), offset - 40);
                let access = elementary(&key).unwrap();
                assert!(access.key && access.video);
                assert_eq!(access.as_ref().len(), SIZE - 31);
            }
        }
    }

    #[test]
    fn broken_headers_and_missing_timestamps_are_bounded() {
        let mut bad = packet(AUDIO, 0, false);
        bad[4] = 170;
        assert!(Parser::default().read(&bad).is_err());
        let mut bad = packet(AUDIO, 0, false);
        bad[4] = 255;
        assert!(Parser::default().read(&bad).unwrap().is_empty());
        let tables = packet(PAT, 0, false).repeat(MAX_UNTIMED / SIZE + 1);
        assert!(Parser::default().read(&tables).is_err());
    }
}
