//! Lightweight Windows WASAPI Loopback system-audio capture + IMA-ADPCM encoder
//! (4:1 compression, ~96 kbps at 24 kHz mono, zero external audio crates).

pub const TARGET_SAMPLE_RATE: u32 = 24_000;

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Stateful IMA-ADPCM encoder (two 4-bit nibbles packed per byte, low nibble first).
#[derive(Default)]
pub struct ImaAdpcmEncoder {
    pub predictor: i32,
    pub index: i32,
}

impl ImaAdpcmEncoder {
    fn encode_sample(&mut self, sample: i16) -> u8 {
        let mut diff = sample as i32 - self.predictor;
        let mut nibble: u8 = 0;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let step = IMA_STEP_TABLE[self.index as usize];
        let mut vpdiff = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            vpdiff += step;
        }
        let step2 = step >> 1;
        if diff >= step2 {
            nibble |= 2;
            diff -= step2;
            vpdiff += step2;
        }
        let step4 = step >> 2;
        if diff >= step4 {
            nibble |= 1;
            vpdiff += step4;
        }
        if nibble & 8 != 0 {
            self.predictor -= vpdiff;
        } else {
            self.predictor += vpdiff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.index = (self.index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
        nibble
    }

    /// Encode PCM i16 samples and return `(init_predictor, init_index, packed_bytes)`.
    pub fn encode_block(&mut self, samples: &[i16]) -> (i32, i32, Vec<u8>) {
        let init_pred = self.predictor;
        let init_idx = self.index;
        let mut out = Vec::with_capacity((samples.len() + 1) / 2);
        let mut i = 0;
        while i < samples.len() {
            let lo = self.encode_sample(samples[i]);
            let hi = if i + 1 < samples.len() {
                self.encode_sample(samples[i + 1])
            } else {
                0
            };
            out.push(lo | (hi << 4));
            i += 2;
        }
        (init_pred, init_idx, out)
    }
}

/// Accumulates 24 kHz mono PCM i16 samples into ~40ms (960-sample) IMA-ADPCM
/// DataChannel JSON packets, skipping silent frames to save bandwidth.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Default)]
pub struct AudioChunker {
    enc: ImaAdpcmEncoder,
    buf: Vec<i16>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl AudioChunker {
    pub const BLOCK_SAMPLES: usize = 960;

    pub fn new() -> Self {
        Self {
            enc: ImaAdpcmEncoder::default(),
            buf: Vec::with_capacity(Self::BLOCK_SAMPLES * 2),
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.enc = ImaAdpcmEncoder::default();
    }

    pub fn push_pcm(&mut self, samples: &[i16]) -> Vec<String> {
        use base64::Engine;
        self.buf.extend_from_slice(samples);
        let mut packets = Vec::new();
        while self.buf.len() >= Self::BLOCK_SAMPLES {
            let block: Vec<i16> = self.buf.drain(..Self::BLOCK_SAMPLES).collect();
            if block.iter().all(|&s| s.abs() < 6) {
                continue;
            }
            let (pred, idx, adpcm) = self.enc.encode_block(&block);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&adpcm);
            packets.push(
                serde_json::json!({
                    "type": "audio",
                    "sr": TARGET_SAMPLE_RATE,
                    "n": block.len(),
                    "p": pred,
                    "i": idx,
                    "d": b64,
                })
                .to_string(),
            );
        }
        packets
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use base64::Engine;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
    };
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    use super::{ImaAdpcmEncoder, TARGET_SAMPLE_RATE};
    use crate::p2p::P2pHandle;

    pub struct AudioGuard {
        stop: Arc<AtomicBool>,
        enabled: Arc<AtomicBool>,
    }

    impl AudioGuard {
        pub fn spawn(p2p: P2pHandle) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let enabled = Arc::new(AtomicBool::new(false));
            let st = Arc::clone(&stop);
            let en = Arc::clone(&enabled);
            let _ = std::thread::Builder::new()
                .name("wasapi-audio".into())
                .spawn(move || run_audio_loop(p2p, st, en));
            Self { stop, enabled }
        }

        pub fn set_enabled(&self, on: bool) {
            self.enabled.store(on, Ordering::Relaxed);
        }
    }

    impl Drop for AudioGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn run_audio_loop(p2p: P2pHandle, stop: Arc<AtomicBool>, enabled: Arc<AtomicBool>) {
        while !stop.load(Ordering::Relaxed) {
            if !enabled.load(Ordering::Relaxed) || !p2p.is_connected() {
                std::thread::sleep(Duration::from_millis(120));
                continue;
            }
            if let Err(e) = capture_session(&p2p, &stop, &enabled) {
                eprintln!("audio: wasapi loopback error: {e:#}");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }

    fn capture_session(
        p2p: &P2pHandle,
        stop: &AtomicBool,
        enabled: &AtomicBool,
    ) -> anyhow::Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt_ptr = client.GetMixFormat()?;
            if fmt_ptr.is_null() {
                anyhow::bail!("GetMixFormat returned null");
            }
            let fmt: WAVEFORMATEX = *fmt_ptr;
            let channels = fmt.nChannels.max(1) as usize;
            let src_rate = fmt.nSamplesPerSec.max(8000);
            let bits = fmt.wBitsPerSample;
            let is_float = fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
                || (fmt.wFormatTag == 0xFFFE && bits == 32);

            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000, // 100ms buffer
                0,
                fmt_ptr,
                None,
            );
            CoTaskMemFree(Some(fmt_ptr as *const _));
            init_res?;

            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            eprintln!(
                "audio: wasapi loopback started ({src_rate}Hz ch={channels} bits={bits} float={is_float})"
            );

            let mut enc = ImaAdpcmEncoder::default();
            let mut mono_buf: Vec<i16> = Vec::with_capacity(2048);
            let step = src_rate as f64 / TARGET_SAMPLE_RATE as f64;
            let mut phase = 0.0f64;

            while !stop.load(Ordering::Relaxed)
                && enabled.load(Ordering::Relaxed)
                && p2p.is_connected()
            {
                let mut pkt_frames = capture.GetNextPacketSize().unwrap_or(0);
                if pkt_frames == 0 {
                    std::thread::sleep(Duration::from_millis(12));
                    continue;
                }
                while pkt_frames > 0 {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let silent = (flags & 0x2) != 0 || data_ptr.is_null();
                    if num_frames > 0 {
                        let mut frame_idx = phase;
                        while (frame_idx as u32) < num_frames {
                            let fi = frame_idx as usize;
                            let sample_i16 = if silent {
                                0i16
                            } else if is_float && bits == 32 {
                                let p = data_ptr as *const f32;
                                let mut acc = 0.0f32;
                                for c in 0..channels {
                                    acc += *p.add(fi * channels + c);
                                }
                                ((acc / channels as f32).clamp(-1.0, 1.0) * 32767.0) as i16
                            } else if bits == 16 {
                                let p = data_ptr as *const i16;
                                let mut acc = 0i32;
                                for c in 0..channels {
                                    acc += *p.add(fi * channels + c) as i32;
                                }
                                (acc / channels as i32).clamp(-32768, 32767) as i16
                            } else {
                                0i16
                            };
                            mono_buf.push(sample_i16);
                            frame_idx += step;
                        }
                        phase = frame_idx - num_frames as f64;
                    }
                    let _ = capture.ReleaseBuffer(num_frames);
                    pkt_frames = capture.GetNextPacketSize().unwrap_or(0);
                }

                // Emit ~40ms blocks (960 samples @ 24 kHz)
                while mono_buf.len() >= 960 {
                    let block: Vec<i16> = mono_buf.drain(..960).collect();
                    // Skip pure silence to save bandwidth.
                    if block.iter().all(|&s| s.abs() < 6) {
                        continue;
                    }
                    let (pred, idx, adpcm) = enc.encode_block(&block);
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&adpcm);
                    p2p.send_dc_json(
                        serde_json::json!({
                            "type": "audio",
                            "sr": TARGET_SAMPLE_RATE,
                            "n": block.len(),
                            "p": pred,
                            "i": idx,
                            "d": b64,
                        })
                        .to_string(),
                    );
                }
            }
            let _ = client.Stop();
            eprintln!("audio: wasapi loopback stopped");
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::AudioGuard;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub struct AudioGuard;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
impl AudioGuard {
    pub fn spawn(_p2p: crate::p2p::P2pHandle) -> Self {
        Self
    }
    pub fn set_enabled(&self, _on: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ima_adpcm_encodes_expected_size() {
        let mut enc = ImaAdpcmEncoder::default();
        let samples: Vec<i16> = (0..960)
            .map(|i| ((i as f32 * 0.1).sin() * 12000.0) as i16)
            .collect();
        let (_, _, out) = enc.encode_block(&samples);
        assert_eq!(out.len(), 480);
    }

    #[test]
    fn audio_chunker_emits_960_sample_packets_and_skips_silence() {
        use base64::Engine;
        let mut chunker = AudioChunker::new();
        // Pure silence block (960 samples) produces 0 packets
        let silent = vec![0i16; 960];
        assert!(chunker.push_pcm(&silent).is_empty());

        // Non-silent sine wave (1000 samples -> 1 full 960 packet, 40 buffered)
        let tone: Vec<i16> = (0..1000)
            .map(|i| ((i as f32 * 0.15).sin() * 14000.0) as i16)
            .collect();
        let pkts = chunker.push_pcm(&tone);
        assert_eq!(pkts.len(), 1);
        let v: serde_json::Value = serde_json::from_str(&pkts[0]).unwrap();
        assert_eq!(v["type"], "audio");
        assert_eq!(v["sr"], TARGET_SAMPLE_RATE);
        assert_eq!(v["n"], 960);
        let raw = base64::engine::general_purpose::STANDARD
            .decode(v["d"].as_str().unwrap())
            .unwrap();
        assert_eq!(raw.len(), 480);
    }
}
