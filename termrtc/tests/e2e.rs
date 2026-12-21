//! End-to-end: a str0m offerer (standing in for the browser) talks to
//! the termrtc binary over loopback UDP; terminal bytes must flow both
//! ways and echo latency is measured.

use std::io::{BufRead, BufReader, Write};
use std::net::UdpSocket;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine;
use str0m::change::SdpAnswer;
use str0m::crypto::from_feature_flags;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    events: mpsc::Receiver<serde_json::Value>,
}

fn spawn_helper() -> Helper {
    let mut child = Command::new(env!("CARGO_BIN_EXE_termrtc"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn termrtc");
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    Helper { child, stdin, events: rx }
}

impl Helper {
    fn send(&mut self, v: serde_json::Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }
    fn wait_event(&self, name: &str, timeout: Duration) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            let v = self
                .events
                .recv_timeout(remain)
                .unwrap_or_else(|_| panic!("timed out waiting for {name}"));
            if v.get("event").and_then(|e| e.as_str()) == Some(name) {
                return v;
            }
        }
    }
}

#[test]
fn datachannel_echo_roundtrip() {
    from_feature_flags().install_process_default();

    // Browser stand-in: str0m offerer with a "terminal" DataChannel.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let local_addr = socket.local_addr().unwrap();
    let mut rtc = RtcConfig::new().clear_codecs().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_addr, "udp").unwrap());
    let mut change = rtc.sdp_api();
    let dc_id = change.add_channel("terminal".to_string());
    let (offer, pending) = change.apply().expect("create offer");

    let mut helper = spawn_helper();
    helper.send(serde_json::json!({
        "cmd": "offer", "sdp": offer.to_sdp_string(),
    }));
    let answer = helper.wait_event("answer", Duration::from_secs(10));
    let answer_sdp = answer["sdp"].as_str().expect("answer sdp").to_string();
    rtc.sdp_api()
        .accept_answer(
            pending,
            SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer"),
        )
        .expect("accept answer");

    // Echo loop on the helper side: whatever the browser sends comes
    // back as PTY output, like a shell echoing keystrokes.
    let mut dc_open = false;
    let mut sent_at: Option<Instant> = None;
    let mut rtt_ms: Option<f64> = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut buf = vec![0u8; 2048];

    while Instant::now() < deadline && rtt_ms.is_none() {
        // Helper -> us: forward input events back as output.
        while let Ok(v) = helper.events.try_recv() {
            match v.get("event").and_then(|e| e.as_str()) {
                Some("data") => {
                    let data = v["data"].as_str().unwrap_or("").to_string();
                    helper.send(serde_json::json!({"cmd": "data", "data": data}));
                }
                Some("error") => panic!("helper error: {v}"),
                _ => {}
            }
        }

        let timeout_at = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => {
                    let _ = socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(Event::ChannelOpen(id, _))) if id == dc_id => {
                    dc_open = true;
                    if let Some(mut ch) = rtc.channel(dc_id) {
                        ch.write(true, b"echo-ping").unwrap();
                        sent_at = Some(Instant::now());
                    }
                }
                Ok(Output::Event(Event::ChannelData(cd))) => {
                    assert_eq!(&cd.data[..], b"echo-ping");
                    rtt_ms = Some(
                        sent_at.unwrap().elapsed().as_secs_f64() * 1000.0,
                    );
                }
                Ok(Output::Event(_)) => {}
                Err(e) => panic!("poll_output: {e}"),
            }
        };

        let now = Instant::now();
        let wait = timeout_at
            .saturating_duration_since(now)
            .min(Duration::from_millis(10));
        if wait.is_zero() {
            let _ = rtc.handle_input(Input::Timeout(now));
            continue;
        }
        socket.set_read_timeout(Some(wait)).unwrap();
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                if let Ok(contents) = (&buf[..n]).try_into() {
                    let _ = rtc.handle_input(Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local_addr,
                            contents,
                        },
                    ));
                }
            }
            Err(_) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }
    }

    assert!(dc_open, "datachannel never opened");
    let rtt = rtt_ms.expect("echo never came back");
    eprintln!("termrtc loopback echo RTT: {rtt:.2} ms");
    assert!(rtt < 1000.0, "echo RTT absurd: {rtt} ms");

    // Large output chunking: 200 KiB must arrive intact.
    let big = vec![b'x'; 200 * 1024];
    helper.send(serde_json::json!({"cmd": "data", "data": b64(&big)}));
    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);
    while received < big.len() && Instant::now() < deadline {
        let timeout_at = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => {
                    let _ = socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(Event::ChannelData(cd))) => {
                    assert!(cd.data.iter().all(|b| *b == b'x'));
                    received += cd.data.len();
                }
                Ok(Output::Event(_)) => {}
                Err(e) => panic!("poll_output: {e}"),
            }
        };
        let now = Instant::now();
        let wait = timeout_at
            .saturating_duration_since(now)
            .min(Duration::from_millis(10));
        if wait.is_zero() {
            let _ = rtc.handle_input(Input::Timeout(now));
            continue;
        }
        socket.set_read_timeout(Some(wait)).unwrap();
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                if let Ok(contents) = (&buf[..n]).try_into() {
                    let _ = rtc.handle_input(Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local_addr,
                            contents,
                        },
                    ));
                }
            }
            Err(_) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }
    }
    assert_eq!(received, big.len(), "large output truncated");

    helper.send(serde_json::json!({"cmd": "close"}));
    let _ = helper.child.wait();
}
