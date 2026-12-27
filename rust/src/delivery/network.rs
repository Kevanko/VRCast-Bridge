//! Select a source IP per connection. Never change OS routes or TUN state.
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, lookup_host};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, timeout};

pub(super) type Route = Option<Ipv4Addr>;
pub(super) type Reach = BTreeMap<String, Probe>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Probe {
    pub reachable: bool,
    pub next: Route,
    pub bound: Route,
    pub path: SocketPath,
}

/// Evidence from this application's successful publishing connection. A
/// dormant virtual interface does not prove that the OS used it. Do not read
/// other processes' connections, sniff traffic or retain the peer's address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SocketPath {
    pub source: Route,
    pub tun_peer: bool,
}

impl SocketPath {
    pub fn from_stream(stream: &TcpStream) -> Self {
        let ipv4 = |addr: SocketAddr| match addr.ip().to_canonical() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        };
        Self {
            source: stream.local_addr().ok().and_then(ipv4),
            tun_peer: stream.peer_addr().ok().and_then(ipv4).is_some_and(synthetic),
        }
    }

    pub fn vpn(self, adapters: &[Adapter], bound: Route) -> Option<bool> {
        if bound.is_some() { return Some(false); }
        if self.tun_peer { return Some(true); }
        let source = self.source?;
        if synthetic(source) { return Some(true); }
        if source.is_loopback() { return Some(false); }
        adapters.iter().find(|a| a.address == source).map(|a| a.vpn)
    }
}

// Do not label wildcard, ambiguous or local-only sockets as a VPN. The
// source identifies the interface used by the sender, not what a separate
// proxy may do with the packets after they enter that interface.
fn unambiguous_source(endpoints:impl IntoIterator<Item=(Ipv4Addr,u16)>)->Route {
    let mut result=None;
    for (address,port) in endpoints {
        if port==0 || address.is_unspecified() {return None;}
        if address.is_loopback() {continue;}
        if result.is_some_and(|seen|seen!=address) {return None;}
        result=Some(address);
    }
    result
}

pub(super) fn tunnel_source(owner:u32, destination:u16, udp:bool)->Route {
    if owner==0 || !matches!(destination,22|443|7844) {return None;}
    #[cfg(windows)]
    let endpoints=super::owned_flow::windows(owner,destination,udp);
    #[cfg(target_os="linux")]
    let endpoints=linux_endpoints(owner,destination,udp);
    #[cfg(not(any(windows,target_os="linux")))]
    let endpoints={let _=udp; Vec::new()};
    unambiguous_source(endpoints)
}

#[cfg(target_os="linux")]
fn linux_endpoints(owner:u32, destination:u16, udp:bool)->Vec<(Ipv4Addr,u16)> {
    use std::{collections::HashSet,fs,io::{BufRead,BufReader,Read}};
    let base=std::path::PathBuf::from(format!("/proc/{owner}"));
    let Ok(fds)=fs::read_dir(base.join("fd")) else{return vec![];};
    let sockets:HashSet<u64>=fds.take(1024).flatten().filter_map(|fd|{
        let link=fs::read_link(fd.path()).ok()?;
        link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
    }).collect();
    if sockets.is_empty(){return vec![];}
    let Ok(table)=fs::File::open(base.join(if udp{"net/udp"}else{"net/tcp"})) else{return vec![];};
    // procfs exposes a namespace-wide table. Match an inode belonging to
    // this child before interpreting an endpoint. Retain no destination IP.
    let mut result=Vec::new();
    for row in BufReader::new(table.take(4*1024*1024)).lines().map_while(std::result::Result::ok).skip(1) {
        if !row.split_whitespace().nth(9).and_then(|n|n.parse::<u64>().ok())
            .is_some_and(|inode|sockets.contains(&inode)){continue;}
        let mut fields=row.split_whitespace().skip(1);
        let Some((addr,port))=fields.next().and_then(|local|local.split_once(':')) else{continue;};
        if fields.next().and_then(|remote|remote.split_once(':'))
            .and_then(|(_,p)|u16::from_str_radix(p,16).ok())!=Some(destination)
            || fields.next()!=Some("01") {continue;}
        if let (Ok(ip),Ok(port))=(u32::from_str_radix(addr,16),u16::from_str_radix(port,16)) {
            result.push((Ipv4Addr::from(ip.to_ne_bytes()),port));
        }
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Adapter {
    pub name: String,
    pub address: Ipv4Addr,
    pub vpn: bool,
    pub online: bool,
    pub rtt_ms: u32,
}

fn synthetic(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, ..])
}

fn vpn_interface(name: &str, ip: Ipv4Addr) -> bool {
    let n = name.to_ascii_lowercase();
    synthetic(ip)
        || ["mihomo", "clash", "wintun", "wireguard", "amnezia", "v2ray", "xray", "sing-box",
            "singbox", "hiddify", "nekoray", "outline", "openvpn", "tap-windows", "vpn", "warp"]
            .iter().any(|needle| n.contains(needle))
        || n.split(|c: char| !c.is_ascii_alphabetic()).any(|s| matches!(s, "tun" | "utun" | "wg" | "meta"))
}

fn list_adapters() -> Result<Vec<Adapter>> {
    let mut adapters = Vec::new();
    for nic in if_addrs::get_if_addrs()? {
        let IpAddr::V4(address) = nic.ip() else { continue };
        if address.is_loopback() || address.is_link_local() || address.is_unspecified() {
            continue;
        }
        let name = nic.name;
        adapters.push(Adapter {
            vpn: vpn_interface(&name, address),
            address, name, online: false, rtt_ms: 0,
        });
    }
    Ok(adapters)
}

/// The internet check is only a hint for tie breaking. A failed check does not
/// exclude an adapter from real RTSP or Cloudflare connections.
pub(super) async fn refresh_adapters(check_internet: bool) -> Result<Vec<Adapter>> {
    let mut adapters = tokio::task::spawn_blocking(list_adapters).await??;
    if check_internet {
        let mut jobs = JoinSet::new();
        for (i, adapter) in adapters.iter().enumerate().filter(|(_, a)| !a.vpn) {
            let ip = adapter.address;
            jobs.spawn(async move {
                let started = Instant::now();
                let target = SocketAddr::from(([1, 1, 1, 1], 443));
                let ok = matches!(timeout(Duration::from_millis(1500), bound_connect(ip, target)).await,
                    Ok(Ok(_)));
                (i, ok, started.elapsed().as_millis().max(1) as u32)
            });
        }
        while let Some(Ok((index, ok, elapsed))) = jobs.join_next().await {
            adapters[index].online = ok;
            adapters[index].rtt_ms = if ok { elapsed } else { 0 };
        }
    }
    Ok(adapters)
}

pub(super) fn pinned(config: &Value, adapters: &[Adapter]) -> Route {
    let name = config["remoteBindName"].as_str().unwrap_or_default();
    let ip = config["remoteBindAddress"].as_str().and_then(|v| v.parse().ok());
    let mut eligible = adapters.iter().filter(|a| !a.vpn && (name.is_empty() || a.name == name));
    eligible.clone().find(|a| Some(a.address) == ip)
        .or_else(|| if name.is_empty() { None } else { eligible.next() })
        .map(|a| a.address)
}

pub(super) fn routes(config: &Value, adapters: &[Adapter]) -> Vec<Route> {
    let pin = pinned(config, adapters);
    let automatic = config["routeAuto"] == true || config["remoteBindAddress"] == "__auto";
    if pin.is_some() || !automatic || config["remoteBindName"].as_str().is_some_and(|s| !s.is_empty()) {
        return vec![pin];
    }
    let mut ranked: Vec<_> = adapters.iter().filter(|a| !a.vpn).collect();
    ranked.sort_by_key(|a| if a.online { a.rtt_ms } else { u32::MAX });
    let mut candidates = vec![None];
    for a in ranked {
        if !candidates.contains(&Some(a.address)) {
            candidates.push(Some(a.address));
        }
    }
    candidates
}

pub(super) fn route_string(route: Route) -> String {
    route.map(|ip| ip.to_string()).unwrap_or_default()
}

pub(super) fn next(routes: &[Route], prior: Route) -> Route {
    let Some(i) = routes.iter().position(|v| *v == prior) else {
        return routes.first().copied().flatten();
    };
    routes[(i + 1) % routes.len()]
}

pub(super) fn network_status(config: &Value, adapters: &[Adapter], bound: Route, path: SocketPath) -> Value {
    let vpn = adapters.iter().filter(|a| a.vpn).min_by_key(|a| Some(a.address) != path.source)
        .map_or("", |a| a.name.as_str());
    let route = match path.vpn(adapters, bound) {
        Some(true) => "vpn",
        Some(false) => "direct",
        None => "",
    };
    json!({
        "vpn": vpn, "route": route,
        "adapters": adapters, "chosen": route_string(pinned(config, adapters)),
        "bound": route_string(bound)
    })
}

pub(super) fn lan_links(config: &Value, adapters: &[Adapter], rtsp_port: u16) -> Value {
    let white = config["whiteIp"].as_str().unwrap_or_default().trim();
    let white = if valid_host(white) { white } else { "" };
    let allowed = config["directAccess"] == true || !white.is_empty();
    let link = |host: &str| if allowed && !host.is_empty() {
        format!("rtspt://{host}:{rtsp_port}/live")
    } else { String::new() };
    let mut ips = Vec::new();
    if allowed {
        for a in adapters.iter().filter(|a| !a.vpn) {
            if !ips.contains(&a.address) {
                ips.push(a.address);
            }
        }
    }
    let local = ips.iter().filter(|ip| ip.is_private() && ip.to_string() != white)
        .min_by_key(|ip| !matches!(ip.octets(), [192, 168, ..] | [10, ..]))
        .map(ToString::to_string).unwrap_or_default();
    let urls: Vec<_> = ips.iter().map(|ip| link(&ip.to_string())).collect();
    json!({"lanUrls": urls, "whiteIp": white,
        "direct": {"local": link(&local), "white": link(white)}})
}

pub(super) fn valid_host(host: &str) -> bool {
    !host.is_empty() && host.len() <= 253 && host.split('.').all(|label| {
        !label.is_empty() && label.len() <= 63
            && !label.starts_with('-') && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

async fn bound_connect(bind: Ipv4Addr, addr: SocketAddr) -> Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from((bind, 0)))?;
    Ok(socket.connect(addr).await?)
}

fn external_name(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.contains('.') && ![".local", ".lan", ".internal", ".invalid", ".home.arpa", ".localhost"]
        .iter().any(|suffix| host.ends_with(suffix))
}

/// One reusable viewer client per explicitly bound connector. The normal
/// system client keeps the OS resolver, including its working TUN rules.
/// A separate system client always checks the loopback /ready endpoint.
pub(super) fn http_client(bind: Route) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(9))
        .pool_idle_timeout(Duration::from_secs(35))
        .user_agent(super::PLAYER);
    if let Some(ip) = bind {
        builder = builder.local_address(IpAddr::V4(ip)).dns_resolver(Arc::new(ViewerResolver(ip)));
    }
    Ok(builder.build()?)
}

struct ViewerResolver(Ipv4Addr);

impl reqwest::dns::Resolve for ViewerResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let bind = self.0;
        Box::pin(async move {
            let ips = addresses(name.as_str(), bind, true).await.unwrap_or_default();
            let mut peers = ips.into_iter().filter(|ip| !ip.is_private() && !ip.is_loopback()
                && !ip.is_unspecified() && !ip.is_link_local() && !ip.is_multicast() && !synthetic(*ip))
                .map(|ip| SocketAddr::from((ip,0))).peekable();
            if peers.peek().is_none() { return Err(std::io::Error::other("dns error").into()); }
            Ok(Box::new(peers) as reqwest::dns::Addrs)
        })
    }
}

/// Resolve the peer independently only if the selected interface cannot use
/// the system resolver's synthetic TUN answer. Never send local names to DoH.
async fn addresses(host: &str, bind: Ipv4Addr, viewer: bool) -> Result<Vec<Ipv4Addr>> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(vec![ip]);
    }
    ensure!(valid_host(host), "Недопустимый адрес сервера");
    let mut ips = Vec::new();
    let mut fake = false;
    if let Ok(Ok(addrs)) = timeout(Duration::from_millis(1000), lookup_host((host, 0))).await {
        for a in addrs {
            if let IpAddr::V4(ip) = a.ip() {
                if synthetic(ip) { fake = true; }
                else if !ips.contains(&ip) { ips.push(ip); }
            }
        }
    }
    // NXDOMAIN for a newly allocated public hostname is expected during
    // propagation. Use the existing direct resolver only for synthetic TUN
    // answers on this path. No URL, headers or access tokens are forwarded.
    if ips.is_empty() && (!viewer || fake) && external_name(host) {
        let client = reqwest::Client::builder().no_proxy()
            .local_address(IpAddr::V4(bind))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(1600)).build()?;
        let response = client.get("https://1.1.1.1/dns-query")
            .query(&[("name", host), ("type", "A")])
            .header("accept", "application/dns-json")
            .send().await?.error_for_status()?;
        let body = super::limited_body(response, 64 * 1024).await?;
        let answer: Value = serde_json::from_slice(&body)?;
        for record in answer["Answer"].as_array().into_iter().flatten() {
            if record["type"] == 1
                && let Some(ip) = record["data"].as_str().and_then(|v| v.parse::<Ipv4Addr>().ok())
                && !synthetic(ip) && !ip.is_private() && !ip.is_loopback()
                && !ip.is_unspecified() && !ip.is_link_local() && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    Ok(ips)
}

pub(super) async fn edge_ips(bind: Ipv4Addr) -> Vec<Ipv4Addr> {
    let (a, b) = tokio::join!(
        addresses("region1.v2.argotunnel.com", bind, false),
        addresses("region2.v2.argotunnel.com", bind, false)
    );
    [a, b].into_iter().filter_map(Result::ok)
        .flat_map(|group| group.into_iter().take(2))
        .filter(|ip| !ip.is_private() && !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified())
        .collect()
}

pub(crate) async fn connect_peer(host: &str, port: u16, bind: Route) -> Result<TcpStream> {
    ensure!(valid_host(host) && port > 0, "Некорректный адрес сервера");
    match bind {
        Some(local) => {
            for ip in addresses(host, local, false).await?.into_iter().take(4) {
                if let Ok(stream) = bound_connect(local, SocketAddr::from((ip, port))).await {
                    return Ok(stream);
                }
            }
            bail!("Выбранная карта не достаёт до сервера")
        }
        None => Ok(TcpStream::connect((host, port)).await?),
    }
}

/// A TCP accept is not proof of RTSP reachability when a VPN intercepts TCP.
/// OPTIONS confirms the protocol. DESCRIBE additionally confirms a live path.
// A legacy attach can have a longer shared URL than the 40-character
// editor. Use the same bounded path for publication and DESCRIBE.
pub(crate) fn valid_channel(path: &str) -> bool {
    (1..=1024).contains(&path.len()) &&
        path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) async fn probe_channel(host: &str, port: u16, channel: &str, bind: Route) -> bool {
    checked_path(host, port, channel, bind).await.is_some()
}

async fn checked_path(host: &str, port: u16, channel: &str, bind: Route) -> Option<SocketPath> {
    if !channel.is_empty() && !valid_channel(channel) {
        return None;
    }
    let ms = if channel.is_empty() { 3000 } else { 2500 };
    timeout(Duration::from_millis(ms), async {
        let stream = connect_peer(host, port, bind).await.ok()?;
        let path = SocketPath::from_stream(&stream);
        rtsp_response(stream, host, port, channel).await.ok()?.then_some(path)
    }).await.ok().flatten()
}

async fn rtsp_response(mut stream: TcpStream, host: &str, port: u16, channel: &str) -> Result<bool> {
    const LIMIT: usize = 16_384;
    let (verb, accept) = if channel.is_empty() {
        ("OPTIONS", "")
    } else { ("DESCRIBE", "Accept: application/sdp\r\n") };
    let req = format!("{verb} rtsp://{host}:{port}/{channel} RTSP/1.0\r\nCSeq: 1\r\n{accept}\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut bytes = Vec::with_capacity(1024);
    let mut chunk = [0; 1024];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 { return Ok(false); }
        let prev = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(pos) = bytes[prev..].windows(4).position(|w| w == b"\r\n\r\n") {
            if prev + pos > LIMIT { return Ok(false); }
            let Some(status) = bytes.strip_prefix(b"RTSP/1.0 ") else { return Ok(false) };
            return Ok(status.len() >= 4
                && status[..3].iter().all(u8::is_ascii_digit)
                && (status[3] == b' ' || status[3..].starts_with(b"\r\n"))
                && (channel.is_empty() || &status[..3] == b"200"));
        }
        if bytes.len() > LIMIT + 3 { return Ok(false); }
    }
}

/// Probe sequentially, at most two paths per cycle, and keep a working path.
/// A failure cycle advances to the next adapter without dropping the live push.
pub(super) async fn probe_routes(host: &str, port: u16, routes: &[Route], prior: Option<&Probe>) -> Probe {
    let remembered = prior.and_then(|sample| sample.next);
    let first = if routes.contains(&remembered) { remembered } else { routes.first().copied().flatten() };
    let second = next(routes, first);
    for bind in [first, second] {
        if let Some(path) = checked_path(host, port, "", bind).await {
            return Probe { reachable: true, next: bind, bound: bind, path };
        }
        if first == second { break; }
    }
    Probe {
        reachable: false,
        next: next(routes, second),
        bound: prior.map(|p| p.bound).filter(|v| routes.contains(v)).unwrap_or(first),
        path: SocketPath::default(),
    }
}

/// PuTTY does not expose a compatible per-destination source address
/// option. Keep this loopback-only forwarder scoped to its exact peer.
pub(super) struct Bridge {
    pub port: u16,
    task: JoinHandle<()>,
}

impl Bridge {
    pub async fn open(host: String, port: u16, bind: Ipv4Addr) -> Result<Self> {
        ensure!(valid_host(&host) && port > 0, "Некорректный адрес сервера");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let listen_port = listener.local_addr()?.port();
        let task = tokio::spawn(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept(), if active.len() < 4 => {
                        let Ok((mut local, source)) = accepted else { break };
                        if !source.ip().is_loopback() { continue; }
                        let host = host.clone();
                        active.spawn(async move {
                            let Ok(Ok(mut peer)) = timeout(Duration::from_secs(8),
                                connect_peer(&host, port, Some(bind))).await else { return };
                            let _ = local.set_nodelay(true);
                            let _ = peer.set_nodelay(true);
                            let _ = tokio::io::copy_bidirectional(&mut local, &mut peer).await;
                        });
                    }
                    _ = active.join_next(), if !active.is_empty() => {}
                }
            }
        });
        Ok(Self { port: listen_port, task })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) { self.task.abort(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_evidence_requires_a_single_real_source(){
        let a=Ipv4Addr::new(192,168,0,2);
        let b=Ipv4Addr::new(198,18,0,8);
        assert_eq!(unambiguous_source([(Ipv4Addr::UNSPECIFIED,7),(Ipv4Addr::LOCALHOST,5)]),None);
        assert_eq!(unambiguous_source([(a,43000),(a,43001)]),Some(a));
        assert_eq!(unambiguous_source([(a,43000),(b,43001)]),None);
        assert_eq!(tunnel_source(0,7844,false),None);
    }

    #[cfg(target_os="linux")]
    #[test]
    fn linux_connector_matches_its_own_real_tcp_and_udp_ports(){
        use std::{net::{TcpListener,TcpStream,UdpSocket},process};
        let listener=TcpListener::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
        let peer=listener.local_addr().unwrap();
        let tcp=TcpStream::connect(peer).unwrap();
        let _hold=listener.accept().unwrap();
        let local=(Ipv4Addr::LOCALHOST,tcp.local_addr().unwrap().port());
        assert!(linux_endpoints(process::id(),peer.port(),false).contains(&local));
        assert!(!linux_endpoints(process::id(),peer.port()-1,false).contains(&local));
        let udp=UdpSocket::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
        udp.connect(peer).unwrap();
        let local=(Ipv4Addr::LOCALHOST,udp.local_addr().unwrap().port());
        assert!(linux_endpoints(process::id(),peer.port(),true).contains(&local));
        assert!(linux_endpoints(0,peer.port(),true).is_empty());
    }

    fn nic(name: &str, address: [u8; 4], ms: u32) -> Adapter {
        let address = Ipv4Addr::from(address);
        Adapter {
            name: name.into(), address, vpn: vpn_interface(name, address),
            online: ms != 0, rtt_ms: ms,
        }
    }

    #[test]
    fn system_first_then_eligible_adapters_and_dhcp_renewal() {
        let slow = nic("LAN", [192, 168, 1, 4], 150);
        let fast = nic("Wi-Fi", [10, 0, 0, 2], 20);
        let cards = vec![slow.clone(), nic("tun0", [10, 44, 1, 2], 2),
            nic("virtual", [198, 18, 1, 2], 3), fast.clone(), fast.clone()];
        let order = routes(&json!({"routeAuto":true}), &cards);
        assert_eq!(order, vec![None, Some(fast.address), Some(slow.address)]);
        assert_eq!(next(&order, Some(slow.address)), None);
        assert_eq!(routes(&json!({}), &cards), vec![None]);
        let config = json!({"routeAuto":false, "remoteBindName":"LAN", "remoteBindAddress":"192.168.1.3"});
        assert_eq!(routes(&config, &cards), vec![Some(slow.address)]);
        assert_eq!(routes(&config, &cards[1..]), vec![None]);
        let links = lan_links(&json!({"directAccess":true}), &cards, 8554);
        assert_eq!(links["direct"]["local"], "rtspt://192.168.1.4:8554/live");
        assert_eq!(links["lanUrls"].as_array().unwrap().len(), 2);
        assert_eq!(lan_links(&json!({}), &cards, 8554)["lanUrls"], json!([]));
    }

    async fn fixture(channel: &str, response: Vec<u8>) -> bool {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let method = if channel.is_empty() { "OPTIONS" } else { "DESCRIBE" };
        let accept = if channel.is_empty() { "" } else { "Accept: application/sdp\r\n" };
        // Consume headers as well as the request line. Closing a Windows
        // socket with unread bytes can reset it before the last reply byte.
        let expected = format!("{method} rtsp://127.0.0.1:{port}/{channel} RTSP/1.0\r\nCSeq: 1\r\n{accept}\r\n");
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8;expected.len()];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request,expected.as_bytes());
            let split = response.len().saturating_sub(1);
            let _ = stream.write_all(&response[..split]).await;
            tokio::task::yield_now().await;
            let _ = stream.write_all(&response[split..]).await;
        });
        let result = probe_channel("127.0.0.1", port, channel, Some(Ipv4Addr::LOCALHOST)).await;
        timeout(Duration::from_secs(4),peer).await.unwrap().unwrap();
        result
    }

    #[tokio::test]
    async fn accepting_tcp_is_not_rtsp_and_the_working_spare_is_reused() -> Result<()> {
        let ip = Ipv4Addr::LOCALHOST;
        let listener = TcpListener::bind((ip,0)).await?;
        let port = listener.local_addr()?.port();
        let peer = tokio::spawn(async move {
            for protocol in ["HTTP/1.1","RTSP/1.0","RTSP/1.0"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut verb = [0;8];
                socket.read_exact(&mut verb).await.unwrap();
                assert_eq!(&verb,b"OPTIONS ");
                let mut tail = Vec::new();
                while !tail.ends_with(b"\r\n\r\n") && tail.len() < 512 {
                    if socket.read_buf(&mut tail).await.unwrap() == 0 { break; }
                }
                socket.write_all(format!("{protocol} 200 OK\r\nCSeq: 1\r\n\r\n").as_bytes()).await.unwrap();
            }
        });
        let routes = [None,Some(ip)];
        let fallback = probe_routes("127.0.0.1",port,&routes,None).await;
        assert!(fallback.reachable);
        assert_eq!(fallback.bound,Some(ip));
        assert_eq!(fallback.path.source,Some(ip));
        let kept = probe_routes("127.0.0.1",port,&routes,Some(&fallback)).await;
        assert_eq!(kept,fallback);
        timeout(Duration::from_secs(2),peer).await??;
        Ok(())
    }

    #[tokio::test]
    async fn requires_complete_rtsp_headers_and_describe_success() {
        assert!(fixture(&"studio-".repeat(45), b"RTSP/1.0 200 OK\r\n\r\n".to_vec()).await);
        assert!(!valid_channel(&"a".repeat(1025)));
        assert!(!valid_channel("channel\r\nheader"));
        assert!(fixture("", b"RTSP/1.0 401 Unauthorized\r\n\r\n".to_vec()).await);
        assert!(fixture("live", b"RTSP/1.0 200 OK\r\n\r\n".to_vec()).await);
        assert!(!fixture("live", b"RTSP/1.0 404 Missing\r\n\r\n".to_vec()).await);
        assert!(!fixture("live", b"RTSP/1.0 200 OK\r\n".to_vec()).await);
        assert!(!fixture("", b"HTTP/1.1 200 OK\r\n\r\n".to_vec()).await);
        assert!(!fixture("", vec![b'x'; 17_000]).await);
    }

    #[tokio::test]
    async fn bridge_forwards_only_to_configured_peer_and_both_directions() {
        let addr = Ipv4Addr::LOCALHOST;
        let server = TcpListener::bind((addr, 0)).await.unwrap();
        let bridge = Bridge::open(addr.to_string(), server.local_addr().unwrap().port(), addr).await.unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut req = [0u8; 4];
            stream.read_exact(&mut req).await.unwrap();
            assert_eq!(req, *b"ping");
            stream.write_all(b"pong").await.unwrap();
        });
        let mut stream = TcpStream::connect((addr, bridge.port)).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"pong");
        peer.await.unwrap();
    }
}
