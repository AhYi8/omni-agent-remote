//! Minimal RTSP publisher for MediaMTX: ANNOUNCE/SETUP/RECORD with
//! Digest auth, H.264 RTP (single NAL + FU-A), UDP preferred with
//! TCP-interleaved fallback (443 tunnel path uses TCP). Written
//! in-house (~300 lines) instead of pulling a full RTSP stack; the
//! wire format is RFC 2326/6184 basics only.

use anyhow::{anyhow, bail, Result};
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::time::Duration;

pub struct RtspUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub user: Option<String>,
    pub pass: Option<String>,
}

pub fn parse_rtsp_url(url: &str) -> Result<RtspUrl> {
    let rest = url
        .strip_prefix("rtsp://")
        .ok_or_else(|| anyhow!("not an rtsp url"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    let (user, pass) = match userinfo {
        Some(u) => match u.find(':') {
            Some(i) => (Some(u[..i].to_string()), Some(u[i + 1..].to_string())),
            None => (Some(u.to_string()), None),
        },
        None => (None, None),
    };
    let (host, port) = match hostport.rfind(':') {
        Some(i) => (
            hostport[..i].to_string(),
            hostport[i + 1..].parse::<u16>().unwrap_or(8554),
        ),
        None => (hostport.to_string(), 8554),
    };
    Ok(RtspUrl {
        host,
        port,
        path: path.to_string(),
        user,
        pass,
    })
}

/// Split Annex-B H.264 into NAL units (without start codes).
pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, 3));
            i += 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    for (idx, (pos, len)) in starts.iter().enumerate() {
        let begin = pos + len;
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if end > begin {
            nals.push(&data[begin..end]);
        }
    }
    // No start codes: treat whole buffer as one NAL.
    if nals.is_empty() && !data.is_empty() {
        nals.push(data);
    }
    nals
}

/// Tracks the latest H.264 SPS (NAL 7) and PPS (NAL 8) across an Annex-B stream
/// and guarantees every IDR (NAL 5) carries inline SPS+PPS.
///
/// AMD AMF (`h264_amf` via hwcodec) only emits SPS+PPS on encoder frame #0,
/// omitting them on subsequent periodic IDRs (`[AUD, IDR]`). When P2P connects
/// or RTSP reconnects after frame #0 was discarded, receivers never receive
/// SPS/PPS and stay permanently black (`non-existing PPS 0 referenced`).
#[derive(Default, Debug, Clone)]
pub struct H264StreamState {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl H264StreamState {
    /// Sniff SPS/PPS from an Annex-B frame without allocating a rewritten frame.
    /// Returns `(has_sps, has_pps, has_idr)`.
    pub fn observe(&mut self, data: &[u8]) -> (bool, bool, bool) {
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_idr = false;
        for nal in split_nals(data) {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => {
                    self.sps = Some(nal.to_vec());
                    has_sps = true;
                }
                8 => {
                    self.pps = Some(nal.to_vec());
                    has_pps = true;
                }
                5 => has_idr = true,
                _ => {}
            }
        }
        (has_sps, has_pps, has_idr)
    }

    /// Extract `profile_idc` (e.g. `0x64` High, `0x4d` Main, `0x42` Baseline)
    /// from the most recently observed SPS NAL unit.
    #[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn profile_idc(&self) -> Option<u8> {
        self.sps.as_ref().and_then(|s| s.get(1).copied())
    }

    /// Observe SPS/PPS and, if this frame contains an IDR (NAL 5) lacking SPS or PPS,
    /// return an owned Annex-B frame with cached `[SPS, PPS]` prepended before the
    /// remaining non-AUD NAL units. Returns `(rewritten, is_idr)`.
    pub fn prepare_frame(&mut self, data: &[u8]) -> (Option<Vec<u8>>, bool) {
        let nals = split_nals(data);
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_idr = false;
        for nal in &nals {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => {
                    self.sps = Some(nal.to_vec());
                    has_sps = true;
                }
                8 => {
                    self.pps = Some(nal.to_vec());
                    has_pps = true;
                }
                5 => has_idr = true,
                _ => {}
            }
        }
        if has_idr && (!has_sps || !has_pps) {
            if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                let mut out = Vec::with_capacity(data.len() + sps.len() + pps.len() + 16);
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(sps);
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(pps);
                for nal in nals {
                    if nal.is_empty() {
                        continue;
                    }
                    let t = nal[0] & 0x1f;
                    // Skip redundant SPS/PPS (already prepended) and AUD (NAL 9).
                    if t == 7 || t == 8 || t == 9 {
                        continue;
                    }
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                }
                return (Some(out), true);
            }
        }
        (None, has_idr)
    }
}

fn md5_hex(s: &str) -> String {
    format!("{:x}", md5::compute(s.as_bytes()))
}

pub enum Transport {
    Udp(UdpSocket),
    TcpInterleaved,
}

#[derive(Clone, Debug, PartialEq)]
enum AuthState {
    Basic,
    Digest {
        realm: String,
        nonce: String,
        qop: Option<String>,
        opaque: Option<String>,
        nc: u32,
    },
}

impl AuthState {
    fn header(&mut self, url: &RtspUrl, method: &str, uri: &str, cseq: u32) -> String {
        let user = url.user.as_deref().unwrap_or("");
        let pass = url.pass.as_deref().unwrap_or("");
        match self {
            AuthState::Basic => {
                use base64::Engine;
                let token = base64::engine::general_purpose::STANDARD
                    .encode(format!("{user}:{pass}"));
                format!("Basic {token}")
            }
            AuthState::Digest {
                realm,
                nonce,
                qop,
                opaque,
                nc,
            } => {
                let ha1 = md5_hex(&format!("{user}:{realm}:{pass}"));
                let ha2 = md5_hex(&format!("{method}:{uri}"));
                let use_qop_auth = qop
                    .as_deref()
                    .map(|q| q.split(',').any(|p| p.trim() == "auth"))
                    .unwrap_or(false);
                let mut parts = if use_qop_auth {
                    *nc += 1;
                    let nc_hex = format!("{:08x}", *nc);
                    let cnonce = format!("{:08x}", cseq.wrapping_mul(2654435761));
                    let response =
                        md5_hex(&format!("{ha1}:{nonce}:{nc_hex}:{cnonce}:auth:{ha2}"));
                    format!(
                        "Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\", qop=auth, nc={nc_hex}, cnonce=\"{cnonce}\""
                    )
                } else {
                    let response = md5_hex(&format!("{ha1}:{nonce}:{ha2}"));
                    format!(
                        "Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\""
                    )
                };
                if let Some(op) = opaque {
                    parts.push_str(&format!(", opaque=\"{op}\""));
                }
                parts
            }
        }
    }
}

pub struct Publisher {
    tcp: TcpStream,
    transport: Transport,
    seq: u16,
    ssrc: u32,
    cseq: u32,
    session: Option<String>,
    url: RtspUrl,
    auth: Option<AuthState>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl Publisher {
    pub fn connect(url: &str, prefer_udp: bool) -> Result<Self> {
        let u = parse_rtsp_url(url)?;
        let tcp = TcpStream::connect((u.host.as_str(), u.port))?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        tcp.set_nodelay(true).ok();
        let initial_auth = if u.user.is_some() && u.pass.is_some() {
            Some(AuthState::Basic)
        } else {
            None
        };
        let mut p = Publisher {
            tcp,
            transport: Transport::TcpInterleaved,
            seq: 0,
            ssrc: 0x1234_5678,
            cseq: 0,
            session: None,
            url: u,
            auth: initial_auth,
            sps: None,
            pps: None,
        };
        p.request("OPTIONS", None, &[])?;
        // ANNOUNCE needs SDP with sprop-parameter-sets; MediaMTX also
        // accepts without and learns SPS/PPS from the stream. We send
        // a placeholder first, then re-ANNOUNCE is not possible, so
        // callers should prime sps/pps from the first keyframe before
        // connect when available. SDP without sprop works with
        // MediaMTX (verified in ffmpeg pipeline behaviour).
        let sdp = p.sdp();
        p.request("ANNOUNCE", Some(("application/sdp", sdp.as_bytes())), &[])?;
        if prefer_udp {
            if let Ok(udp) = p.setup_udp() {
                p.transport = Transport::Udp(udp);
            }
        }
        if matches!(p.transport, Transport::TcpInterleaved) {
            p.request(
                "SETUP",
                None,
                &[(
                    "Transport",
                    "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".to_string(),
                )],
            )?;
        }
        p.request("RECORD", None, &[("Range", "npt=0.000-".to_string())])?;
        Ok(p)
    }

    fn sdp(&self) -> String {
        let sprop = match (&self.sps, &self.pps) {
            (Some(s), Some(p)) => {
                use base64::Engine;
                let e = base64::engine::general_purpose::STANDARD;
                format!(";sprop-parameter-sets={},{}", e.encode(s), e.encode(p))
            }
            _ => String::new(),
        };
        format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=win-agent-streamer\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1{sprop}\r\na=control:trackID=0\r\n"
        )
    }

    fn setup_udp(&mut self) -> Result<UdpSocket> {
        // Bind an even/odd pair; only RTP socket is used for sending.
        for base in (20000..20100).step_by(2) {
            if let Ok(udp) = UdpSocket::bind(("0.0.0.0", base)) {
                let _rtcp = UdpSocket::bind(("0.0.0.0", base + 1));
                let transport = format!("RTP/AVP/UDP;unicast;client_port={}-{};mode=record", base, base + 1);
                let resp = self.request("SETUP", None, &[("Transport", transport)])?;
                // server_port=a-b in Transport response header.
                if let Some(sp) = resp
                    .lines()
                    .find(|l| l.to_lowercase().starts_with("transport:"))
                    .and_then(|l| l.split("server_port=").nth(1))
                {
                    let port: u16 = sp
                        .split(['-', ';', '\r'])
                        .next()
                        .unwrap_or("8000")
                        .trim()
                        .parse()
                        .unwrap_or(8000);
                    udp.connect((self.url.host.as_str(), port))?;
                    return Ok(udp);
                }
                bail!("no server_port in SETUP response");
            }
        }
        bail!("no free UDP port pair")
    }

    fn reconnect(&mut self) -> Result<()> {
        let tcp = TcpStream::connect((self.url.host.as_str(), self.url.port))?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        tcp.set_nodelay(true).ok();
        self.tcp = tcp;
        Ok(())
    }

    fn request(
        &mut self,
        method: &str,
        body: Option<(&str, &[u8])>,
        headers: &[(&str, String)],
    ) -> Result<String> {
        let mut reconnected = false;
        let mut attempt = 0;
        while attempt < 2 {
            self.cseq += 1;
            let uri = format!(
                "rtsp://{}:{}{}",
                self.url.host, self.url.port, self.url.path
            );
            let target = if method == "SETUP" {
                format!("{uri}/trackID=0")
            } else {
                uri.clone()
            };
            let mut req = format!("{method} {target} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
            if let Some(s) = &self.session {
                req += &format!("Session: {s}\r\n");
            }
            if let Some(ref mut a) = self.auth {
                let hdr = a.header(&self.url, method, &target, self.cseq);
                req += &format!("Authorization: {hdr}\r\n");
            }
            for (k, v) in headers {
                req += &format!("{k}: {v}\r\n");
            }
            if let Some((ct, b)) = body {
                req += &format!("Content-Type: {ct}\r\nContent-Length: {}\r\n", b.len());
            }
            req += "\r\n";
            if let Err(e) = self.tcp.write_all(req.as_bytes()) {
                if !reconnected {
                    reconnected = true;
                    eprintln!("rtsp {method} write err ({e}), reconnecting");
                    self.reconnect()?;
                    continue;
                }
                return Err(e.into());
            }
            if let Some((_, b)) = body {
                if let Err(e) = self.tcp.write_all(b) {
                    if !reconnected {
                        reconnected = true;
                        eprintln!("rtsp {method} body write err ({e}), reconnecting");
                        self.reconnect()?;
                        continue;
                    }
                    return Err(e.into());
                }
            }
            let resp = match self.read_response() {
                Ok(r) => r,
                Err(e) if !reconnected => {
                    reconnected = true;
                    eprintln!("rtsp {method} read err ({e}), reconnecting");
                    self.reconnect()?;
                    continue;
                }
                Err(e) => return Err(anyhow!("RTSP {method}: {e}")),
            };
            let status: u32 = resp
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if status == 401 && attempt == 0 {
                let st = parse_auth_challenge(&resp, method)?;
                eprintln!("rtsp 401 on {method}, using {:?}", st);
                self.auth = Some(st);
                if resp
                    .lines()
                    .any(|l| l.to_lowercase().starts_with("connection:") && l.to_lowercase().contains("close"))
                {
                    reconnected = true;
                    self.reconnect()?;
                }
                attempt += 1;
                continue;
            }
            if !(200..300).contains(&status) {
                bail!(
                    "RTSP {method} -> {status}: {}",
                    resp.lines().next().unwrap_or("")
                );
            }
            if let Some(s) = resp
                .lines()
                .find(|l| l.to_lowercase().starts_with("session:"))
            {
                self.session = Some(
                    s.split(':')
                        .nth(1)
                        .unwrap_or("")
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                );
            }
            return Ok(resp);
        }
        bail!("RTSP {method} auth failed")
    }

    fn read_response(&mut self) -> Result<String> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = self.tcp.read(&mut tmp)?;
            if n == 0 {
                bail!("RTSP connection closed");
            }
            buf.extend_from_slice(&tmp[..n]);
            // Skip TCP-interleaved RTCP frames the server may push
            // on channel 1 so they cannot corrupt response parsing.
            while buf.first() == Some(&b'$') && buf.len() >= 4 {
                let flen = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                if buf.len() < 4 + flen {
                    break;
                }
                buf.drain(..4 + flen);
            }
            if buf.first() == Some(&b'$') {
                continue;
            }
            if let Some(pos) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let clen: usize = head
                    .lines()
                    .find(|l| l.to_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + clen {
                    return Ok(head);
                }
            }
            if buf.len() > 65536 {
                bail!("RTSP response too large");
            }
        }
    }

    /// Send one encoded frame (Annex-B). `pts_ms` is capture time.
    pub fn send_frame(&mut self, data: &[u8], pts_ms: i64) -> Result<()> {
        let nals = split_nals(data);
        let ts = ((pts_ms.max(0) as u64) * 90) as u32;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_idr = false;
        for nal in &nals {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => {
                    self.sps = Some(nal.to_vec());
                    has_sps = true;
                }
                8 => {
                    self.pps = Some(nal.to_vec());
                    has_pps = true;
                }
                5 => has_idr = true,
                _ => {}
            }
        }
        if has_idr && (!has_sps || !has_pps) {
            if let (Some(sps), Some(pps)) = (self.sps.clone(), self.pps.clone()) {
                self.send_nal(&sps, ts, false)?;
                self.send_nal(&pps, ts, false)?;
            }
        }
        let total = nals.len();
        for (i, nal) in nals.iter().enumerate() {
            if nal.is_empty() {
                continue;
            }
            let marker = i + 1 == total;
            self.send_nal(nal, ts, marker)?;
        }
        Ok(())
    }

    fn send_nal(&mut self, nal: &[u8], ts: u32, marker: bool) -> Result<()> {
        const MTU: usize = 1200;
        if nal.len() <= MTU {
            let pkt = self.rtp_packet(ts, marker, nal);
            return self.send_rtp(&pkt);
        }
        // FU-A fragmentation.
        let nal_type = nal[0] & 0x1f;
        let fu_indicator = (nal[0] & 0xe0) | 28;
        let payload = &nal[1..];
        let chunks: Vec<&[u8]> = payload.chunks(MTU - 2).collect();
        let n = chunks.len();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut fu = Vec::with_capacity(chunk.len() + 2);
            fu.push(fu_indicator);
            let mut header = nal_type;
            if i == 0 {
                header |= 0x80;
            }
            if i + 1 == n {
                header |= 0x40;
            }
            fu.push(header);
            fu.extend_from_slice(chunk);
            let pkt = self.rtp_packet(ts, marker && i + 1 == n, &fu);
            self.send_rtp(&pkt)?;
        }
        Ok(())
    }

    fn rtp_packet(&mut self, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(payload.len() + 12);
        pkt.push(0x80);
        pkt.push(if marker { 0xe0 } else { 0x60 }); // PT 96 + marker
        pkt.extend_from_slice(&self.seq.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        pkt.extend_from_slice(&ts.to_be_bytes());
        pkt.extend_from_slice(&self.ssrc.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    fn send_rtp(&mut self, pkt: &[u8]) -> Result<()> {
        match &self.transport {
            Transport::Udp(udp) => {
                udp.send(pkt)?;
            }
            Transport::TcpInterleaved => {
                let mut frame = Vec::with_capacity(pkt.len() + 4);
                frame.push(b'$');
                frame.push(0);
                frame.extend_from_slice(&(pkt.len() as u16).to_be_bytes());
                frame.extend_from_slice(pkt);
                self.tcp.write_all(&frame)?;
            }
        }
        Ok(())
    }

    /// RTSP keepalive so the server does not time the publishing
    /// session out during long static-desktop stretches.
    pub fn keepalive(&mut self) -> Result<()> {
        self.tcp
            .set_read_timeout(Some(Duration::from_secs(3)))
            .ok();
        let r = self.request("OPTIONS", None, &[]);
        self.tcp
            .set_read_timeout(Some(Duration::from_secs(10)))
            .ok();
        r.map(|_| ())
    }

    pub fn transport_name(&self) -> &'static str {
        match self.transport {
            Transport::Udp(_) => "udp",
            Transport::TcpInterleaved => "tcp",
        }
    }
}

fn extract_param(line: &str, key: &str) -> Option<String> {
    let quoted = format!("{key}=\"");
    if let Some(rest) = line.split(&quoted).nth(1) {
        return rest.split('"').next().map(|s| s.to_string());
    }
    let unquoted = format!("{key}=");
    if let Some(rest) = line.split(&unquoted).nth(1) {
        let val = rest.split([',', ' ', '\r']).next().unwrap_or("").trim();
        if !val.is_empty() {
            return Some(val.to_string());
        }
    }
    None
}

fn parse_auth_challenge(resp: &str, method: &str) -> Result<AuthState> {
    let challenges: Vec<&str> = resp
        .lines()
        .filter_map(|l| {
            let lower = l.to_lowercase();
            if lower.starts_with("www-authenticate:") {
                Some(l[17..].trim())
            } else {
                None
            }
        })
        .collect();
    if challenges.is_empty() {
        let preview: String = resp.chars().take(300).collect();
        bail!("401 on {method} without challenge; resp={preview:?}");
    }
    // Prefer Basic when offered: MediaMTX authMethod=http forwards
    // plaintext user/pass to the gateway callback and cannot verify
    // Digest hashes unless it holds the password locally.
    if challenges
        .iter()
        .any(|ch| ch.to_lowercase().starts_with("basic"))
    {
        return Ok(AuthState::Basic);
    }
    for ch in &challenges {
        if ch.to_lowercase().starts_with("digest") {
            let realm = extract_param(ch, "realm").unwrap_or_default();
            if let Some(nonce) = extract_param(ch, "nonce") {
                return Ok(AuthState::Digest {
                    realm,
                    nonce,
                    qop: extract_param(ch, "qop"),
                    opaque: extract_param(ch, "opaque"),
                    nc: 0,
                });
            }
        }
    }
    bail!("unsupported 401 challenge: {}", challenges[0])
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_with_auth() {
        let u = parse_rtsp_url("rtsp://publisher:secret@127.0.0.1:8554/desktop-abc").unwrap();
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 8554);
        assert_eq!(u.path, "/desktop-abc");
        assert_eq!(u.user.as_deref(), Some("publisher"));
    }

    #[test]
    fn split_annexb() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let nals = split_nals(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0][0] & 0x1f, 7);
        assert_eq!(nals[2][0] & 0x1f, 5);
    }

    #[test]
    fn auth_basic_and_digest_multi_header() {
        let resp_both = "RTSP/1.0 401 Unauthorized\r\nCSeq: 1\r\nWWW-Authenticate: Basic realm=\"IPCAM\"\r\nWWW-Authenticate: Digest realm=\"IPCAM\", nonce=\"abc123\", qop=\"auth\"\r\n";
        let mut st_both = parse_auth_challenge(resp_both, "ANNOUNCE").unwrap();
        let url = parse_rtsp_url("rtsp://publisher:secret@127.0.0.1:8554/desktop-1").unwrap();
        assert_eq!(
            st_both.header(&url, "ANNOUNCE", "rtsp://127.0.0.1:8554/desktop-1", 1),
            "Basic cHVibGlzaGVyOnNlY3JldA=="
        );

        let resp_digest = "RTSP/1.0 401 Unauthorized\r\nCSeq: 1\r\nWWW-Authenticate: Digest realm=\"IPCAM\", nonce=\"abc123\", qop=\"auth\"\r\n";
        let mut st = parse_auth_challenge(resp_digest, "ANNOUNCE").unwrap();
        let h1 = st.header(&url, "ANNOUNCE", "rtsp://127.0.0.1:8554/desktop-1", 2);
        assert!(h1.starts_with("Digest username=\"publisher\""));
        assert!(h1.contains("qop=auth, nc=00000001"));
        let h2 = st.header(&url, "SETUP", "rtsp://127.0.0.1:8554/desktop-1/trackID=0", 3);
        assert!(h2.contains("nc=00000002"));
        assert_ne!(h1, h2);
    }

    #[test]
    fn h264_stream_state_injects_cached_sps_pps_into_bare_idr() {
        let mut st = H264StreamState::default();
        // Encoder frame #0: AUD(9), SPS(7, High profile 0x64), PPS(8), IDR(5).
        let frame0 = [
            0, 0, 0, 1, 0x09, 0x10,
            0, 0, 0, 1, 0x67, 0x64, 0x04, 0x32, 0xaa,
            0, 0, 0, 1, 0x68, 0xee, 0x3c,
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        // Observed before peer connects (frame0 itself not sent).
        let (has_sps, has_pps, has_idr) = st.observe(&frame0);
        assert!(has_sps && has_pps && has_idr);
        assert_eq!(st.profile_idc(), Some(0x64));

        // Regular P-frame passes through untouched.
        let p_frame = [0, 0, 0, 1, 0x09, 0x30, 0, 0, 0, 1, 0x41, 0x9a, 0x01];
        let (rewritten, is_idr) = st.prepare_frame(&p_frame);
        assert!(rewritten.is_none());
        assert!(!is_idr);

        // AMF periodic frame #90: [AUD(9), IDR(5)] with NO SPS/PPS.
        let bare_idr = [0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x65, 0x99, 0x77];
        let (rewritten, is_idr) = st.prepare_frame(&bare_idr);
        assert!(is_idr);
        let out = rewritten.expect("bare IDR must get cached SPS+PPS prepended");
        let out_nals = split_nals(&out);
        assert_eq!(out_nals.len(), 3);
        assert_eq!(out_nals[0], &[0x67, 0x64, 0x04, 0x32, 0xaa]);
        assert_eq!(out_nals[1], &[0x68, 0xee, 0x3c]);
        assert_eq!(out_nals[2], &[0x65, 0x99, 0x77]);

        // Self-contained IDR updates cached SPS/PPS and passes through without extra copy.
        let new_frame0 = [
            0, 0, 0, 1, 0x67, 0x4d, 0x00, 0x28,
            0, 0, 0, 1, 0x68, 0xce, 0x06,
            0, 0, 0, 1, 0x65, 0x11,
        ];
        let (rewritten2, is_idr2) = st.prepare_frame(&new_frame0);
        assert!(rewritten2.is_none());
        assert!(is_idr2);
        assert_eq!(st.profile_idc(), Some(0x4d));
    }
}
