//! Optional FFmpeg volume and speed control via its built-in (a)zmq filters.
//! Both endpoints are loopback-only. A missing filter, a rejected command or
//! a timeout delegates to the normal same-position source handoff.

use std::{io, net::Ipv4Addr, time::Duration};

use anyhow::{Result, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::ffmpeg::pts_expression;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Control {
    video: u16,
    audio: u16,
}

impl Control {
    pub async fn allocate() -> io::Result<Self> {
        let video = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let audio = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        Ok(Self { video: video.local_addr()?.port(), audio: audio.local_addr()?.port() })
    }

    pub fn video_filter(self) -> String {
        format!(r",zmq=bind_address=tcp\\\://127.0.0.1\\\:{}", self.video)
    }

    pub fn audio_filter(self) -> String {
        format!(r",azmq=bind_address=tcp\\\://127.0.0.1\\\:{}", self.audio)
    }

    pub async fn apply(self, speed: Option<f64>, volume: Option<f64>, fps:u32) -> Result<()> {
        if let Some(value) = speed {
            tokio::try_join!(
                send(self.video, format!("setpts@media_pts expr {}", pts_expression(value,fps))),
                send(self.audio, format!("atempo@media_tempo tempo {value:.3}"))
            )?;
        }
        if let Some(value) = volume {
            send(self.audio, format!("volume@media_volume volume {value:.3}")).await?;
        }
        Ok(())
    }
}

async fn send(port: u16, text: String) -> Result<()> {
    timeout(Duration::from_millis(1500), async {
        let mut pipe = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        pipe.set_nodelay(true)?;
        let mut greeting = [0; 64];
        greeting[0] = 0xff;
        greeting[9] = 0x7f;
        greeting[10] = 3;
        greeting[12..16].copy_from_slice(b"NULL");
        pipe.write_all(&greeting).await?;
        pipe.read_exact(&mut greeting).await?;
        ensure!(greeting[0] == 0xff && greeting[10] == 3 && &greeting[12..16] == b"NULL", "ZMTP greeting");
        let ready = b"\x05READY\x0bSocket-Type\x00\x00\x00\x03REQ";
        ensure!(text.len() < 256, "ZMTP request length");
        let mut request = vec![4, ready.len() as u8];
        request.extend_from_slice(ready);
        request.extend_from_slice(&[1, 0, 0, text.len() as u8]);
        request.extend_from_slice(text.as_bytes());
        pipe.write_all(&request).await?;
        loop {
            let flags = pipe.read_u8().await?;
            let n = if flags & 2 != 0 { pipe.read_u64().await? } else { u64::from(pipe.read_u8().await?) };
            ensure!(n <= 4096, "ZMTP reply length");
            let mut body = vec![0; n as usize];
            pipe.read_exact(&mut body).await?;
            if flags & 5 == 0 && n > 0 {
                ensure!(body.starts_with(b"0 "), "Фильтр FFmpeg отклонил изменение.");
                return Ok::<_, anyhow::Error>(());
            }
        }
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn filters_bind_only_to_distinct_loopback_ports() {
        let control = Control::allocate().await.unwrap();
        assert_ne!(control.video, control.audio);
        for filter in [control.video_filter(), control.audio_filter()] {
            assert!(filter.contains(r"tcp\\\://127.0.0.1\\\:"));
        }
    }
}
