//! One demand-driven JPEG decoder shared by phone clients. It has no access
//! to the private GPUI monitor or any source absent from the live TS stream.

use std::{process::Stdio, sync::Mutex, time::{Duration, Instant}};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, Bytes, BytesMut};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{broadcast, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

use super::ffmpeg::Tools;

#[derive(Default)]
pub(super) struct Preview(Mutex<Option<Worker>>);

struct Worker {
    active: watch::Sender<Instant>,
    image: watch::Receiver<Bytes>,
    task: JoinHandle<()>,
    held: Option<u64>,
}

impl Drop for Worker {
    fn drop(&mut self) { self.task.abort(); }
}

impl Preview {
    pub fn close(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    #[cfg(test)]
    pub fn held_ready(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|w|
            w.held.is_some() && w.task.is_finished() && !w.image.borrow().is_empty())
    }

    pub async fn read(&self, tools: &Tools, output: &broadcast::Sender<Bytes>, held: Option<u64>) -> Result<Vec<u8>> {
        let mut images = {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if held.is_some() && let Some(worker) = slot.as_ref().filter(|w| w.held == held) {
                let picture = worker.image.borrow();
                if !picture.is_empty() { return Ok(picture.to_vec()); }
            }
            if !slot.as_ref().is_some_and(|w| w.held == held && !w.task.is_finished() && !w.active.is_closed()) {
                let (demand, active) = watch::channel(Instant::now());
                let (frames, image) = watch::channel(Bytes::new());
                let stream = output.subscribe();
                let tools = tools.clone();
                let task = tokio::spawn(async move {
                    let _ = decode(tools, stream, active, frames,held.is_some()).await;
                });
                *slot = Some(Worker { active: demand, image, task, held });
            }
            let worker = slot.as_ref().context("Нет предпросмотра.")?;
            worker.active.send_replace(Instant::now());
            worker.image.clone()
        };
        let latest = images.borrow_and_update().clone();
        if !latest.is_empty() { return Ok(latest.to_vec()); }
        timeout(Duration::from_secs(5), images.changed()).await
            .context("Предпросмотр ещё не готов.")?.context("Компонент предпросмотра остановился.")?;
        Ok(images.borrow_and_update().to_vec())
    }
}

async fn decode(
    tools: Tools, mut data: broadcast::Receiver<Bytes>,
    demand: watch::Receiver<Instant>, images: watch::Sender<Bytes>, single: bool,
) -> Result<()> {
    let mut child = tools.ffmpeg().args([
        "-hide_banner", "-loglevel", "error", "-nostdin", "-fflags", "+discardcorrupt",
        "-probesize", "300000", "-analyzeduration", "150000", "-threads", "1",
        "-f", "mpegts", "-i", "pipe:0", "-map", "0:v:0", "-an",
        "-vf", "fps=15,scale=w=min(800\\,iw):h=-2:flags=fast_bilinear",
        "-filter_threads", "1", "-threads", "1", "-c:v", "mjpeg", "-q:v", "4", "-f", "image2pipe", "pipe:1",
    ]).stdin(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdin = child.stdin.take().context("Нет входа предпросмотра.")?;
    let mut stdout = child.stdout.take().context("Нет выхода предпросмотра.")?;
    let feed = async {
        let mut synced = false;
        loop {
            let frame = data.recv().await?;
            // IDRs always begin with the PAT, followed by PMT and video PES.
            if !synced {
                if frame.len() < 3 * 188 || frame[1] & 31 != 0 || frame[2] != 0 { continue; }
                synced = true;
            }
            stdin.write_all(&frame).await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let receive = async {
        let mut raw = BytesMut::with_capacity(65_536);
        let mut scan = 0;
        loop {
            ensure!(stdout.read_buf(&mut raw).await? > 0, "Предпросмотр остановился.");
            ensure!(raw.len() <= 4 * 1024 * 1024, "Некорректный кадр предпросмотра.");
            while let Some(end) = raw[scan..].windows(2).position(|w| w == [0xff, 0xd9]) {
                let mut picture = raw.split_to(scan + end + 2);
                if let Some(start) = picture.windows(2).position(|w| w == [0xff, 0xd8]) {
                    picture.advance(start);
                    images.send_replace(picture.freeze());
                    // A seek or track change invalidates this generation. Until
                    // then every phone reads the same bytes with no decoder.
                    if single { return Ok(()); }
                }
                scan = 0;
            }
            scan = raw.len().saturating_sub(1);
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let idle = async {
        loop {
            sleep(Duration::from_millis(250)).await;
            let delay = if images.borrow().is_empty() { 5000 } else { 1000 };
            if demand.borrow().elapsed() >= Duration::from_millis(delay) {
                bail!("Предпросмотр скрыт.");
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = feed => result,
        result = receive => result,
        result = idle => result,
    }
}
