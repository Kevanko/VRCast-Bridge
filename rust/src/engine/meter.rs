//! Optional music-reactive wallpaper. Read the actual mixed viewer audio, never
//! reopen a device or run a second FFmpeg. Dropping this future detaches the
//! transport receiver and releases the AAC decoder along with its buffers.
use super::{Engine,transport};
use symphonia_codec_aac::AacDecoder;
use symphonia_core::{
    audio::{AudioBufferRef,Channels,Signal},
    codecs::{CODEC_TYPE_AAC,CodecParameters,Decoder,DecoderOptions},
    formats::Packet,
};
use tokio::sync::{broadcast::error::RecvError,watch};

#[derive(Default)]
struct Envelope {
    sum: f32,
    samples: u32,
    power: f32,
    blocks: u32,
}

impl Envelope {
    fn push(&mut self, left: &[f32], right: &[f32]) -> Option<u8> {
        // The reference analyses 200 mono samples at 4 kHz. Average each
        // group of 12 across packet boundaries, then measure the 50 ms RMS.
        let mut latest = None;
        for (&l,&r) in left.iter().zip(right) {
            self.sum += l + r;
            self.samples += 1;
            if self.samples < 12 { continue; }
            let sample = self.sum / 24.;
            self.power += sample * sample;
            self.samples = 0;
            self.sum = 0.;
            self.blocks += 1;
            if self.blocks == 200 {
                let db = 10. * (self.power / 200.).max(1e-12).log10();
                latest = Some((((db + 48.) / 36.).clamp(0.,1.) * 100.).round() as u8);
                self.blocks = 0;
                self.power = 0.;
            }
        }
        latest
    }
}

impl Engine {
    pub async fn monitor_energy(&self, out: &watch::Sender<u8>) {
        // Only our muxer's fixed AAC-LC stereo, 48 kHz output reaches this point.
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_AAC)
            .with_sample_rate(48_000)
            .with_channels(Channels::FRONT_LEFT | Channels::FRONT_RIGHT);
        let Ok(mut decoder) = AacDecoder::try_new(&params, &DecoderOptions::default()) else { return; };
        let mut transport = self.subscribe_transport();
        let mut envelope = Envelope::default();
        loop {
            let bytes = match transport.recv().await {
                Ok(data) => data,
                Err(RecvError::Lagged(_)) => {
                    // A cosmetic consumer must never slow down the publisher
                    // or animate to old audio after a busy period.
                    transport = transport.resubscribe();
                    decoder.reset();
                    envelope = Envelope::default();
                    out.send_replace(0);
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            if !transport::is_audio(&bytes) { continue; }
            let Some(frame) = transport::elementary(&bytes) else { continue; };
            let mut data = frame.as_ref();
            while !data.is_empty() {
                let Ok((unit,rest)) = transport::adts(data) else { break; };
                data = rest;
                let packet = Packet::new_from_slice(0,0,1024,unit);
                let Ok(AudioBufferRef::F32(pcm)) = decoder.decode(&packet) else {
                    envelope = Envelope::default();
                    out.send_replace(0);
                    continue;
                };
                if pcm.spec().channels.count() == 2
                    && let Some(level) = envelope.push(pcm.chan(0),pcm.chan(1)) {
                    out.send_if_modified(|old| {
                        if *old == level { return false; }
                        *old = level;
                        true
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn energy_keeps_a_partial_window_and_downmixes_before_measuring() {
        let mut envelope = Envelope::default();
        let quiet = [0.031_622_78;2400]; // -30 dB, halfway through the reference range
        for part in quiet[..2399].chunks(1024) {
            assert_eq!(envelope.push(part,part),None);
        }
        assert_eq!(envelope.push(&quiet[..1],&quiet[..1]),Some(50));
        assert_eq!(envelope.push(&quiet,&quiet.map(|x| -x)),Some(0));
        assert_eq!(envelope.push(&[0.8;2400],&[0.8;2400]),Some(100));
        assert_eq!(envelope.push(&[0.;2400],&[0.;2400]),Some(0));
    }
}
