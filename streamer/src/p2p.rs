//! Optional direct WebRTC P2P channel (video + DataChannel input) using str0m.
//!
//! Signaling reuses the existing gateway WSS + stdin/stdout JSON channel:
//!   Command::WebRtcOffer { sdp } -> {"event":"webrtc_answer","sdp":"..."}
//!
//! Any failure (NAT, STUN timeout, SDP error) is non-fatal: the existing
//! RTSP/MediaMTX relay path keeps running uninterrupted.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use str0m::change::SdpOffer;
use str0m::crypto::from_feature_flags;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::InputEvent;

const STUN_SERVERS: &[&str] = &["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
const STUN_MAGIC: u32 = 0x2112_A442;

enum P2pCmd {
    Offer {
        sdp: String,
        reply: mpsc::SyncSender<anyhow::Result<String>>,
    },
}

struct P2pFrame {
    data: Vec<u8>,
    pts_90k: u64,
}

#[derive(Clone)]
pub struct P2pHandle {
    cmd_tx: mpsc::Sender<P2pCmd>,
    frame_tx: mpsc::SyncSender<P2pFrame>,
}

impl P2pHandle {
    pub fn spawn(input_tx: mpsc::Sender<Vec<InputEvent>>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<P2pCmd>();
        // Bounded queue: if P2P falls behind, drop frames instead of stalling capture.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<P2pFrame>(8);
        std::thread::Builder::new()
            .name("p2p-webrtc".into())
            .spawn(move || {
                from_feature_flags().install_process_default();
                run_loop(cmd_rx, frame_rx, input_tx);
            })
            .expect("spawn p2p thread");
        Self { cmd_tx, frame_tx }
    }

    pub fn accept_offer(&self, sdp: String) -> anyhow::Result<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(P2pCmd::Offer { sdp, reply: tx })
            .map_err(|_| anyhow::anyhow!("p2p thread exited"))?;
        rx.recv_timeout(Duration::from_secs(8))
            .map_err(|_| anyhow::anyhow!("p2p answer timed out"))?
    }

    pub fn send_frame(&self, data: &[u8], pts_90k: u64) {
        let _ = self.frame_tx.try_send(P2pFrame {
            data: data.to_vec(),
            pts_90k,
        });
    }
}

fn emit(v: serde_json::Value) {
    println!("{v}");
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    video_mid: Option<Mid>,
    h264_pt: Option<Pt>,
    connected: bool,
}

fn run_loop(
    cmd_rx: mpsc::Receiver<P2pCmd>,
    frame_rx: mpsc::Receiver<P2pFrame>,
    input_tx: mpsc::Sender<Vec<InputEvent>>,
) {
    let mut session: Option<Session> = None;
    let mut buf = vec![0u8; 2048];

    loop {
        // Handle pending offers.
        match cmd_rx.try_recv() {
            Ok(P2pCmd::Offer { sdp, reply }) => {
                // Replace any previous peer cleanly.
                session = None;
                match create_session(&sdp) {
                    Ok((sess, answer)) => {
                        session = Some(sess);
                        emit(serde_json::json!({
                            "event": "p2p",
                            "state": "answering",
                        }));
                        let _ = reply.send(Ok(answer));
                    }
                    Err(e) => {
                        eprintln!("p2p: accept_offer failed: {e:#}");
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => return,
        }

        // Drain encoded frames (discard when no connected peer).
        let mut latest_frames = Vec::new();
        while let Ok(f) = frame_rx.try_recv() {
            latest_frames.push(f);
        }

        let Some(sess) = session.as_mut() else {
            // No active P2P session; sleep briefly to avoid spinning.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };

        // Write pending video frames into str0m if negotiated & connected.
        if sess.connected {
            if let (Some(mid), Some(pt)) = (sess.video_mid, sess.h264_pt) {
                for f in latest_frames {
                    let now = Instant::now();
                    let _ = sess
                        .rtc
                        .writer(mid)
                        .write(pt, now, MediaTime::from_90khz(f.pts_90k), f.data);
                }
            }
        }

        // Poll str0m outputs until Timeout.
        let mut drop_session = false;
        let deadline = loop {
            match sess.rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => {
                    let _ = sess.socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(state) => {
                        let name = match state {
                            IceConnectionState::New => "new",
                            IceConnectionState::Checking => "checking",
                            IceConnectionState::Connected => {
                                sess.connected = true;
                                "connected"
                            }
                            IceConnectionState::Completed => {
                                sess.connected = true;
                                "completed"
                            }
                            IceConnectionState::Disconnected => {
                                sess.connected = false;
                                drop_session = true;
                                "disconnected"
                            }
                        };
                        emit(serde_json::json!({
                            "event": "p2p",
                            "state": name,
                        }));
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            let pt = sess
                                .rtc
                                .writer(m.mid)
                                .payload_params()
                                .find(|p| p.spec().codec == Codec::H264)
                                .map(|p| p.pt());
                            sess.video_mid = Some(m.mid);
                            sess.h264_pt = pt;
                            eprintln!("p2p: video mid={:?} h264_pt={:?}", m.mid, pt);
                        }
                    }
                    Event::ChannelOpen(id, label) => {
                        eprintln!("p2p: datachannel open id={id:?} label={label}");
                    }
                    Event::ChannelData(cd) => {
                        if let Ok(events) = serde_json::from_slice::<Vec<InputEvent>>(&cd.data) {
                            if !events.is_empty() {
                                let _ = input_tx.send(events);
                            }
                        }
                    }
                    _ => {}
                },
                Err(e) => {
                    eprintln!("p2p: poll_output error: {e}");
                    drop_session = true;
                    break Instant::now();
                }
            }
        };

        if drop_session {
            session = None;
            continue;
        }

        let now = Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(15));
        if wait.is_zero() {
            let _ = sess.rtc.handle_input(Input::Timeout(now));
            continue;
        }

        let _ = sess.socket.set_read_timeout(Some(wait));
        buf.resize(2048, 0);
        let input = match sess.socket.recv_from(&mut buf) {
            Ok((n, source)) => match (&buf[..n]).try_into() {
                Ok(contents) => Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: sess.local_addr,
                        contents,
                    },
                ),
                Err(_) => Input::Timeout(Instant::now()),
            },
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Input::Timeout(Instant::now())
            }
            Err(_) => Input::Timeout(Instant::now()),
        };
        if let Err(e) = sess.rtc.handle_input(input) {
            eprintln!("p2p: handle_input error: {e}");
            session = None;
        }
    }
}

fn create_session(offer_sdp: &str) -> anyhow::Result<(Session, String)> {
    let offer = SdpOffer::from_sdp_string(offer_sdp)
        .map_err(|e| anyhow::anyhow!("bad SDP offer: {e}"))?;

    let socket = UdpSocket::bind("0.0.0.0:0")?;
    let port = socket.local_addr()?.port();
    let local_ip = select_local_ipv4().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let local_addr = SocketAddr::new(local_ip, port);

    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());

    if let Ok(host) = Candidate::host(local_addr, "udp") {
        rtc.add_local_candidate(host);
    }
    if let Some(srflx) = discover_stun_srflx(&socket) {
        eprintln!("p2p: stun srflx={srflx} base={local_addr}");
        if let Ok(cand) = Candidate::server_reflexive(srflx, local_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
    } else {
        eprintln!("p2p: stun discovery failed; using host candidate {local_addr}");
    }

    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| anyhow::anyhow!("accept_offer failed: {e}"))?;

    Ok((
        Session {
            rtc,
            socket,
            local_addr,
            video_mid: None,
            h264_pt: None,
            connected: false,
        },
        answer.to_sdp_string(),
    ))
}

fn select_local_ipv4() -> Option<IpAddr> {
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

fn discover_stun_srflx(socket: &UdpSocket) -> Option<SocketAddr> {
    let old_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_read_timeout(Some(Duration::from_millis(700)));
    let mut tid = [0u8; 12];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, b) in tid.iter_mut().enumerate() {
        *b = ((nanos >> ((i % 8) * 8)) as u8).wrapping_add(i as u8 * 37);
    }
    let req = build_stun_binding_request(&tid);
    let mut buf = [0u8; 512];
    let mut found = None;
    for server in STUN_SERVERS {
        let Ok(addrs) = server.to_socket_addrs() else {
            continue;
        };
        let Some(addr) = addrs.into_iter().find(|a| a.is_ipv4()) else {
            continue;
        };
        if socket.send_to(&req, addr).is_err() {
            continue;
        }
        if let Ok((n, _)) = socket.recv_from(&mut buf) {
            if let Some(mapped) = parse_stun_binding_response(&buf[..n], &tid) {
                found = Some(mapped);
                break;
            }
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
