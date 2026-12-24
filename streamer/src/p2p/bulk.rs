//! Wire framing and sequence rules shared by the P2P transport.
pub const CHUNK: usize = 16 * 1024 - 5;
pub const HIGH_WATER: usize = 128 * 1024;
pub const IMAGE_LIMIT: usize = 9 * 1024 * 1024;
pub const UP: u8 = 1;
pub const DOWN: u8 = 2;
pub const IMAGE: u8 = 3;

pub struct Packet {
    pub bytes: Vec<u8>,
    pub binary: bool,
    pub split: bool,
}

impl Packet {
    pub fn text(text: String, split: bool) -> Self {
        Self { bytes: text.into_bytes(), binary: false, split }
    }
    pub fn chunk(kind: u8, id: u32, data: &[u8]) -> Self {
        debug_assert!(!data.is_empty() && data.len() <= CHUNK);
        let mut bytes = Vec::with_capacity(5 + data.len());
        bytes.push(kind);
        bytes.extend(id.to_be_bytes());
        bytes.extend(data);
        Self { bytes, binary: true, split: true }
    }
}

pub fn decode(data: &[u8]) -> Option<(u8, u32, &[u8])> {
    if data.len() <= 5 || data.len() > CHUNK + 5 ||
        !matches!(data[0], UP | DOWN | IMAGE)
    {
        return None;
    }
    Some((data[0], u32::from_be_bytes(data[1..5].try_into().ok()?), &data[5..]))
}

pub fn peer_supports_frames(sdp: &str) -> bool {
    let mut app = false;
    let mut seen_app = false;
    for line in sdp.lines() {
        if let Some(media) = line.strip_prefix("m=") {
            if app { break; }
            app = media.starts_with("application ");
            seen_app |= app;
        } else if app {
            if let Some(size) = line.strip_prefix("a=max-message-size:") {
                return size.trim().parse::<usize>().is_ok_and(|n| n == 0 || n >= CHUNK + 5);
            }
        }
    }
    seen_app // RFC 8841 default is 64 KiB.
}

pub fn advance(last: &mut Option<u32>, seq: u32) -> bool {
    if last.is_some_and(|old| {
        let distance = seq.wrapping_sub(old);
        distance == 0 || distance >= 1 << 31
    }) {
        return false;
    }
    *last = Some(seq);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_header_bounds_and_byte_order() {
        let p = Packet::chunk(UP, 0x1234abcd, &[0, 255, 128]);
        assert!(p.binary && p.split);
        assert_eq!(p.bytes, [1, 0x12, 0x34, 0xab, 0xcd, 0, 255, 128]);
        assert_eq!(decode(&p.bytes), Some((UP, 0x1234abcd, &[0, 255, 128][..])));
        assert!(decode(&p.bytes[..5]).is_none());
        assert!(decode(&vec![UP; CHUNK + 6]).is_none());
        assert!(decode(&[15, 0, 0, 0, 1, 9]).is_none());
    }
    #[test]
    fn split_requires_sufficient_maximum_message_size() {
        let app = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
        assert!(!peer_supports_frames("m=video 9 UDP/TLS/RTP/SAVPF 96\r\n"));
        assert!(peer_supports_frames(app));
        assert!(peer_supports_frames(&format!("{app}a=max-message-size:0\r\n")));
        assert!(peer_supports_frames(&format!("{app}a=max-message-size:16384\r\n")));
        assert!(!peer_supports_frames(&format!("{app}a=max-message-size:16383\r\n")));
    }
    #[test]
    fn sequence_rejects_delayed_duplicates_and_wraps_after_click_fence() {
        let mut last = None;
        assert!(advance(&mut last, u32::MAX - 1));
        assert!(advance(&mut last, u32::MAX));
        assert!(!advance(&mut last, u32::MAX - 1));
        assert!(advance(&mut last, 0));
        assert!(!advance(&mut last, u32::MAX));
        assert!(!advance(&mut last, 0));
        assert!(advance(&mut last, 2));
    }
}
