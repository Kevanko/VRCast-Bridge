//! Windows PCM source shared by the outgoing and incoming screen encoders.
//! A bitrate change or resolution change must not mutate the application's
//! mixer twice, or lose audio while the new video encoder warms up.

use std::{io, sync::Weak};

use bytes::Bytes;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::ServerOptions,
    sync::{broadcast, watch},
};

use super::*;

pub(super) struct Hub {
    key: Vec<String>,
    controls: watch::Sender<String>,
    receiver: broadcast::Receiver<Bytes>,
    cancel: CancellationToken,
}

impl Drop for Hub {
    fn drop(&mut self) { self.cancel.cancel(); }
}

fn controls(config: &Value) -> (f64, f64, bool) {
    (
        number(&config["captureVolume"], 1.5).clamp(0., 6.),
        number(&config["localAppVolume"], 1.).clamp(0., 1.),
        config["muteLocalApp"] == true,
    )
}

fn commands(config: &Value) -> String {
    let (gain, level, mute) = controls(config);
    let mut result = format!("stream-gain {gain:.3}\n");
    if audio_mode(config) == "process" {
        result.push_str(&format!("local-volume {level:.3}\nlocal-mute {}\n", u8::from(mute)));
    }
    result
}

fn args(config: &Value) -> Vec<String> {
    let mut args = Vec::new();
    let (gain, level, mute) = controls(config);
    match audio_mode(config) {
        "output" => push(&mut args, &["--device-id", setting(config, "audioOutputId", "")]),
        "process" => {
            push(&mut args, &["--pid", &id(config, "audioProcessId").unwrap_or_default().to_string(),
                "--local-volume", &format!("{level:.3}")]);
            if mute { args.push("--local-mute".to_owned()); }
            if let Some(device) = config["muteDevice"].as_str().filter(|s| !s.is_empty()) {
                push(&mut args, &["--route-device", device]);
            }
        }
        _ => {}
    }
    push(&mut args, &["--stream-gain", &format!("{gain:.3}")]);
    args
}

impl Hub {
    // Same 20 ms stereo blocks and named pipe as process capture. Only
    // replace the WASAPI source, which hosted Windows may not expose.
    #[cfg(test)]
    fn test_clock(key:Vec<String>,settings:&Value) -> Result<Arc<Self>> {
        anyhow::ensure!(std::env::var("RUNNER_ENVIRONMENT").as_deref()==Ok("github-hosted")
            && std::env::var("GITHUB_ACTIONS").as_deref()==Ok("true"));
        let (sender,receiver)=broadcast::channel::<Bytes>(16);
        let (controls,_)=watch::channel(commands(settings));
        let cancel=CancellationToken::new();
        let hub=Arc::new(Self{key,controls,receiver,cancel:cancel.clone()});
        let mut tone=Vec::with_capacity(3840);
        for n in 0..960 {
            let x=(4096.*(std::f64::consts::TAU*(n%48) as f64/48.).sin()) as i16;
            tone.extend_from_slice(&x.to_le_bytes());
            tone.extend_from_slice(&x.to_le_bytes());
        }
        tokio::spawn(async move {
            let tone=Bytes::from(tone);
            let mut beat=tokio::time::interval(std::time::Duration::from_millis(20));
            loop {
                tokio::select! {
                    _=cancel.cancelled()=>break,
                    _=beat.tick()=>if sender.send(tone.clone()).is_err(){break;},
                }
            }
        });
        println!("DISPLAY_PCM source=synthetic block_ms=20");
        Ok(hub)
    }

    pub fn acquire(tools: &Tools, settings: &Value, audio: &Audio) -> Result<Arc<Self>> {
        let key = ["audioMode", "audioOutputId", "audioProcessId", "muteDevice"]
            .map(|s| settings[s].to_string()).to_vec();
        let mut current = audio.hub.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hub) = Weak::upgrade(&current)
            && hub.key == key && !hub.receiver.is_closed()
        {
            hub.adjust(settings);
            return Ok(hub);
        }
        #[cfg(test)]
        if settings["fixtureTimedPcm"]==true {
            let hub=Self::test_clock(key,settings)?;
            *current=Arc::downgrade(&hub);
            return Ok(hub);
        }
        let helper = tools.path("VRCast.AudioCapture");
        let mut child = command(&helper)
            .args(args(settings)).env("VRCAST_DATA_DIR", &tools.data)
            .stdin(Stdio::piped()).stderr(Stdio::null()).spawn().context("Компонент системного звука не найден.")?;
        let mut stdin = child.stdin.take().context("Компонент звука не открыл управление.")?;
        let mut stdout = child.stdout.take().context("Компонент звука не открыл поток.")?;
        let (sender, receiver) = broadcast::channel::<Bytes>(16);
        let (controls, mut updates) = watch::channel(commands(settings));
        let cancel = CancellationToken::new();
        let hub = Arc::new(Self { key, controls, receiver, cancel:cancel.clone() });
        *current = Arc::downgrade(&hub);
        let audio = audio.clone();
        let data = tools.data.clone();
        tokio::spawn(async move {
            let mut chunk = [0; 3840];
            let mut filled = 0;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    // read_exact can consume part of a stereo sample before
                    // the controls branch wins. Keep that partial block.
                    result = stdout.read(&mut chunk[filled..]) => {
                        let Ok(n) = result else { break; };
                        if n == 0 { break; }
                        filled += n;
                        if filled < chunk.len() { continue; }
                        filled = 0;
                        let mut sum = 0.0;
                        for b in chunk.chunks_exact(32) {
                            let sample = f64::from(i16::from_le_bytes([b[0], b[1]])) / 32768.;
                            sum += sample * sample;
                        }
                        let db = 10. * (sum / (chunk.len() / 32) as f64).max(1e-10).log10();
                        audio.level.store(((db.max(-96.) + 96.) * 10.) as i32, Ordering::Relaxed);
                        if sender.send(Bytes::copy_from_slice(&chunk)).is_err() { break; }
                    }
                    result = updates.changed() => {
                        if result.is_err() { break; }
                        let update = updates.borrow_and_update().clone();
                        if stdin.write_all(update.as_bytes()).await.is_err() { break; }
                    }
                }
            }
            drop(stdin);
            drop(stdout);
            if timeout(Duration::from_millis(950), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
            let idle = audio.hub.lock().unwrap_or_else(|e| e.into_inner()).upgrade().is_none();
            if idle && (data.join("audio-restore.json").is_file() || data.join("routed-apps.txt").is_file()) {
                let mut restore = command(helper);
                restore.env("VRCAST_DATA_DIR", data).arg("--unroute-pending");
                let _ = ffmpeg::collect(restore, None, 4).await;
            }
        });
        Ok(hub)
    }

    pub fn adjust(&self, config: &Value) {
        self.controls.send_replace(commands(config));
    }

    pub fn attach(&self, cancel: CancellationToken) -> io::Result<String> {
        let address = format!(r"\\.\pipe\vrcast-audio-{}", uuid::Uuid::new_v4().simple());
        let mut pipe = ServerOptions::new().first_pipe_instance(true).access_inbound(false)
            .reject_remote_clients(true).out_buffer_size(16_384).create(&address)?;
        let mut sub = self.receiver.resubscribe();
        tokio::spawn(async move {
            let stream = async {
                pipe.connect().await?;
                sub = sub.resubscribe();
                loop {
                    match sub.recv().await {
                        Ok(chunk) => pipe.write_all(&chunk).await?,
                        // Preserve the sample clock through short backpressure
                        // spells. A badly stalled encoder must start fresh.
                        Err(broadcast::error::RecvError::Lagged(n)) if n <= 50 => {
                            for _ in 0..n { pipe.write_all(&[0; 3840]).await?; }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => return Ok(()),
                        Err(broadcast::error::RecvError::Closed) => return Ok::<(), io::Error>(()),
                    }
                }
            };
            tokio::select! {
                _ = stream => {}
                _ = cancel.cancelled() => {}
            }
        });
        Ok(address)
    }
}
