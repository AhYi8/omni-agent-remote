//! termrtc: WebRTC DataChannel bridge for the web terminal.
//!
//! The agent (agent.py / agent.ps1) owns the PTY; this helper only moves
//! terminal bytes between a browser DataChannel and the agent over
//! stdin/stdout JSON lines, mirroring how streamer.exe is driven:
//!
//!   stdin:  {"cmd":"offer","sdp":"..."}   browser SDP offer (via gateway)
//!           {"cmd":"data","data":"<b64>"} PTY output -> browser
//!           {"cmd":"close"}               shut down
//!   stdout: {"event":"answer","sdp":"..."}
//!           {"event":"error","error":"..."}
//!           {"event":"open"}              DataChannel usable
//!           {"event":"data","data":"<b64>"} browser input -> PTY
//!           {"event":"state","state":"connected"|"disconnected"}
//!           {"event":"closed"}
//!
//! One process serves one terminal session and exits on stdin EOF, on
//! "close", or when the peer disconnects. Any failure is non-fatal for
//! the caller: the agent falls back to the gateway relay path.
//! ICE gathering matches streamer P2P (vanilla ICE, host + STUN srflx
//! candidates embedded in the answer, no trickle).

mod stun;

use std::collections::VecDeque;
use std::io::{BufRead, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine;
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::from_feature_flags;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use stun::{discover_stun_srflx, enumerate_local_ipv4s, select_local_ipv4};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DC_LABEL: &str = "terminal";
const DC_CHUNK: usize = 16 * 1024;
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

enum Cmd {
    Offer(String),
    Data(Vec<u8>),
    Close,
}

fn emit(v: serde_json::Value) {
    println!("{v}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn stdin_loop(tx: mpsc::Sender<Cmd>) {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let cmd = match v.get("cmd").and_then(|c| c.as_str()) {
            Some("offer") => v
                .get("sdp")
                .and_then(|s| s.as_str())
                .map(|s| Cmd::Offer(s.to_string())),
            Some("data") => v
                .get("data")
                .and_then(|s| s.as_str())
                .and_then(|s| {
                    base64::engine::general_purpose::STANDARD.decode(s).ok()
                })
                .map(Cmd::Data),
            Some("close") => Some(Cmd::Close),
            _ => None,
        };
        match cmd {
            Some(c) => {
                if tx.send(c).is_err() {
                    return;
                }
            }
            None => continue,
        }
    }
    let _ = tx.send(Cmd::Close);
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    dc_id: Option<ChannelId>,
    connected: bool,
    offered_at: Instant,
}

fn create_session(offer_sdp: &str) -> anyhow::Result<(Session, String)> {
    let offer = SdpOffer::from_sdp_string(offer_sdp)
        .map_err(|e| anyhow::anyhow!("bad SDP offer: {e}"))?;

    // Optional fixed bind port + extra host candidates for NAT setups
    // where the helper cannot see its reachable address (e.g. Docker
    // bridge container: publish TERMRTC_BIND_PORT/udp on the host and
    // inject the host LAN address via TERMRTC_EXTRA_CANDIDATES).
    let bind_port: u16 = std::env::var("TERMRTC_BIND_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let socket = UdpSocket::bind(("0.0.0.0", bind_port))
        .or_else(|_| UdpSocket::bind("0.0.0.0:0"))?;
    let port = socket.local_addr()?.port();
    let local_ips = enumerate_local_ipv4s();
    let primary_ip = select_local_ipv4()
        .or_else(|| local_ips.first().copied())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let local_addr = SocketAddr::new(primary_ip, port);

    // DataChannel only: no codecs needed.
    let mut rtc = RtcConfig::new().clear_codecs().build(Instant::now());

    let mut added_ips = Vec::new();
    for ip in std::iter::once(primary_ip).chain(local_ips.into_iter()) {
        if added_ips.contains(&ip) {
            continue;
        }
        added_ips.push(ip);
        let addr = SocketAddr::new(ip, port);
        if let Ok(host) = Candidate::host(addr, "udp") {
            rtc.add_local_candidate(host);
        }
    }
    if let Ok(extra) = std::env::var("TERMRTC_EXTRA_CANDIDATES") {
        for part in extra.split(',') {
            if let Ok(addr) = part.trim().parse::<SocketAddr>() {
                if let Ok(cand) = Candidate::host(addr, "udp") {
                    rtc.add_local_candidate(cand);
                    emit(serde_json::json!({"event":"diag","message":format!("extra candidate {addr}")}));
                }
            }
        }
    }
    emit(serde_json::json!({"event":"diag","message":format!("host candidates={added_ips:?} port={port}")}));
    if let Some(srflx) = discover_stun_srflx(&socket) {
        emit(serde_json::json!({"event":"diag","message":format!("stun srflx={srflx} base={local_addr}")}));
        if let Ok(cand) = Candidate::server_reflexive(srflx, local_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
    } else {
        emit(serde_json::json!({"event":"diag","message":"stun discovery failed; host candidates only"}));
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
            dc_id: None,
            connected: false,
            offered_at: Instant::now(),
        },
        answer.to_sdp_string(),
    ))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("termrtc {VERSION}");
        return;
    }
    from_feature_flags().install_process_default();

    let (tx, rx) = mpsc::channel::<Cmd>();
    std::thread::Builder::new()
        .name("termrtc-stdin".into())
        .spawn(move || stdin_loop(tx))
        .expect("spawn stdin thread");

    let mut session: Option<Session> = None;
    let mut out_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut queued_bytes = 0usize;
    let mut buf = vec![0u8; 2048];

    'outer: loop {
        // Drain stdin commands without blocking the RTC loop.
        loop {
            match rx.try_recv() {
                Ok(Cmd::Offer(sdp)) => match create_session(&sdp) {
                    Ok((sess, answer)) => {
                        session = Some(sess);
                        emit(serde_json::json!({
                            "event": "answer", "sdp": answer,
                        }));
                    }
                    Err(e) => {
                        emit(serde_json::json!({
                            "event": "error", "error": format!("{e:#}"),
                        }));
                        break 'outer;
                    }
                },
                Ok(Cmd::Data(data)) => {
                    if queued_bytes + data.len() > MAX_QUEUED_BYTES {
                        // Browser is not keeping up; drop oldest output
                        // rather than growing without bound (same policy
                        // as the gateway relay limiter).
                        while queued_bytes + data.len() > MAX_QUEUED_BYTES {
                            match out_queue.pop_front() {
                                Some(old) => queued_bytes -= old.len(),
                                None => break,
                            }
                        }
                    }
                    queued_bytes += data.len();
                    out_queue.push_back(data);
                }
                Ok(Cmd::Close) => break 'outer,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break 'outer,
            }
        }

        let Some(sess) = session.as_mut() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };

        if !sess.connected && sess.offered_at.elapsed() > CONNECT_TIMEOUT {
            emit(serde_json::json!({
                "event": "error", "error": "p2p connect timed out",
            }));
            break;
        }

        // Flush queued PTY output into the DataChannel.
        if let Some(id) = sess.dc_id {
            while let Some(front) = out_queue.front() {
                let Some(mut ch) = sess.rtc.channel(id) else { break };
                if ch.buffered_amount() > MAX_QUEUED_BYTES {
                    break;
                }
                let chunk_len = front.len().min(DC_CHUNK);
                let chunk: Vec<u8> = front[..chunk_len].to_vec();
                match ch.write(true, &chunk) {
                    // Ok(false): SCTP send buffer full, chunk NOT
                    // queued; keep it and retry next loop turn.
                    Ok(false) => break,
                    Ok(true) => {
                        let rest = out_queue.pop_front().unwrap();
                        queued_bytes -= rest.len();
                        if rest.len() > chunk_len {
                            let tail = rest[chunk_len..].to_vec();
                            queued_bytes += tail.len();
                            out_queue.push_front(tail);
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        // Poll str0m outputs until Timeout.
        let mut dead = false;
        let deadline = loop {
            match sess.rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => {
                    let _ = sess.socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(state) => match state {
                        IceConnectionState::Connected
                        | IceConnectionState::Completed => {
                            if !sess.connected {
                                sess.connected = true;
                                emit(serde_json::json!({
                                    "event": "state", "state": "connected",
                                }));
                            }
                        }
                        IceConnectionState::Disconnected => {
                            emit(serde_json::json!({
                                "event": "state", "state": "disconnected",
                            }));
                            dead = true;
                        }
                        _ => {}
                    },
                    Event::ChannelOpen(id, label) => {
                        if label == DC_LABEL {
                            sess.dc_id = Some(id);
                            emit(serde_json::json!({"event": "open"}));
                        }
                    }
                    Event::ChannelData(cd) => {
                        if sess.dc_id == Some(cd.id) || sess.dc_id.is_none() {
                            let b64 = base64::engine::general_purpose::STANDARD
                                .encode(&cd.data);
                            emit(serde_json::json!({
                                "event": "data", "data": b64,
                            }));
                        }
                    }
                    Event::ChannelClose(_) => {
                        dead = true;
                    }
                    _ => {}
                },
                Err(e) => {
                    eprintln!("termrtc: poll_output error: {e}");
                    dead = true;
                    break Instant::now();
                }
            }
        };
        if dead {
            break;
        }

        let now = Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(2));
        if wait.is_zero() {
            let _ = sess.rtc.handle_input(Input::Timeout(now));
            continue;
        }

        let _ = sess.socket.set_read_timeout(Some(wait));
        let mut received_any = false;
        let mut fatal = false;
        for _ in 0..32 {
            match sess.socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    received_any = true;
                    if let Ok(contents) = (&buf[..n]).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: sess.local_addr,
                                contents,
                            },
                        );
                        if let Err(e) = sess.rtc.handle_input(input) {
                            eprintln!("termrtc: handle_input error: {e}");
                            fatal = true;
                            break;
                        }
                    }
                    let _ = sess.socket.set_nonblocking(true);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    break
                }
                Err(_) => break,
            }
        }
        if received_any {
            let _ = sess.socket.set_nonblocking(false);
        }
        if fatal {
            break;
        }
        if !received_any {
            if let Err(e) = sess.rtc.handle_input(Input::Timeout(Instant::now())) {
                eprintln!("termrtc: handle_input error: {e}");
                break;
            }
        }
    }

    emit(serde_json::json!({"event": "closed"}));
}
