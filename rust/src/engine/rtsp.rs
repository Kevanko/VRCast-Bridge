//! RTSP publishing for the bundled and user-managed MediaMTX servers.
//! The H.264 and AAC access units are shared with HLS. In particular AAC stays
//! AAC throughout publication, avoiding a second lossy encoder and its delay.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::{BufMut, Bytes, BytesMut};
use percent_encoding::percent_decode_str;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::broadcast::{Receiver, error::RecvError},
    time::{sleep, timeout},
};
use url::Url;

use super::headers::nal_units;
pub(super) use super::headers::parameter_sets;
use super::transport::{self, Frame, TICKS};

const MAX_RTP: usize = 1200;

#[derive(Default, Clone, Copy)]
pub(super) struct Stats {
    pub pushing: bool,
    pub live: bool,
    pub source_address: Option<IpAddr>,
    pub tun_peer: bool,
    pub rejected: bool,
    pub backlog: f64,
    pub congestion: u64,
    pub reconnects: u64,
    pub error: &'static str,
}

fn tun_peer(ip:IpAddr) -> bool {
    matches!(ip.to_canonical(),IpAddr::V4(v) if matches!(v.octets(),[198,18 | 19,_,_]))
}

impl Stats {
    fn disconnected(&mut self) {
        self.pushing=false;
        self.live=false;
        self.source_address=None;
        self.tun_peer=false;
        self.backlog=0.;
    }
}

pub(super) type State = Arc<Mutex<Stats>>;

fn update(state: &State, set: impl FnOnce(&mut Stats)) {
    set(&mut state.lock().unwrap_or_else(|e| e.into_inner()));
}

struct Endpoint {
    host: String,
    port: u16,
    channel: String,
    uri: String,
    user: String,
    pass: String,
    bind: Option<Ipv4Addr>,
}

impl Endpoint {
    fn parse(raw: &str) -> Result<Self> {
        let parsed = Url::parse(raw)?;
        ensure!(parsed.scheme() == "rtsp" && parsed.query().is_none() && parsed.fragment().is_none(), "RTSP endpoint");
        let host = parsed.host_str().context("RTSP host")?;
        let port = parsed.port().unwrap_or(554);
        let channel = parsed.path().trim_start_matches('/');
        ensure!(crate::delivery::valid_channel(channel), "RTSP channel");
        let uri = format!("rtsp://{host}:{port}/{channel}");
        let user = percent_decode_str(parsed.username()).decode_utf8()?.into_owned();
        let pass = percent_decode_str(parsed.password().unwrap_or_default()).decode_utf8()?.into_owned();
        ensure!(!user.chars().any(|c| c.is_control() || matches!(c, '"' | ':' | '\\')), "RTSP username");
        ensure!(!pass.chars().any(|c| c.is_control()), "RTSP password");
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(), port, channel: channel.to_owned(), uri, user, pass, bind: None,
        })
    }

    async fn probe(&self) -> bool {
        crate::delivery::probe_channel(&self.host, self.port, &self.channel, self.bind).await
    }
}

pub(super) fn independent(data: &[u8]) -> bool {
    parameter_sets(data).is_some()
}

fn sdp(frame: &Frame) -> Result<String> {
    let (sps,pps)=parameter_sets(frame.as_ref()).context("Нет независимого кадра H.264.")?;
    let profile = format!("{:02X}{:02X}{:02X}", sps[1], sps[2], sps[3]);
    let params = format!("{},{}", STANDARD.encode(sps), STANDARD.encode(pps));
    let id = rand::random::<u32>();
    Ok(format!(
        "v=0\r\no=- {id} 1 IN IP4 127.0.0.1\r\ns=VRCast Bridge\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\na=control:*\r\n\
         m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={params};profile-level-id={profile}\r\na=control:trackID=0\r\n\
         m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/48000/2\r\na=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1190;SizeLength=13;IndexLength=3;IndexDeltaLength=3\r\na=control:trackID=1\r\n"
    ))
}

struct Handshake<'a> {
    endpoint: &'a Endpoint,
    socket: TcpStream,
    seq: u32,
    session: String,
    challenge: Option<String>,
}

fn header<'a>(response: &'a str, key: &str) -> Option<&'a str> {
    response.lines().skip(1).filter_map(|line| line.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.trim())
}

impl<'a> Handshake<'a> {
    async fn response(&mut self) -> Result<String> {
        let mut data = Vec::with_capacity(512);
        while !data.ends_with(b"\r\n\r\n") {
            ensure!(data.len() < 16_384, "RTSP header length");
            data.push(self.socket.read_u8().await?);
        }
        let response = String::from_utf8(data)?;
        if let Some(len) = header(&response, "Content-Length") {
            let count = len.parse::<usize>()?;
            ensure!(count <= 65_536, "RTSP response length");
            self.socket.read_exact(&mut vec![0; count]).await?;
        }
        Ok(response)
    }

    async fn request(&mut self, method: &str, suffix: &str, fields: &str, body: &str) -> Result<()> {
        let endpoint = self.endpoint;
        let uri = format!("{}{suffix}", endpoint.uri);
        for attempt in 0..2 {
            self.seq += 1;
            let mut request = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: VRCast Bridge\r\n", self.seq);
            if !self.session.is_empty() { request.push_str(&format!("Session: {}\r\n", self.session)); }
            if let Some(prompt) = &self.challenge {
                let mut auth = digest_auth::parse(prompt).map_err(|_| anyhow::anyhow!("RTSP challenge"))?;
                let mut context = digest_auth::AuthContext::new(endpoint.user.as_str(), endpoint.pass.as_str(), uri.as_str());
                context.method = method.into();
                let auth = auth.respond(&context).map_err(|_| anyhow::anyhow!("RTSP authorization"))?.to_string();
                ensure!(!auth.contains(['\r', '\n']), "RTSP auth header");
                request.push_str(&format!("Authorization: {auth}\r\n"));
            }
            request.push_str(fields);
            if !body.is_empty() { request.push_str(&format!("Content-Length: {}\r\n", body.len())); }
            request.push_str("\r\n");
            request.push_str(body);
            self.socket.write_all(request.as_bytes()).await?;
            let response = self.response().await?;
            let code = response.split_ascii_whitespace().nth(1).unwrap_or_default();
            if code == "401" && attempt == 0 {
                let digest = response.lines().filter_map(|l| l.split_once(':'))
                    .find(|(k,v)| k.eq_ignore_ascii_case("WWW-Authenticate") && v.trim().starts_with("Digest "));
                self.challenge = Some(digest.context("RTSP Digest required")?.1.trim().to_owned());
                continue;
            }
            ensure!(code == "200", "RTSP {code}");
            if let Some(session) = header(&response, "Session") {
                let id = session.split(';').next().unwrap_or_default();
                ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic()), "RTSP session");
                self.session = id.to_owned();
            }
            return Ok(());
        }
        bail!("RTSP authentication")
    }

    async fn connect(endpoint: &'a Endpoint, info: &str) -> Result<TcpStream> {
        let socket = if endpoint.bind.is_some() {
            crate::delivery::connect_peer(&endpoint.host, endpoint.port, endpoint.bind).await?
        } else {
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)).await?
        };
        socket.set_nodelay(true)?;
        let mut h = Self { endpoint, socket, seq: 0, session: String::new(), challenge: None };
        h.request("ANNOUNCE", "", "Content-Type: application/sdp\r\n", info).await?;
        for i in 0..2 {
            let transport = format!("Transport: RTP/AVP/TCP;unicast;interleaved={}-{};mode=record\r\n", i * 2, i * 2 + 1);
            h.request("SETUP", &format!("/trackID={i}"), &transport, "").await?;
        }
        h.request("RECORD", "", "Range: npt=0.000-\r\n", "").await?;
        Ok(h.socket)
    }
}

struct Track {
    channel: u8,
    ssrc: u32,
    seq: u16,
    offset: u32,
    packets: u32,
    octets: u32,
    first: Option<i64>,
    last_report: Option<Instant>,
}

impl Track {
    fn new(channel: u8) -> Self {
        Self {
            channel, ssrc: rand::random(), seq: rand::random(), offset: rand::random(),
            packets: 0, octets: 0, first: None, last_report: None,
        }
    }

    fn timestamp(&mut self, pts: i64) -> u32 {
        let clock = self.first.map_or(pts, |last| transport::unwrap(pts, last));
        self.first = Some(clock);
        let ticks = if self.channel == 0 { clock } else { clock * 48_000 / TICKS };
        self.offset.wrapping_add(ticks as u32)
    }

    fn packet(&mut self, out: &mut BytesMut, time: u32, marker: bool, extra: &[u8], data: &[u8]) {
        let size = extra.len() + data.len();
        out.put_u8(b'$');
        out.put_u8(self.channel);
        out.put_u16((12 + size) as u16);
        out.put_u8(0x80);
        out.put_u8((96 + self.channel / 2) | if marker { 0x80 } else { 0 });
        out.put_u16(self.seq);
        out.put_u32(time);
        out.put_u32(self.ssrc);
        out.extend_from_slice(extra);
        out.extend_from_slice(data);
        self.seq = self.seq.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(size as u32);
    }

    fn picture(&mut self, out: &mut BytesMut, time: u32, data: &[u8]) {
        let mut units = nal_units(data).filter(|n| n[0] & 31 != 9).peekable();
        while let Some(nal) = units.next() {
            let last = units.peek().is_none();
            if nal.len() <= MAX_RTP {
                self.packet(out, time, last, &[], nal);
            } else {
                let chunks = nal[1..].chunks(MAX_RTP - 2);
                let count = chunks.len();
                for (i, chunk) in chunks.enumerate() {
                    let end = i + 1 == count;
                    let flag = if i == 0 { 0x80 } else if end { 0x40 } else { 0 };
                    let fu = [(nal[0] & 0xe0) | 28, (nal[0] & 31) | flag];
                    self.packet(out, time, last && end, &fu, chunk);
                }
            }
        }
    }

    fn audio(&mut self, out: &mut BytesMut, mut time: u32, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let (unit,rest) = transport::adts(data)?;
            let len = ((unit.len() as u16) << 3).to_be_bytes();
            self.packet(out, time, true, &[0, 16, len[0], len[1]], unit);
            time = time.wrapping_add(1024);
            data = rest;
        }
        Ok(())
    }

    fn sender_report(&mut self, out: &mut BytesMut, time: u32, wall: Duration, ticks:i64) {
        if self.last_report.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) { return; }
        self.last_report = Some(Instant::now());
        let ntp=wall+Duration::from_secs_f64(ticks.max(0) as f64/TICKS as f64);
        out.extend_from_slice(&[b'$', self.channel + 1, 0, 28, 0x80, 200, 0, 6]);
        out.put_u32(self.ssrc);
        out.put_u32((ntp.as_secs() + 2_208_988_800) as u32);
        out.put_u32(((u64::from(ntp.subsec_nanos()) << 32) / 1_000_000_000) as u32);
        out.put_u32(time);
        out.put_u32(self.packets);
        out.put_u32(self.octets);
    }
}

async fn wait_for_idr(input: &mut Receiver<Bytes>) -> Result<Frame> {
    loop {
        match input.recv().await {
            Ok(chunk) => {
                if let Some(frame) = transport::elementary(&chunk) && frame.key && independent(frame.as_ref()) {
                    return Ok(frame);
                }
            }
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => bail!("RTSP input closed"),
        }
    }
}

#[derive(Default)]
struct Backpressure {
    consecutive: u8,
}

impl Backpressure {
    fn sample(&mut self, backlog: f64, stats: &mut Stats) {
        stats.backlog = backlog;
        if backlog < 0.25 {
            self.consecutive = 0;
        } else {
            self.consecutive += 1;
            if self.consecutive >= 2 {
                stats.congestion += 1;
                self.consecutive = 0;
            }
        }
    }
}

async fn publish(endpoint: &Endpoint, input: &mut Receiver<Bytes>, state: &State) -> Result<()> {
    let first = wait_for_idr(input).await?;
    let info = sdp(&first)?;
    let socket = timeout(Duration::from_secs(8), Handshake::connect(endpoint, &info)).await??;
    // Report the route used by this successful RECORD connection. A
    // configured bind or a different probe connection can be misleading.
    let source=socket.local_addr().ok().map(|addr|addr.ip().to_canonical());
    let tunnel=socket.peer_addr().is_ok_and(|addr|tun_peer(addr.ip()));
    update(state, |s| {
        s.pushing=true;
        s.source_address=source;
        s.tun_peer=tunnel;
        s.rejected=false;
        s.error="";
    });
    let (mut reader, mut writer) = socket.into_split();
    let mut discard = tokio::io::sink();
    let read = tokio::io::copy(&mut reader, &mut discard);
    tokio::pin!(read);
    let mut video = Track::new(0);
    let mut audio = Track::new(2);
    let mut out = BytesMut::with_capacity(64 * 1024);
    let mut scratch=BytesMut::new();
    let mut next = Some(first);
    if input.len() > 25 {
        *input = input.resubscribe();
        next = Some(wait_for_idr(input).await?);
    }
    let origin = next.as_ref().unwrap().pts;
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let mut last_pts = origin;
    let mut measured = Instant::now();
    let mut pressure = Backpressure::default();
    let mut sampled_units = 0_u32;
    let mut sampled_pts = origin;
    let mut units_per_second = 80.;
    let mut batch=0;
    loop {
        let f = match next.take() {
            Some(frame) => frame,
            None => {
                let item = tokio::select! {
                    _ = &mut read => bail!("RTSP connection closed"),
                    item = input.recv() => item,
                };
                match item {
                    Ok(bytes) => {
                        let Some(frame) = transport::elementary_into(&bytes,std::mem::take(&mut scratch)) else { continue; };
                        frame
                    }
                    Err(RecvError::Lagged(_)) => {
                        // Never rejoin in the middle of a predicted picture.
                        *input = input.resubscribe();
                        update(state, |s| s.congestion += 1);
                        wait_for_idr(input).await?
                    }
                    Err(RecvError::Closed) => return Ok(()),
                }
            }
        };
        let track = if f.video { &mut video } else { &mut audio };
        let time = track.timestamp(f.pts);
        if batch==0 {out.clear();}
        if f.video { track.picture(&mut out, time, f.as_ref()); }
        else { track.audio(&mut out, time, f.as_ref())?; }
        last_pts = transport::unwrap(f.pts, last_pts);
        scratch=f.recycle();
        sampled_units += 1;
        // Both sender reports use one origin; network jitter must not become
        // permanent AV skew in the viewer.
        track.sender_report(&mut out, time, wall, last_pts-origin);
        // Standby publishes a short burst of pictures and silent AAC on
        // each wake. Coalesce only already queued units. Never start a
        // timer or wait for a future picture just to fill a TCP write.
        batch+=1;
        if batch<6 && out.len()<48*1024 && (1..=6).contains(&input.len()) { continue; }
        batch=0;
        // A fully blocked socket cannot reach the periodic backlog sample.
        // Record the stall while the original write is still pending. Pin
        // that future so a partially written RTP packet is never duplicated.
        // A healthy socket usually takes a complete unit immediately. Arm
        // timeout machinery only for the unaccepted suffix, never resend it.
        let accepted=match writer.try_write(&out) {
            Ok(n)=>n,
            Err(error) if error.kind()==std::io::ErrorKind::WouldBlock=>0,
            Err(error)=>return Err(error.into()),
        };
        if accepted<out.len() {
            let write = writer.write_all(&out[accepted..]);
            tokio::pin!(write);
            match timeout(Duration::from_millis(650), &mut write).await {
                Ok(result) => result?,
                Err(_) => {
                    update(state, |s| {
                        s.backlog = input.len() as f64 / units_per_second;
                        s.congestion += 1;
                    });
                    timeout(Duration::from_millis(3350), &mut write).await??;
                }
            }
        }
        if measured.elapsed() >= Duration::from_millis(500) {
            measured = Instant::now();
            let span = (last_pts - sampled_pts) as f64 / TICKS as f64;
            if span > 0.25 {
                // Access units are 30/60 video pictures plus 46.875 AAC
                // packets each second. Avoid treating 60 fps as congestion.
                units_per_second = (f64::from(sampled_units) / span).clamp(75., 110.);
            }
            sampled_units = 0;
            sampled_pts = last_pts;
            let backlog = input.len() as f64 / units_per_second;
            update(state, |s| pressure.sample(backlog, s));
        }
    }
}

async fn readiness(endpoint: &Endpoint, state: &State) {
    loop {
        sleep(Duration::from_millis(500)).await;
        if !state.lock().unwrap_or_else(|e| e.into_inner()).pushing { continue; }
        let ready = endpoint.probe().await;
        update(state, |s| s.live = ready);
        if ready { sleep(Duration::from_secs(15)).await; }
    }
}

pub(super) async fn run(raw: String, bind: Option<Ipv4Addr>, mut input: Receiver<Bytes>, state: State) {
    let Ok(mut endpoint) = Endpoint::parse(&raw) else {
        update(&state, |s| s.error = "Неверный адрес канала RTSP.");
        return;
    };
    endpoint.bind = bind;
    let local = endpoint.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let mut failures = 0;
    loop {
        let now = Instant::now();
        let result = tokio::select! {
            result = publish(&endpoint, &mut input, &state) => result,
            _ = readiness(&endpoint, &state) => break,
        };
        let Err(error) = result else { update(&state,Stats::disconnected); break; };
        let message = error.to_string();
        update(&state, |s| {
            s.disconnected();
            s.rejected = message == "RTSP 400";
            s.reconnects += 1;
            s.error = match message.as_str() {
                "RTSP 401" | "RTSP 403" => "Сервер отклонил публикацию. Проверьте ключ.",
                "RTSP 400" => "Сервер отклонил имя канала.",
                _ if local => "Открываю локальный канал RTSP.",
                _ => "Восстанавливаю канал RTSP.",
            };
        });
        if input.is_closed() { return; }
        failures = if now.elapsed() > Duration::from_secs(8) { 0 } else { (failures + 1).min(10) };
        let delay = if failures <= 3 { 700 } else { 1500 * (failures - 2) };
        sleep(Duration::from_millis(delay)).await;
        input = input.resubscribe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_route_is_scoped_to_the_current_record_connection() {
        for value in ["198.18.0.0","198.19.255.255","::ffff:198.18.0.1"] {
            assert!(tun_peer(value.parse().unwrap()));
        }
        for value in ["198.17.255.255","198.20.0.0","192.0.2.1","127.0.0.1","::1"] {
            assert!(!tun_peer(value.parse().unwrap()));
        }
        let mut stats=Stats{source_address:Some(Ipv4Addr::LOCALHOST.into()),tun_peer:true,
            live:true,pushing:true,congestion:1,..Default::default()};
        stats.disconnected();
        assert!(stats.source_address.is_none() && !stats.live && !stats.pushing && !stats.tun_peer);
        assert_eq!(stats.congestion,1);
    }

    #[test]
    fn a_single_write_spike_is_not_sustained_congestion() {
        let mut stats = Stats::default();
        let mut pressure = Backpressure::default();
        for value in [0.32, 0.05, 0.28, 0.24, 0.45] { pressure.sample(value, &mut stats); }
        assert_eq!(stats.congestion, 0);
        pressure.sample(0.35, &mut stats);
        assert_eq!(stats.congestion, 1);
        pressure.sample(0., &mut stats);
        assert_eq!(stats.backlog, 0.);
    }

    // RBSP prefixes with unsigned Exp-Golomb IDs. The second IDR slice
    // starts at macroblock 1. These fixtures exercise admission, not decoding.
    const SPS_0: &[u8] = &[0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x1f, 0xc0];
    const SPS_1: &[u8] = &[0, 0, 1, 0x67, 0x4d, 0x40, 0x1f, 0x50];
    const PPS_0: &[u8] = &[0, 0, 1, 0x68, 0xe0];
    const PPS_1: &[u8] = &[0, 0, 1, 0x68, 0x4a];
    const IDR_0: &[u8] = &[0, 0, 1, 0x65, 0xbc];
    const IDR_0_SECOND: &[u8] = &[0, 0, 1, 0x65, 0x4f];
    const IDR_1: &[u8] = &[0, 0, 1, 0x65, 0xb5];

    #[test]
    fn late_join_requires_idr_and_its_referenced_headers() {
        assert!(independent(&[SPS_0, PPS_0, IDR_0].concat()));
        for units in [
            [PPS_0, IDR_0, &[]],
            [SPS_0, PPS_0, &[]],
            [PPS_0, SPS_0, IDR_0],
            [SPS_1, PPS_0, IDR_0],
            [SPS_0, PPS_0, IDR_1],
            [SPS_0, PPS_0, &IDR_0[..4]],
        ] {
            assert!(!independent(&units.concat()));
        }
        let predicted: &[u8] = &[0, 0, 1, 0x41, 0x55];
        assert!(!independent(&[SPS_0, PPS_0, IDR_0, predicted].concat()));
    }

    #[test]
    fn multislice_idr_selects_its_pair_among_repeated_and_unrelated_headers() {
        let frame = [SPS_0, PPS_0, SPS_0, SPS_1, PPS_1, IDR_0, IDR_0_SECOND].concat();
        assert_eq!(parameter_sets(&frame), Some((&SPS_0[4..], &PPS_0[3..])));
        let frame = [SPS_0, PPS_0, SPS_1, PPS_1, IDR_1].concat();
        assert_eq!(parameter_sets(&frame), Some((&SPS_1[3..], &PPS_1[3..])));
        assert!(!independent(&[SPS_0, PPS_0, SPS_1, PPS_1, IDR_0, IDR_1].concat()));
        let updated_sps: &[u8] = &[0, 0, 1, 0x67, 0x4d, 0x40, 0x20, 0xc0];
        assert!(!independent(&[SPS_0, PPS_0, updated_sps, IDR_0].concat()));
        let frame = [SPS_0, PPS_0, updated_sps, PPS_0, IDR_0].concat();
        assert_eq!(parameter_sets(&frame), Some((&updated_sps[3..], &PPS_0[3..])));
    }

    #[test]
    fn idr_prefix_skips_emulation_prevention_bytes() {
        // first_mb_in_slice = 65535, slice_type = 2, pic_parameter_set_id = 0.
        // The large slice address puts 00 00 80 inside the RBSP prefix.
        let idr: &[u8] = &[0, 0, 1, 0x65, 0, 0, 0x80, 0, 0x3c];
        assert!(independent(&[SPS_0, PPS_0, idr].concat()));
        // first_mb = 16777215 starts with three zero bytes, written as 00 00 03 00.
        let escaped: &[u8] = &[0, 0, 1, 0x65, 0, 0, 3, 0, 0x80, 0, 0, 0x3c];
        assert!(independent(&[SPS_0, PPS_0, escaped].concat()));
        let invalid_escape: &[u8] = &[0, 0, 1, 0x65, 0, 0, 3, 4, 0x80, 0, 0, 0x3c];
        assert!(!independent(&[SPS_0, PPS_0, invalid_escape].concat()));
    }

    #[test]
    fn annex_b_start_codes_can_cross_word_boundaries() {
        let first = &[0x06, 0x11, 0x01, 0x11, 0, 0, 3, 1][..];
        let second = &[0x65, 0xbc, 0, 0][..];
        let marker = &[0, 0, 1][..];
        let bytes = [marker, first, marker, second].concat();
        assert_eq!(nal_units(&bytes).collect::<Vec<_>>(), [first, second]);
    }

    #[test]
    fn credentials_are_never_part_of_the_public_uri() {
        let endpoint = Endpoint::parse("rtsp://vrcast:fixture%23only@127.0.0.1:5848/room_1").unwrap();
        assert_eq!(endpoint.uri, "rtsp://127.0.0.1:5848/room_1");
        assert_eq!(endpoint.pass, "fixture#only");
        assert!(Endpoint::parse("rtsp://127.0.0.1:5848/bad%0D%0A").is_err());
        let path="studio-".repeat(45);
        assert_eq!(Endpoint::parse(&format!("rtsp://127.0.0.1:5848/{path}")).unwrap().channel,path);
        assert!(Endpoint::parse(&format!("rtsp://127.0.0.1:5848/{}", "a".repeat(1025))).is_err());
    }

    #[test]
    fn video_fragments_fit_the_path_and_mark_exactly_one_end() {
        let mut data = vec![0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65];
        data.extend(vec![0x11; 3000]);
        let mut out = BytesMut::new();
        let mut track = Track::new(0);
        track.picture(&mut out, 123, &data);
        assert_eq!(track.packets, 4);
        for i in 0..4 {
            let length = usize::from(u16::from_be_bytes([out[2], out[3]]));
            assert!(length <= 1212);
            let packet = out.split_to(length + 4);
            assert_eq!(packet[5] & 0x80 != 0, i == 3);
            assert_eq!(packet[8..12], 123_u32.to_be_bytes());
            if i != 0 {
                assert_eq!(packet[16] & 31, 28);
                assert_eq!(packet[17] & 0xc0, [0, 0x80, 0, 0x40][i]);
            }
        }
        assert!(out.is_empty());
    }

    #[test]
    fn adts_is_unwrapped_without_decoding_or_double_priming() {
        let mut out = BytesMut::new();
        let mut track = Track::new(2);
        let frame = [0xff, 0xf1, 0x4c, 0x80, 1, 0x5f, 0xfc, 1, 2, 3];
        track.audio(&mut out, 40, &frame.repeat(2)).unwrap();
        assert_eq!(&out[16..23], &[0, 16, 0, 24, 1, 2, 3]);
        assert_eq!(track.packets, 2);
        assert_eq!(&out[31..35], &1064_u32.to_be_bytes());
        assert!(track.audio(&mut out, 0, &[0xff; 3]).is_err());
    }
}
