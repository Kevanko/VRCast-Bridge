use std::ffi::c_void;
use std::mem::{offset_of, size_of, size_of_val};
use std::net::Ipv4Addr;
use std::slice;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, MIB_UDPROW_OWNER_PID, MIB_UDPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_CONNECTIONS, UDP_TABLE_OWNER_PID,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;

/// Local IPv4 endpoints for a running, app-owned tunnel child. UDP reports bound
/// endpoints, which may have a wildcard address and are independent of `destination`.
pub(super) fn windows(pid: u32, destination: u16, udp: bool) -> Vec<(Ipv4Addr, u16)> {
    if pid == 0 || (!udp && destination == 0) {
        return Vec::new();
    }

    let mut sockets: Vec<_> = if udp {
        let Some(table) = snapshot(|table, size| {
            // SAFETY: snapshot supplies a writable, aligned buffer and its size.
            unsafe {
                GetExtendedUdpTable(table, size, 0, u32::from(AF_INET), UDP_TABLE_OWNER_PID, 0)
            }
        }) else {
            return Vec::new();
        };
        // SAFETY: UDP_TABLE_OWNER_PID with AF_INET returns the corresponding SDK layout.
        let rows = unsafe {
            rows::<MIB_UDPROW_OWNER_PID>(&table, offset_of!(MIB_UDPTABLE_OWNER_PID, table))
        };
        rows.iter()
            .filter(|row| row.dwOwningPid == pid)
            .map(|row| endpoint(row.dwLocalAddr, row.dwLocalPort))
            .collect()
    } else {
        let Some(table) = snapshot(|table, size| {
            // SAFETY: snapshot supplies a writable, aligned buffer and its size.
            unsafe {
                GetExtendedTcpTable(
                    table,
                    size,
                    0,
                    u32::from(AF_INET),
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            }
        }) else {
            return Vec::new();
        };
        // SAFETY: TCP_TABLE_OWNER_PID_CONNECTIONS with AF_INET returns the SDK layout.
        let rows = unsafe {
            rows::<MIB_TCPROW_OWNER_PID>(&table, offset_of!(MIB_TCPTABLE_OWNER_PID, table))
        };
        rows.iter()
            .filter(|row| {
                row.dwOwningPid == pid
                    && row.dwState == MIB_TCP_STATE_ESTAB as u32
                    && port(row.dwRemotePort) == destination
            })
            .map(|row| endpoint(row.dwLocalAddr, row.dwLocalPort))
            .collect()
    };
    sockets.retain(|&(_, port)| port != 0);
    sockets.sort_unstable();
    sockets.dedup();
    sockets
}

fn endpoint(address: u32, raw_port: u32) -> (Ipv4Addr, u16) {
    (Ipv4Addr::from(address.to_ne_bytes()), port(raw_port))
}

fn port(raw: u32) -> u16 {
    u16::from_be(raw as u16)
}

fn snapshot(query: impl Fn(*mut c_void, *mut u32) -> u32) -> Option<Vec<u32>> {
    const MAX_TABLE_BYTES: u32 = 4 * 1024 * 1024;
    let mut size = 4096;
    for _ in 0..4 {
        if size > MAX_TABLE_BYTES {
            return None;
        }
        let words = (size as usize).div_ceil(size_of::<u32>());
        let mut table = Vec::<u32>::new();
        table.try_reserve_exact(words).ok()?;
        table.resize(words, 0);
        let available = (words * size_of::<u32>()) as u32;
        size = available;
        match query(table.as_mut_ptr().cast(), &mut size) {
            NO_ERROR if size <= available => {
                table.truncate(size as usize / size_of::<u32>());
                return Some(table);
            }
            // Entries can arrive between calls.
            ERROR_INSUFFICIENT_BUFFER if size > available => {}
            _ => return None,
        }
    }
    None
}

/// The caller must pass the matching SDK row type (containing only u32 fields)
/// and table member offset for the queried DWORD-aligned table.
unsafe fn rows<Row>(table: &[u32], offset: usize) -> &[Row] {
    let (Some(&count), Some(bytes)) = (table.first(), size_of_val(table).checked_sub(offset))
    else {
        return &[];
    };
    let count = count as usize;
    if count > bytes / size_of::<Row>() {
        return &[];
    }
    // SAFETY: The offset and rows are within the initialized buffer. The caller
    // supplies the matching and aligned SDK layout, whose fields accept any bits.
    unsafe { slice::from_raw_parts(table.as_ptr().cast::<u8>().add(offset).cast(), count) }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::process;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::time::{sleep, timeout};

    use super::*;

    const LOOPBACK: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn local(addr: SocketAddr) -> (Ipv4Addr, u16) {
        let SocketAddr::V4(addr) = addr else {
            panic!("expected an IPv4 loopback endpoint");
        };
        (*addr.ip(), addr.port())
    }

    async fn wait_for_socket(
        destination: u16,
        udp: bool,
        expected: (Ipv4Addr, u16),
    ) -> Vec<(Ipv4Addr, u16)> {
        loop {
            let sockets = windows(process::id(), destination, udp);
            if sockets.contains(&expected) {
                return sockets;
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn finds_own_established_tcp_for_the_requested_destination_port() {
        timeout(TEST_TIMEOUT, async {
            let listener = TcpListener::bind(LOOPBACK).await.unwrap();
            let other_listener = TcpListener::bind(LOOPBACK).await.unwrap();
            let destination = listener.local_addr().unwrap();
            let other_destination = other_listener.local_addr().unwrap();
            let mut client = TcpStream::connect(destination).await.unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            let other_client = TcpStream::connect(other_destination).await.unwrap();
            let (_other_peer, _) = other_listener.accept().await.unwrap();

            client.write_all(b"vrc").await.unwrap();
            let mut received = [0; 3];
            peer.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"vrc");

            let expected = local(client.local_addr().unwrap());
            let unrelated = local(other_client.local_addr().unwrap());
            assert_eq!(
                wait_for_socket(destination.port(), false, expected).await,
                vec![expected]
            );
            assert_eq!(
                wait_for_socket(other_destination.port(), false, unrelated).await,
                vec![unrelated]
            );
            assert!(!windows(u32::MAX, destination.port(), false).contains(&expected));
        })
        .await
        .expect("Windows did not report both own TCP loopback connections in time");
    }

    #[tokio::test]
    async fn finds_own_udp_source_port_by_pid() {
        timeout(TEST_TIMEOUT, async {
            let sender = UdpSocket::bind(LOOPBACK).await.unwrap();
            let receiver = UdpSocket::bind(LOOPBACK).await.unwrap();
            let destination = receiver.local_addr().unwrap();
            sender.connect(destination).await.unwrap();
            sender.send(b"vrc").await.unwrap();
            let mut received = [0; 3];
            let (len, source) = receiver.recv_from(&mut received).await.unwrap();
            assert_eq!(&received[..len], b"vrc");
            assert_eq!(source, sender.local_addr().unwrap());

            let expected = local(source);
            wait_for_socket(destination.port(), true, expected).await;
            assert!(!windows(u32::MAX, destination.port(), true).contains(&expected));
        })
        .await
        .expect("Windows did not report this process's UDP loopback source port in time");
    }
}
