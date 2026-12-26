//! Optional local listening. The device is constructed, driven and destroyed
//! on one thread. The RT thread never waits for the decoder or allocates.
use std::{
    sync::{
        Arc, mpsc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use cpal::{
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use tokio::{io::{AsyncRead, AsyncReadExt}, sync::oneshot, time::timeout};

// A single decoder publishes a whole batch at once. The device callback
// must not discard an otherwise playable buffer just because the next
// batch is being converted. One atomic word contains a complete stereo
// pair, so even an overrun cannot mix channels from different frames.
struct Queue {
    samples: Box<[AtomicU64]>,
    capacity: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    failed: AtomicBool,
}

impl Queue {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            samples:(0..capacity.next_power_of_two()).map(|_|AtomicU64::new(0)).collect(),
            capacity, head:AtomicUsize::new(0), tail:AtomicUsize::new(0),
            failed:AtomicBool::new(false),
        }
    }

    fn slot(&self, pos:usize)->&AtomicU64{
        &self.samples[pos & (self.samples.len()-1)]
    }

    fn push(&self, bytes: &[u8]) {
        let pair_count=bytes.len()/8;
        let count=pair_count.min(self.capacity);
        if count==0{return;}
        let tail=self.tail.load(Ordering::Relaxed);
        let end=tail.wrapping_add(count);
        // Only a backlog over 200 ms may discard old samples. Invalidate
        // the old head before reusing its slots, racing the reader safely.
        let _=self.head.fetch_update(Ordering::AcqRel,Ordering::Acquire,|head|{
            (end.wrapping_sub(head)>self.capacity).then(||end.wrapping_sub(self.capacity))
        });
        let sample = |s: &[u8]| {
            let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
            if v.is_finite() { v.clamp(-1.,1.) * 0.8 } else { 0. }
        };
        for (i,pair) in bytes.chunks_exact(8).skip(pair_count-count).enumerate(){
            let bits=u64::from(sample(pair).to_bits()) | (u64::from(sample(&pair[4..]).to_bits())<<32);
            self.slot(tail.wrapping_add(i)).store(bits,Ordering::Release);
        }
        self.tail.store(end,Ordering::Release);
    }

    fn render<T: SizedSample + FromSample<f32>>(&self, out: &mut [T], channels: usize) {
        for _ in 0..2{
            let head=self.head.load(Ordering::Acquire);
            let available=self.tail.load(Ordering::Acquire).wrapping_sub(head);
            if available==0{break;}
            if available>self.capacity{continue;}
            let count=available.min(out.len()/channels);
            let used=count*channels;
            for (i,frame) in out[..used].chunks_exact_mut(channels).enumerate(){
                let bits=self.slot(head.wrapping_add(i)).load(Ordering::Acquire);
                let left=f32::from_bits(bits as u32);
                let right=f32::from_bits((bits>>32) as u32);
                if channels == 1 {
                    frame[0] = T::from_sample((left + right) * 0.5);
                } else {
                    frame[0] = T::from_sample(left);
                    frame[1] = T::from_sample(right);
                    frame[2..].fill(T::from_sample(0.));
                }
            }
            if self.head.compare_exchange(head,head.wrapping_add(count),Ordering::AcqRel,Ordering::Acquire).is_ok(){
                out[used..].fill(T::from_sample(0.));
                return;
            }
        }
        out.fill(T::from_sample(0.));
    }
}

fn stream<T: SizedSample + FromSample<f32>>(
    device: &Device, config: &StreamConfig, pcm: Arc<Queue>,
) -> Result<Stream> {
    let channels = config.channels as usize;
    let errors = pcm.clone();
    Ok(device.build_output_stream(
        config,
        move |frames: &mut [T], _| pcm.render(frames, channels),
        move |_| errors.failed.store(true, Ordering::Relaxed),
        None,
    )?)
}

fn output() -> Result<(Stream, Arc<Queue>, u32)> {
    let device = cpal::default_host().default_output_device().context("Нет устройства вывода.")?;
    let format = device.default_output_config()?;
    let config = format.config();
    ensure!(config.channels > 0 && (8000..=384000).contains(&config.sample_rate.0));
    let rate = config.sample_rate.0;
    let pcm=Arc::new(Queue::new(rate as usize/5));
    let samples=pcm.clone();
    let stream = match format.sample_format() {
        SampleFormat::F32 => stream::<f32>(&device, &config, pcm)?,
        SampleFormat::I16 => stream::<i16>(&device, &config, pcm)?,
        SampleFormat::U16 => stream::<u16>(&device, &config, pcm)?,
        SampleFormat::I32 => stream::<i32>(&device, &config, pcm)?,
        _ => bail!("Недоступен формат звукового устройства."),
    };
    stream.play()?;
    Ok((stream, samples, rate))
}

pub(super) struct Speaker {
    _stop: mpsc::Sender<()>,
    pcm: Arc<Queue>,
    pub rate: u32,
}

impl Speaker {
    #[cfg(test)]
    pub fn simulated() -> Self {
        let (stop, _) = mpsc::channel();
        Self { _stop:stop, pcm:Arc::new(Queue::new(9600)), rate:48000 }
    }

    #[cfg(test)]
    pub fn peak(&self) -> f32 {
        let mut samples=vec![0_f32;self.pcm.capacity*2];
        self.pcm.render(&mut samples,2);
        samples.into_iter().map(f32::abs).fold(0., f32::max)
    }

    pub async fn open() -> Result<Self> {
        let (stop, closed) = mpsc::channel();
        let (ready, rate) = oneshot::channel();
        thread::Builder::new().name("vrcast-monitor".into()).spawn(move || {
            if let Ok((stream, pcm, rate)) = output() {
                if ready.send((pcm,rate)).is_ok() { let _ = closed.recv(); }
                drop(stream);
            }
        })?;
        let (pcm,rate) = timeout(Duration::from_secs(2), rate).await??;
        Ok(Self { _stop: stop, pcm, rate })
    }

    pub async fn receive(&self, mut pipe: impl AsyncRead + Unpin) -> Result<()> {
        // Reads may stop in the middle of a float or stereo pair.
        let mut data = [0; 8192];
        let mut pending = 0;
        loop {
            let n = pipe.read(&mut data[pending..]).await?;
            if n == 0 { break; }
            ensure!(!self.pcm.failed.load(Ordering::Relaxed), "Потеряно устройство вывода.");
            pending += n;
            let used = pending / 8 * 8;
            self.pcm.push(&data[..used]);
            data.copy_within(used..pending, 0);
            pending -= used;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(n:usize)->[u8;8]{
        let value=n as f32/131072.;
        let mut bytes=[0;8];
        bytes[..4].copy_from_slice(&value.to_le_bytes());
        bytes[4..].copy_from_slice(&(-value).to_le_bytes());
        bytes
    }

    #[test]
    fn wrapped_indices_preserve_order_and_replace_only_the_oldest_audio(){
        let pcm=Queue::new(5);
        pcm.tail.store(usize::MAX-2,Ordering::Relaxed);
        pcm.head.store(usize::MAX-2,Ordering::Relaxed);
        pcm.push(&(1..=4).flat_map(marker).collect::<Vec<_>>());
        let mut one=[0_f32;2];
        pcm.render(&mut one,2);
        assert_eq!(one[0],0.8/131072.);
        pcm.push(&(5..=8).flat_map(marker).collect::<Vec<_>>());
        let mut out=[0_f32;12];
        pcm.render(&mut out,2);
        for (i,pair) in out[..10].chunks_exact(2).enumerate(){
            let marker=(i+4) as f32/131072.*0.8;
            assert_eq!(pair,[marker,-marker]);
        }
        assert_eq!(&out[10..],&[0.,0.]);
    }

    #[test]
    fn simultaneous_device_and_decoder_never_mix_stereo_pairs(){
        let pcm=Queue::new(997);
        let ended=AtomicBool::new(false);
        thread::scope(|s|{
            s.spawn(||{
                for block in 0..1000{
                    let start=block*113+1;
                    pcm.push(&(start..start+113).flat_map(marker).collect::<Vec<_>>());
                }
                ended.store(true,Ordering::Release);
            });
            let mut last=0_f32;
            let mut data=[0_f32;256];
            loop{
                let final_batch=ended.load(Ordering::Acquire);
                pcm.render(&mut data,2);
                for pair in data.chunks_exact(2){
                    assert_eq!(pair[0],-pair[1]);
                    if pair[0]!=0.{
                        assert!(pair[0]>last);
                        last=pair[0];
                    }
                }
                if final_batch && data[0]==0.{break;}
                thread::yield_now();
            }
            assert_eq!(last,113000./131072.*0.8);
        });
    }

    #[test]
    fn output_is_bounded_and_underflow_is_silent() {
        let pcm = Queue::new(2);
        let pairs = [0.1_f32, 0.2, 0.5, -0.5, 1., f32::NAN];
        pcm.push(&pairs.into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>());
        let mut out = [1_f32; 12];
        pcm.render(&mut out, 4);
        assert_eq!(out, [0.4,-0.4,0.,0.,0.8,0.,0.,0.,0.,0.,0.,0.]);
        pcm.render(&mut out, 1);
        assert_eq!(out,[0.;12]);
    }

    #[tokio::test]
    async fn split_pcm_pipe_keeps_exact_channel_alignment() {
        use tokio::io::AsyncWriteExt;
        let speaker = Speaker::simulated();
        let (mut output, input) = tokio::io::duplex(3);
        let send = async move {
            for sample in [0.5_f32, 0.25, 0.25, -0.25] {
                output.write_all(&sample.to_le_bytes()).await.unwrap();
            }
        };
        let (_, result) = tokio::join!(send, speaker.receive(input));
        result.unwrap();
        let mut mono = [0_f32; 3];
        speaker.pcm.render(&mut mono, 1);
        assert_eq!(mono,[0.3,0.,0.]);
    }
}
