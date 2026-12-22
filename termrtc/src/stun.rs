//! Copied from streamer/src/p2p/stun.rs (same repo) so the terminal
//! helper gathers ICE candidates exactly like remote-desktop P2P;
//! Linux interface enumeration added (streamer had no Linux build).

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];
const STUN_MAGIC: u32 = 0x2112_A442;

pub(crate) fn select_local_ipv4() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    // No packet is sent; the OS selects the egress interface for this destination.
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

fn is_usable_host_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !ip.is_multicast()
}

#[cfg(target_os = "windows")]
pub(crate) fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibIpAddrRow {
        dw_addr: u32,
        dw_index: u32,
        dw_mask: u32,
        dw_bcast_addr: u32,
        dw_reasm_size: u32,
        unused1: u16,
        w_type: u16,
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetIpAddrTable(p_ip_addr_table: *mut u8, pdw_size: *mut u32, b_order: i32) -> u32;
    }

    let mut size: u32 = 0;
    unsafe {
        GetIpAddrTable(std::ptr::null_mut(), &mut size, 0);
    }
    if size == 0 || size > 64 * 1024 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe { GetIpAddrTable(buf.as_mut_ptr(), &mut size, 0) };
    if rc != 0 || buf.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = std::mem::size_of::<MibIpAddrRow>();
    let mut out = Vec::new();
    for i in 0..count {
        let off = 4 + i * row_size;
        if off + row_size > buf.len() {
            break;
        }
        let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const MibIpAddrRow) };
        let ip = Ipv4Addr::from(row.dw_addr.to_ne_bytes());
        if is_usable_host_ipv4(ip) {
            let addr = IpAddr::V4(ip);
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
pub(crate) fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    use std::ffi::CStr;
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let sa_family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if sa_family == libc::AF_INET {
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
                if !name.starts_with("lo") {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                    if is_usable_host_ipv4(ip) {
                        let addr = IpAddr::V4(ip);
                        if !out.contains(&addr) {
                            out.push(addr);
                        }
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(target_os = "linux")]
pub(crate) fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    use std::ffi::CStr;
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let sa_family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if sa_family == libc::AF_INET {
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
                if !name.starts_with("lo") {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                    if is_usable_host_ipv4(ip) {
                        let addr = IpAddr::V4(ip);
                        if !out.contains(&addr) {
                            out.push(addr);
                        }
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub(crate) fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    Vec::new()
}

pub(crate) fn discover_stun_srflx(socket: &UdpSocket) -> Option<SocketAddr> {
    let old_timeout = socket.read_timeout().ok().flatten();
    let mut tid = [0u8; 12];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, b) in tid.iter_mut().enumerate() {
        *b = ((nanos >> ((i % 8) * 8)) as u8).wrapping_add((i as u8).wrapping_mul(37));
    }
    let req = build_stun_binding_request(&tid);

    // Send binding requests to all STUN servers concurrently and take the
    // first valid response (faster answer latency + better reachability).
    let mut sent = 0usize;
    for server in STUN_SERVERS {
        let Ok(addrs) = server.to_socket_addrs() else {
            continue;
        };
        if let Some(addr) = addrs.into_iter().find(|a| a.is_ipv4()) {
            if socket.send_to(&req, addr).is_ok() {
                sent += 1;
            }
        }
    }
    if sent == 0 {
        let _ = socket.set_read_timeout(old_timeout);
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(900);
    let mut buf = [0u8; 512];
    let mut found = None;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = socket.set_read_timeout(Some(rem.min(Duration::from_millis(250))));
        match socket.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(mapped) = parse_stun_binding_response(&buf[..n], &tid) {
                    found = Some(mapped);
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }
    let _ = socket.set_read_timeout(old_timeout);
    found
}

pub fn build_stun_binding_request(tid: &[u8; 12]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
    out[2..4].copy_from_slice(&0u16.to_be_bytes()); // length = 0
    out[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
    out[8..20].copy_from_slice(tid);
    out
}

pub fn parse_stun_binding_response(pkt: &[u8], expected_tid: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let magic = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != 0x0101 || magic != STUN_MAGIC || &pkt[8..20] != expected_tid {
        return None;
    }
    let end = (20 + msg_len).min(pkt.len());
    let mut i = 20;
    let mut fallback_mapped = None;
    while i + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[i], pkt[i + 1]]);
        let attr_len = u16::from_be_bytes([pkt[i + 2], pkt[i + 3]]) as usize;
        let val_start = i + 4;
        let val_end = val_start + attr_len;
        if val_end > end {
            break;
        }
        let val = &pkt[val_start..val_end];
        if attr_type == 0x0020 && val.len() >= 8 && val[1] == 0x01 {
            // XOR-MAPPED-ADDRESS (IPv4)
            let port = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC >> 16) as u16);
            let mb = STUN_MAGIC.to_be_bytes();
            let ip = Ipv4Addr::new(val[4] ^ mb[0], val[5] ^ mb[1], val[6] ^ mb[2], val[7] ^ mb[3]);
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        if attr_type == 0x0001 && val.len() >= 8 && val[1] == 0x01 {
            // MAPPED-ADDRESS (IPv4)
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            fallback_mapped = Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        i = val_end + ((4 - (attr_len % 4)) % 4);
    }
    fallback_mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_xor_mapped_ipv4() {
        let tid = [1u8; 12];
        let mut pkt = [0u8; 32];
        pkt[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
        pkt[2..4].copy_from_slice(&12u16.to_be_bytes());
        pkt[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
        pkt[8..20].copy_from_slice(&tid);
        pkt[20..22].copy_from_slice(&0x0020u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&8u16.to_be_bytes());
        pkt[24] = 0;
        pkt[25] = 1;
        let port = 54321u16 ^ ((STUN_MAGIC >> 16) as u16);
        pkt[26..28].copy_from_slice(&port.to_be_bytes());
        let mb = STUN_MAGIC.to_be_bytes();
        let ip = [192u8, 0, 2, 42];
        for j in 0..4 {
            pkt[28 + j] = ip[j] ^ mb[j];
        }
        let parsed = parse_stun_binding_response(&pkt, &tid).unwrap();
        assert_eq!(parsed, "192.0.2.42:54321".parse().unwrap());
    }
}
