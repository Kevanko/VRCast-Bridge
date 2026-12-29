//! The encoder writes one video or AAC access unit per PES. Keep complete units
//! across reads and across source changes: an arbitrary OS pipe read can end in
//! the middle of a 188-byte packet, an H.264 NAL, or a PES header.

use anyhow::{Result, bail, ensure};
use bytes::{Bytes, BytesMut};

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

pub(super) fn is_audio(unit: &[u8]) -> bool {
    unit.chunks_exact(SIZE).map(pid).find(|&id| id == AUDIO || id == VIDEO) == Some(AUDIO)
}

/// One AAC-LC access unit, excluding the ADTS header and optional CRC.
pub(super) fn adts(data: &[u8]) -> Result<(&[u8], &[u8])> {
    ensure!(data.len() >= 7 && data[0] == 0xff && data[1] & 0xf6 == 0xf0, "AAC ADTS");
    let header = if data[1] & 1 == 1 { 7 } else { 9 };
    let size = (usize::from(data[3] & 3) << 11) | (usize::from(data[4]) << 3) | usize::from(data[5] >> 5);
    ensure!(size > header && size <= data.len(), "AAC packet length");
    Ok((&data[header..size], &data[size..]))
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
    // Only validated IDRs carry decoder settings. Cloning a cached still
    // shares these small immutable headers as well as the video packets.
    pub config: Option<Bytes>,
    packets: Bytes,
}

impl Frame {
    /// Relabel only a complete audio PES already emitted by this mux. Its
    /// embedded timestamps now refer to the outgoing clock, not the input.
    pub fn emitted_audio(pts:i64, packets:Bytes)->Self {
        Self { pts,video:false,key:false,config:None,packets }
    }

    pub fn validate_key(&mut self) -> bool {
        if !self.key {return true;}
        let Some(picture)=elementary(&self.packets) else{return false;};
        let Some((sps,pps))=super::headers::parameter_sets(picture.as_ref()) else{return false;};
        let mut bytes=BytesMut::with_capacity(4+sps.len()+pps.len());
        bytes.extend_from_slice(&(sps.len() as u32).to_be_bytes());
        bytes.extend_from_slice(sps);
        bytes.extend_from_slice(pps);
        self.config=Some(bytes.freeze());
        true
    }

    pub fn recycle(self) -> BytesMut {
        self.packets.try_into_mut().unwrap_or_default()
    }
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
                pts, video: self.current_pid == VIDEO, key: self.key, config:None,
                // Give the mux exclusive ownership so it can rewrite the
                // continuity counters and PTS in place, without a PES copy.
                packets: std::mem::take(&mut self.unit).freeze(),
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

    pub fn read(&mut self, mut chunk: &[u8]) -> Result<Vec<Frame>> {
        // Most packets already occupy a complete range of the pipe buffer.
        // Only stage the partial tail and one extra sync packet when needed.
        let mut tail=std::mem::take(&mut self.input);
        let mut frames = Vec::new();
        while !tail.is_empty() && !chunk.is_empty() {
            let n=(2*SIZE-tail.len()).min(chunk.len());
            tail.extend_from_slice(&chunk[..n]);
            chunk=&chunk[n..];
            let used=self.scan(&tail,&mut frames)?;
            let remainder=tail.len()-used;
            tail.copy_within(used..,0);
            tail.truncate(remainder);
        }
        if !chunk.is_empty() {
            let used=self.scan(chunk,&mut frames)?;
            tail.extend_from_slice(&chunk[used..]);
        }
        self.input=tail;
        Ok(frames)
    }

    fn scan(&mut self, input:&[u8], frames:&mut Vec<Frame>) -> Result<usize> {
        let mut used=0;
        while input.len()-used >= SIZE {
            let data=&input[used..];
            // Resynchronise only on a complete boundary. Never count the byte
            // 0x47 in compressed picture data as a packet by itself.
            if data[0] != 0x47 {
                if data.len() < SIZE * 2 { break; }
                let skip = (1..data.len() - SIZE)
                    .find(|&i| data[i] == 0x47 && data[i + SIZE] == 0x47)
                    .unwrap_or(data.len() - SIZE);
                used+=skip;
                self.untimed += skip;
                ensure!(self.untimed < MAX_UNTIMED, "Нет синхронизации MPEG-TS.");
                continue;
            }
            let packet=&data[..SIZE];
            used+=SIZE;
            let id = pid(packet);
            ensure!(packet[1] & 0x80 == 0, "Повреждён пакет MPEG-TS.");
            if self.timestamp.is_none() {
                self.untimed += SIZE;
                ensure!(self.untimed <= MAX_UNTIMED, "Поток не содержит меток времени.");
            }
            if id == PAT {
                self.pat = Bytes::copy_from_slice(packet);
                continue;
            }
            if id == PMT {
                self.pmt = Bytes::copy_from_slice(packet);
                continue;
            }
            if id != VIDEO && id != AUDIO { continue; }
            let Some(payload_start) = payload(packet) else { continue; };
            if packet[1] & 0x40 != 0 {
                self.finish(frames)?;
                let Some(at) = pes(packet) else { bail!("Повреждён заголовок PES."); };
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
                let extra=self.remaining.saturating_sub(SIZE-payload_start).div_ceil(SIZE-4);
                self.unit.reserve((1+extra+2*usize::from(self.key))*SIZE);
                if self.key {
                    ensure!(!self.pat.is_empty() && !self.pmt.is_empty(), "Нет таблиц PAT/PMT.");
                    self.unit.extend_from_slice(&self.pat);
                    self.unit.extend_from_slice(&self.pmt);
                }
            }
            if self.timestamp.is_none() || self.current_pid != id { continue; }
            self.unit.extend_from_slice(packet);
            ensure!(self.unit.len() <= MAX_UNIT, "Кадр MPEG-TS превышает лимит.");
            if self.declared.is_some() {
                self.remaining = self.remaining.saturating_sub(SIZE - payload_start);
                if self.remaining == 0 { self.finish(frames)?; }
            }
        }
        Ok(used)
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

    pub fn next_source(&self, clock:i64, frame_ticks:i64, continuous_queue:bool) -> i64 {
        let next=self.next(frame_ticks);
        // A late but still flowing file is different from an outage. A
        // wall-clock jump between ready clips would puncture both tracks.
        if clock-next>TICKS/2 && !(continuous_queue && self.video.is_some()) {
            clock-frame_ticks
        } else { next }
    }

    /// Keep a paused AAC decoder fed while the first frozen IDR is being
    /// extracted. Never advance the sound enough to move the next picture.
    pub fn pause_silence(&self) -> Option<i64> {
        let next=self.audio?+AUDIO_TICKS;
        (next + AUDIO_TICKS <= self.video? + TICKS/10).then_some(next)
    }

    /// Return the slot on the continuous 1024-sample grid nearest to a new
    /// encoder's timestamp. A previous frame can already own this slot when
    /// a source changes, in which case writing it twice would delay the audio.
    pub fn audio_slot(&self, desired: i64) -> Option<i64> {
        let Some(last) = self.audio else { return Some(desired); };
        let slots = (desired - last + AUDIO_TICKS / 2).div_euclid(AUDIO_TICKS);
        (slots > 0).then_some(last + slots * AUDIO_TICKS)
    }

    /// Return the last poster PTS and number of pictures that must
    /// accompany this silence. At 60 Hz one rounded 1024-sample AAC slot
    /// can be the nearest slot for TWO consecutive 800-sample frames.
    pub fn silence_bundle(&self, desired:i64, period:i64) -> Option<(i64, usize)> {
        let last = self.video?;
        let slot = self.audio_slot(desired)?;
        // A tie rounds forward in audio_slot. All pictures strictly before
        // that edge also precede the next silent unit on the source clock.
        let count = (slot + AUDIO_TICKS / 2 - 1 - last).div_euclid(period);
        (count > 0).then(|| (last + count * period, count as usize))
    }

    /// Only drain real, consecutive audio that belongs to the last picture
    /// of an unchanged capture. At 48 kHz, a 30 fps picture covers 1600
    /// samples (up to two AAC starts), a 60 fps picture covers only 800.
    pub fn capture_packet_limit(frame_ticks: i64) -> u8 {
        if frame_ticks > AUDIO_TICKS { 2 } else { 1 }
    }

    /// Strictly pre-cut slots only. Long gaps are outages, never a request to drain.
    pub fn outgoing_audio_slots(&self, target:i64, limit:u8) -> Option<std::ops::Range<i64>> {
        let next = self.audio? + AUDIO_TICKS;
        let end = self.audio_slot(target)?;
        (end > next && end-next <= i64::from(limit)*AUDIO_TICKS).then_some(next..end)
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
    elementary_into(data,BytesMut::new())
}

pub(super) fn elementary_into(data:&[u8],mut buffer:BytesMut) -> Option<Frame> {
    buffer.clear();
    buffer.reserve(data.len());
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
    Some(Frame { video, key, pts, config:None, packets: buffer.freeze() })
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
    fn a_late_queue_boundary_does_not_skip_the_next_picture_or_aac_unit() {
        for period in [1500,3000] {
            let end=12*TICKS;
            let mux=Mux{video:Some(end-period),audio:Some(562*AUDIO_TICKS),..Mux::default()};
            for delay_ms in [0,250,501,749,963,6411] {
                let clock=end+delay_ms*TICKS/1000;
                let next=mux.next_source(clock,period,true);
                assert_eq!(next,end);
                assert_eq!(mux.audio_slot(next),Some(563*AUDIO_TICKS));
                assert_eq!(mux.next_source(clock,period,false),if delay_ms>500{clock-period}else{end});
            }
        }
    }

    #[test]
    fn a_60fps_capture_cut_only_takes_one_new_unit_on_the_old_aac_grid() {
        let mut mux = Mux::default();
        assert_eq!(Mux::capture_packet_limit(TICKS/60),1);
        assert_eq!(mux.outgoing_audio_slots(789000,1),None);
        for (last, target, queued) in [(739200,742500,740520),(785280,789000,788100),(737280,741000,738600)] {
            mux.audio=Some(last);
            let slot=mux.outgoing_audio_slots(target,1).unwrap().start;
            assert_eq!(slot,last+AUDIO_TICKS);
            assert_eq!(mux.audio_slot(queued),Some(slot));
            assert_eq!(mux.outgoing_audio_slots(target-AUDIO_TICKS,1),None);
            assert_eq!(mux.outgoing_audio_slots(target+AUDIO_TICKS,1),None);
            mux.audio=Some(slot);
            assert_eq!(mux.outgoing_audio_slots(target,1),None);
            assert_eq!(mux.audio_slot(queued),None);
            assert_eq!(mux.audio_slot(target),Some(slot+AUDIO_TICKS));
        }
    }

    #[test]
    fn manual_cuts_allow_two_packets_but_never_fill_a_long_outage() {
        let mux=Mux{audio:Some(3886080),video:Some(3888000),..Mux::default()};
        let cut=mux.next_source(3888100,3000,false);
        assert_eq!(cut,3891000);
        assert_eq!(mux.outgoing_audio_slots(cut,1),None);
        assert_eq!(mux.outgoing_audio_slots(cut,2),Some(3888000..3891840));
        assert_eq!(mux.outgoing_audio_slots(cut+AUDIO_TICKS,2),None);
    }

    #[test]
    fn recovering_a_30fps_window_drains_both_aac_units_before_the_new_idr() {
        // WGC 60 Hz -> 30 fps, third frame-pool closure. These are output
        // ticks including the old producer's offset. The first audio unit
        // was in the scheduler, the next one was still in the old pipe.
        let period = TICKS/30;
        let mut mux = Mux { video:Some(1_035_000), audio:Some(1_032_960), ..Mux::default() };
        let cut = mux.next_source(1_035_119,period,false);
        assert_eq!(cut,1_038_000);
        let limit = Mux::capture_packet_limit(period);
        let slots = mux.outgoing_audio_slots(cut,limit).expect("two pre-cut packets");
        assert_eq!(slots,1_034_880..1_038_720);
        assert_eq!(mux.outgoing_audio_slots(cut+AUDIO_TICKS,limit),None);
        for (i,due) in [1_035_360,1_037_280].into_iter().enumerate() {
            let slot = mux.audio_slot(due).unwrap();
            assert_eq!(slot,slots.start+i as i64*AUDIO_TICKS);
            assert!(slot<cut);
            let _ = mux.emit(Frame::emitted_audio(due, Bytes::new()),slot);
            assert_eq!(mux.audio_slot(due),None);
        }
        assert_eq!(mux.next(period),cut);
        assert_eq!(mux.outgoing_audio_slots(cut,limit),None);
        assert_eq!(mux.audio_slot(cut),Some(slots.end));
        assert_eq!(slots.end-mux.audio.unwrap(),AUDIO_TICKS);
    }

    #[test]
    fn pending_pause_silence_never_pushes_video_or_duplicates_audio() {
        for period in [1500_i64,3000] {
            for offset in (-3*AUDIO_TICKS..=3*AUDIO_TICKS).step_by(30) {
                let mut mux=Mux::default();
                mux.video=Some(TICKS);
                mux.audio=Some(TICKS+offset);
                let target=mux.next(period);
                let mut sent=0;
                while let Some(time)=mux.pause_silence() {
                    assert_eq!(mux.audio.unwrap()+AUDIO_TICKS,time);
                    mux.audio=Some(time);
                    assert_eq!(mux.next(period),target);
                    sent+=1;
                    assert!(sent<=8);
                }
                assert_eq!(sent>0,offset+2*AUDIO_TICKS<=TICKS/10);
                let last=mux.audio.unwrap();
                let next=(0..12).find_map(|i|mux.audio_slot(target+i*AUDIO_TICKS)).unwrap();
                assert_eq!(next,last+AUDIO_TICKS);
            }
        }
    }

    #[test]
    fn standby_keeps_the_first_audible_slot_at_all_30_and_60_hz_cut_phases() {
        for period in [TICKS/30,TICKS/60] {
            for phase in 0..AUDIO_TICKS {
                let cut = 2*TICKS;
                let candidate = cut-phase;
                let mut mux = Mux { video:Some(cut-period), audio:Some(candidate-AUDIO_TICKS),
                    ..Mux::default() };
                let due=mux.silence_bundle(candidate,period);
                if due.is_none() {
                    mux.audio=Some(candidate);
                }else{
                    assert_eq!(due,Some((cut,1)));
                    // Continuing the poster can still emit both units in
                    // the same batch, without changing either timestamp.
                    assert_eq!(mux.audio_slot(candidate),Some(candidate));
                }
                assert_eq!(mux.next(period),cut);
                let first=mux.audio_slot(cut).expect("silence swallowed the first live AAC unit");
                assert_eq!(first,mux.audio.unwrap()+AUDIO_TICKS);
                assert!(first.abs_diff(cut)<=AUDIO_TICKS as u64/2);
            }
        }
    }

    #[test]
    fn a_rounded_silent_unit_can_cover_two_distinct_live_cut_points() {
        let mux = Mux { video: Some(12_000), audio: Some(12_480), ..Mux::default() };
        assert_eq!(mux.audio_slot(13_440), Some(14_400));
        assert_eq!(mux.audio_slot(13_500), Some(14_400));
        assert_eq!(mux.audio_slot(15_000), Some(14_400));
        assert_eq!(mux.silence_bundle(13_440, 1500), Some((15_000, 2)));
        assert_eq!(mux.silence_bundle(13_440, 3000), Some((15_000, 1)));
        assert_eq!(mux.audio_slot(16_500), Some(16_320));
    }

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
            assert!(frames.iter().all(|f|f.packets.is_unique()));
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
    fn unaligned_sync_and_fragmented_payloads_leave_only_a_bounded_tail() {
        let mut raw=vec![0x11;255];
        raw.extend(packet(PAT,0,false));
        raw.extend(packet(PMT,0,false));
        raw.extend(packet(VIDEO,30,true));
        for split in [1,37,187,190,374,375,376,380,1000] {
            let mut parser=Parser::default();
            let mut frames=Vec::new();
            for block in raw.chunks(split) {
                frames.extend(parser.read(block).unwrap());
                assert!(parser.input.len()<2*SIZE);
            }
            frames.extend(parser.end().unwrap());
            assert_eq!(frames.len(),1);
            let frame=frames.pop().unwrap();
            let ptr=frame.packets.as_ptr();
            let data=Mux::default().emit(frame,900);
            assert_eq!(ptr,data.as_ptr());
            assert_eq!(elementary(&data).unwrap().pts,900);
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
