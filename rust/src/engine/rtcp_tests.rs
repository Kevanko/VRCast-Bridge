//! Test-only transparent observer for one synthetic TCP reader. Both sockets
//! are loopback-only. Forward bytes unchanged so that the live FFmpeg decoder,
//! the recording and the observer all see the same packets and sender reports.

use bytes::{Buf,BytesMut};
use tokio::net::TcpStream;

use super::*;

type Signature = [u8;32];

fn key(data:&[u8]) -> Option<Signature> {
    data.get(..32)?.try_into().ok()
}

fn word(data:&[u8]) -> u32 {
    u32::from_be_bytes(data[..4].try_into().unwrap())
}

#[derive(Default)]
struct Clock {
    units:HashMap<Signature,Option<f64>>,
    received:Vec<(Signature,u32)>,
    reports:Vec<(u32,f64)>,
}

impl Clock {
    fn insert(&mut self, data:&[u8], pts:i64) {
        if let Some(signature) = key(data) {
            // Duplicate signatures (for example silence) are ambiguous.
            self.units.entry(signature).and_modify(|p|*p=None)
                .or_insert(Some(pts as f64 / transport::TICKS as f64));
        }
    }

    fn mapped(&self, label:&str, rate:f64) -> Result<f64> {
        ensure!(!self.reports.is_empty(), "No RTCP sender report for {label}");
        let mut bases = Vec::new();
        for (signature,rtp) in &self.received {
            let Some(Some(pts)) = self.units.get(signature) else { continue; };
            let (origin,ntp) = self.reports.iter().min_by_key(|(base,_)|
                (rtp.wrapping_sub(*base) as i32).unsigned_abs()).unwrap();
            let delta = rtp.wrapping_sub(*origin) as i32;
            bases.push(ntp + f64::from(delta) / rate - pts);
        }
        let epoch = percentile(&bases,0.5);
        let spread = percentile(&bases,0.99)-percentile(&bases,0.01);
        println!("RTCP {label} matched={} sent={} reports={} clock_span_ms={:.2}",
            bases.len(),self.received.len(),self.reports.len(),spread*1000.);
        ensure!(bases.len() >= 12, "Insufficient matched {label} units");
        ensure!(spread < 0.080,"Inconsistent RTCP reports for {label}");
        Ok(epoch)
    }
}

#[derive(Default)]
pub(super) struct Observation {
    video:Clock,
    audio:Clock,
}

impl Observation {
    /// Match compressed data, not arrival times or sequence numbers. Each
    /// media track has a random RTP base, its own SSRC and a different rate.
    fn generated(&mut self, chunk:&[u8]) {
        let Some(frame) = transport::elementary(chunk) else { return; };
        let data = frame.as_ref();
        if frame.video {
            for (at,start) in data.windows(4).enumerate() {
                if start[..3] == [0,0,1] && matches!(start[3]&31,1|5) {
                    self.video.insert(&data[at+4..],frame.pts);
                    break;
                }
            }
        } else if data.len()>9 {
            let header = if data[1] & 1 == 1 {7} else {9};
            self.audio.insert(&data[header..],frame.pts);
        }
    }

    fn packet(&mut self, channel:u8, packet:&[u8]) {
        if packet.len()<12 || packet[0]>>6 != 2 || channel > 3 { return; }
        let track = if channel<2 {&mut self.video} else {&mut self.audio};
        if channel%2 != 0 {
            if packet.len()>=28 && packet[1]==200 {
                let ntp = f64::from(word(&packet[8..])) + f64::from(word(&packet[12..]))/4294967296.;
                track.reports.push((word(&packet[16..]),ntp));
            }
            return;
        }
        let rtp = word(&packet[4..]);
        let mut start = 12 + 4*usize::from(packet[0]&15);
        if packet[0]&16 != 0 {
            if start+4 > packet.len() { return; }
            start += 4+4*usize::from(u16::from_be_bytes([packet[start+2],packet[start+3]]));
        }
        let Some(payload) = packet.get(start..).filter(|p|p.len()>=2) else { return; };
        let offset = if channel == 0 {
            match payload[0]&31 {
                1|5 => 1,
                28 if (payload[1]&128)!=0 && matches!(payload[1]&31,1|5) => 2,
                _ => return,
            }
        } else {
            // RFC 3640 AU-headers-length, in bits, followed by AU headers.
            2+usize::from(u16::from_be_bytes([payload[0],payload[1]])).div_ceil(8)
        };
        if let Some(sig) = payload.get(offset..).and_then(key) {
            track.received.push((sig,rtp));
        }
    }

    fn parse(&mut self, pending:&mut BytesMut) -> Result<()> {
        while pending.len()>=4 {
            if pending[0]==b'$' {
                let len = 4+usize::from(u16::from_be_bytes([pending[2],pending[3]]));
                if pending.len() < len { break; }
                let unit = pending.split_to(len);
                self.packet(unit[1],&unit[4..]);
            } else {
                let Some(end) = pending.windows(4).position(|w|w==b"\r\n\r\n") else { break; };
                let head = std::str::from_utf8(&pending[..end])?;
                let size = head.lines().filter_map(|s|s.split_once(':'))
                    .find(|(k,_)|k.eq_ignore_ascii_case("content-length"))
                    .map(|(_,n)|n.trim().parse::<usize>()).transpose()?.unwrap_or_default();
                ensure!(size<=65536);
                let len = end+4+size;
                if pending.len()<len { break; }
                pending.advance(len);
            }
        }
        ensure!(pending.len()<131072);
        Ok(())
    }

    pub(super) fn check(&self) -> Result<()> {
        let video = self.video.mapped("video",90000.)?;
        let audio = self.audio.mapped("audio",48000.)?;
        let skew = (audio-video)*1000.;
        println!("RTCP received reported_av_offset_ms={skew:.2}");
        ensure!(skew.abs()<80., "RTCP A/V offset: {skew:.2}ms");
        Ok(())
    }
}

async fn inspect(
    listener:TcpListener, port:u16, mut frames:broadcast::Receiver<Bytes>
) -> Result<Observation> {
    let (mut viewer,_) = listener.accept().await?;
    let mut origin = TcpStream::connect(("127.0.0.1",port)).await?;
    viewer.set_nodelay(true)?;
    origin.set_nodelay(true)?;
    let (mut read_viewer,mut send_viewer) = viewer.split();
    let (mut read_server,mut send_server) = origin.split();
    let upstream = tokio::io::copy(&mut read_viewer,&mut send_server);
    tokio::pin!(upstream);
    let mut record = Observation::default();
    let mut buffer = [0;16_384];
    let mut pending = BytesMut::new();
    loop {
        tokio::select! {
            _ = &mut upstream => break,
            unit = frames.recv() => record.generated(&unit?),
            chunk = read_server.read(&mut buffer) => {
                let n = chunk?;
                if n==0 { break; }
                if send_viewer.write_all(&buffer[..n]).await.is_err() { break; }
                pending.extend_from_slice(&buffer[..n]);
                record.parse(&mut pending)?;
            }
        }
    }
    Ok(record)
}

pub(super) async fn start(
    url:&str, frames:broadcast::Receiver<Bytes>
) -> Result<(String,AbortOnDropHandle<Result<Observation>>)> {
    let local = url::Url::parse(url)?;
    ensure!(local.scheme()=="rtsp" && local.host_str()==Some("127.0.0.1") && local.path()=="/live");
    let port = local.port().context("missing local RTSP port")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let route = format!("rtsp://{}/live",listener.local_addr()?);
    let task = tokio::spawn(inspect(listener,port,frames));
    Ok((route,AbortOnDropHandle::new(task)))
}

#[test]
fn sender_reports_correlate_independent_random_wrapping_clocks() {
    let mut watch = Observation::default();
    for channel in [0_u8,2] {
        let rate:u32 = if channel==0 {90000} else {48000};
        let base:u32 = if channel==0 {0xffff_ff00} else {13};
        let mut report = vec![0x80,200,0,6,0,0,0,7];
        report.extend_from_slice(&3_980_000_000u32.to_be_bytes());
        report.extend_from_slice(&[0;4]);
        report.extend_from_slice(&base.to_be_bytes());
        report.extend_from_slice(&[0;8]);
        watch.packet(channel+1,&report);
        for n in 0..15_u32 {
            let sig = [n as u8;32];
            let track = if channel==0 {&mut watch.video} else {&mut watch.audio};
            track.insert(&sig, i64::from(n)*transport::TICKS/10);
            let mut packet = vec![0x80,96,0,n as u8];
            packet.extend_from_slice(&base.wrapping_add(n*rate/10).to_be_bytes());
            packet.extend_from_slice(&[0;4]);
            if channel==0 { packet.extend_from_slice(&[28,0x85]); }
            else { packet.extend_from_slice(&[0,16,1,0]); }
            packet.extend_from_slice(&sig);
            let mut wire = vec![b'$',channel,0,packet.len() as u8];
            wire.extend(packet);
            let mut pending = BytesMut::new();
            for byte in wire {
                pending.extend_from_slice(&[byte]);
                watch.parse(&mut pending).unwrap();
            }
            assert!(pending.is_empty());
        }
    }
    watch.check().unwrap();
    // A disconnected receiver's own clock must not affect media sync.
    // A common one-day shift is harmless, unlike an inter-track offset.
    watch.audio.reports[0].1 += 86400.;
    watch.video.reports[0].1 += 86400.;
    watch.check().unwrap();
    watch.audio.reports[0].1+=0.12;
    assert!(watch.check().is_err());
}
