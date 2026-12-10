//! Video encoding.
//!
//! Backends ([`EncoderBackend`], listed per OS by [`backends`]): Media
//! Foundation H.264 with D3D11 zero-copy, VideoToolbox, VA-API, and the
//! openh264 software fallback. The host takes them in the order
//! [`candidates`] gives (ADR-0015).
//!
//! Every backend must be configured for **latency over quality**: no
//! B-frames, zero lookahead, no frame queue (one frame in flight),
//! intra-refresh instead of periodic large keyframes. See ADR-0005.

mod backend;
pub mod h264;
#[cfg(windows)]
mod mf;
pub mod nv12;
mod openh264;
mod scale;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
mod vaapi;
#[cfg(target_os = "macos")]
mod videotoolbox;

#[cfg(windows)]
pub use crate::mf::MfEncoder;
pub use crate::openh264::OpenH264Encoder;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
pub use crate::vaapi::VaapiEncoder;
#[cfg(target_os = "macos")]
pub use crate::videotoolbox::VtEncoder;
pub use backend::{
    Candidate, EncodeDevice, EncoderBackend, EncoderInfo, InputFormat, Opened, Want, backends,
    candidates, frame_device,
};
pub use scale::{fit_within, scale_bgra};

use ib_capture::Frame;
use ib_protocol::{FrameKind, VideoCodec};

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("encoder unavailable: {0}")]
    Unavailable(String),
    #[error("frame format not supported by this encoder: {0}")]
    UnsupportedFrame(String),
    #[error("encoding failed: {0}")]
    Failed(String),
    /// The encoder skipped this frame to hold the bitrate. The stream is
    /// intact: send the frame again later, don't rebuild the encoder.
    #[error("the encoder skipped the frame to hold the bitrate")]
    Dropped,
    /// The encoder stalled: the frame's output did not come within its
    /// stall limit (far longer than a slow frame takes). The output is
    /// thrown away if it comes, so the caller sends this frame again later
    /// and makes the next frame a keyframe, as the decoder will not have
    /// the frame the stalled one would have referred to. One stall need not
    /// mean a broken encoder; repeated ones do.
    #[error("the encoder stalled: no output within its stall limit; the frame was skipped")]
    Late,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub kind: FrameKind,
    pub capture_t_us: u64,
    /// Annex-B bitstream.
    pub data: Vec<u8>,
}

pub trait VideoEncoder: Send {
    fn name(&self) -> &'static str;

    fn config(&self) -> EncoderConfig;

    /// Encodes one frame synchronously. Returning the output for the same
    /// frame (no internal queue) is part of the latency contract.
    fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<EncodedFrame, EncodeError>;

    /// Applies a new target bitrate from the adaptive controller, effective
    /// from the next frame.
    fn set_bitrate(&mut self, kbps: u32);
}

/// Emits a tiny fake bitstream: a keyframe first or when forced, deltas otherwise.
#[derive(Debug)]
pub struct FakeEncoder {
    config: EncoderConfig,
    frames: u64,
}

impl FakeEncoder {
    pub fn new(config: EncoderConfig) -> Self {
        Self { config, frames: 0 }
    }
}

impl VideoEncoder for FakeEncoder {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn config(&self) -> EncoderConfig {
        self.config
    }

    fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<EncodedFrame, EncodeError> {
        let kind = if self.frames == 0 || force_keyframe {
            FrameKind::Key
        } else {
            FrameKind::Delta
        };
        self.frames += 1;
        let mut data = vec![0, 0, 0, 1]; // Annex-B start code
        data.extend_from_slice(&self.frames.to_be_bytes());
        Ok(EncodedFrame {
            kind,
            capture_t_us: frame.capture_t_us,
            data,
        })
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.config.bitrate_kbps = kbps;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_capture::{FakeScreenSource, ScreenSource};
    use ib_protocol::Region;
    use std::time::Duration;

    #[test]
    fn fake_capture_to_fake_encoder() {
        let mut src = FakeScreenSource::default();
        src.start(Region {
            x: 0,
            y: 0,
            width: 64,
            height: 40,
        })
        .unwrap();
        let mut enc = FakeEncoder::new(EncoderConfig {
            codec: VideoCodec::H264,
            width: 64,
            height: 40,
            fps: 60,
            bitrate_kbps: 8_000,
        });
        let kinds: Vec<FrameKind> = (0..3)
            .map(|i| {
                let f = src.next_frame(Duration::ZERO).unwrap().unwrap();
                enc.encode(&f, i == 2).unwrap().kind
            })
            .collect();
        assert_eq!(kinds, [FrameKind::Key, FrameKind::Delta, FrameKind::Key]);
    }
}
