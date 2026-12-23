//! Control channel: JSON lines on stdin, status JSON lines on stdout.

use crate::input::InputEvent;
use serde::Deserialize;
use std::io::BufRead;
use std::sync::mpsc;

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Lag {
        ms: u32,
    },
    Set {
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
        max_width: Option<u32>,
        // Trusted mode/capability update from gateway via agent.
        // Never accepted from the browser DataChannel.
        mode: Option<String>,
        capability: Option<String>,
    },
    Input {
        events: Vec<InputEvent>,
    },
    WebrtcOffer {
        sdp: String,
    },
    Privacy {
        enabled: bool,
    },
    Stop,
}

pub fn status(json: serde_json::Value) {
    println!("{json}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

pub fn spawn_stdin(tx: mpsc::Sender<Command>) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match lock.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Command>(&line) {
                        Ok(cmd) => {
                            if tx.send(cmd).is_err() {
                                break;
                            }
                        }
                        Err(e) => eprintln!("bad command: {e}"),
                    }
                }
                Err(e) => {
                    eprintln!("stdin read error: {e}");
                    break;
                }
            }
        }
        let _ = tx.send(Command::Stop);
    });
}
