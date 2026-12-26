//! Optional local listening. The device is constructed, driven and destroyed
//! on one thread. The RT thread never waits for the decoder or allocates.
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, mpsc,
        atomic::{AtomicBool, Ordering},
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

#[derive(Default)]
struct Queue {
    pcm: Mutex<VecDeque<[f32; 2]>>,
    failed: AtomicBool,
}

impl Queue {
    fn push(&self, bytes: &[u8], max: usize) {
        let mut pcm = self.pcm.lock().unwrap_or_else(|e| e.into_inner());
        let n = bytes.len() / 8;
        let discard = (pcm.len() + n).saturating_sub(max).min(pcm.len());
        pcm.drain(..discard);
        for stereo in bytes.chunks_exact(8).skip(n.saturating_sub(max)) {
            let sample = |s: &[u8]| {
                let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                if v.is_finite() { v.clamp(-1.,1.) * 0.8 } else { 0. }
            };
            pcm.push_back([sample(stereo), sample(&stereo[4..])]);
        }
    }

    fn render<T: SizedSample + FromSample<f32>>(&self, out: &mut [T], channels: usize) {
        let Ok(mut pcm) = self.pcm.try_lock() else {
            out.fill(T::from_sample(0.));
            return;
        };
        for frame in out.chunks_exact_mut(channels) {
            let [left, right] = pcm.pop_front().unwrap_or_default();
            if channels == 1 {
                frame[0] = T::from_sample((left + right) * 0.5);
            } else {
                frame[0] = T::from_sample(left);
                frame[1] = T::from_sample(right);
                frame[2..].fill(T::from_sample(0.));
            }
        }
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

fn output(pcm: Arc<Queue>) -> Result<(Stream, u32)> {
    let device = cpal::default_host().default_output_device().context("Нет устройства вывода.")?;
    let format = device.default_output_config()?;
    let config = format.config();
    ensure!(config.channels > 0 && (8000..=384000).contains(&config.sample_rate.0));
    let rate = config.sample_rate.0;
    let mut buffer = pcm.pcm.lock().unwrap_or_else(|e| e.into_inner());
    buffer.reserve(rate as usize / 5);
    drop(buffer);
    let stream = match format.sample_format() {
        SampleFormat::F32 => stream::<f32>(&device, &config, pcm)?,
        SampleFormat::I16 => stream::<i16>(&device, &config, pcm)?,
        SampleFormat::U16 => stream::<u16>(&device, &config, pcm)?,
        SampleFormat::I32 => stream::<i32>(&device, &config, pcm)?,
        _ => bail!("Недоступен формат звукового устройства."),
    };
    stream.play()?;
    Ok((stream, rate))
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
        Self { _stop:stop, pcm:Arc::new(Queue::default()), rate:48000 }
    }

    #[cfg(test)]
    pub fn peak(&self) -> f32 {
        self.pcm.pcm.lock().unwrap().iter().flatten().map(|s| s.abs()).fold(0., f32::max)
    }

    pub async fn open() -> Result<Self> {
        let pcm = Arc::new(Queue::default());
        let samples = pcm.clone();
        let (stop, closed) = mpsc::channel();
        let (ready, rate) = oneshot::channel();
        thread::Builder::new().name("vrcast-monitor".into()).spawn(move || {
            if let Ok((stream, rate)) = output(samples) {
                if ready.send(rate).is_ok() { let _ = closed.recv(); }
                drop(stream);
            }
        })?;
        let rate = timeout(Duration::from_secs(2), rate).await??;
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
            self.pcm.push(&data[..used], self.rate as usize / 5);
            data.copy_within(used..pending, 0);
            pending -= used;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_bounded_and_underflow_is_silent() {
        let pcm = Queue::default();
        let pairs = [0.1_f32, 0.2, 0.5, -0.5, 1., f32::NAN];
        pcm.push(&pairs.into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>(), 2);
        let mut out = [1_f32; 12];
        pcm.render(&mut out, 4);
        assert_eq!(out, [0.4,-0.4,0.,0.,0.8,0.,0.,0.,0.,0.,0.,0.]);
        let _busy = pcm.pcm.lock().unwrap();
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
