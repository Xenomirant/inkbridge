//! Encoder backends and the choice between them (ADR-0015).
//!
//! Each OS API (Media Foundation, VideoToolbox, VA-API, openh264) is an
//! [`EncoderBackend`]: it says which codecs it produces, which frames it
//! takes, and the devices it can encode on, and opens a [`VideoEncoder`].
//! [`backends`] lists them for this OS in one place, and [`candidates`] is
//! the rule that orders them for a frame. The host only walks that list.

use ib_capture::{Frame, FrameData};
use ib_protocol::VideoCodec;

use crate::{EncodeError, EncoderConfig, VideoEncoder};

/// The frames a backend takes as they come from capture, without a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    /// The capture backend's GPU frame on this OS: a D3D11 texture on
    /// Windows, an IOSurface pixel buffer on macOS.
    Gpu,
    /// Tightly packed BGRA in memory.
    CpuBgra,
}

impl InputFormat {
    pub fn of(frame: &Frame) -> Self {
        match frame.data {
            FrameData::Gpu(_) => Self::Gpu,
            FrameData::Cpu(_) => Self::CpuBgra,
        }
    }
}

/// A device a backend can encode on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeDevice {
    /// Stable while the machine's hardware stays the same, e.g. the
    /// adapter's LUID on Windows or the render node on Linux.
    pub id: String,
    /// For people, e.g. "NVIDIA GeForce RTX 5060".
    pub name: String,
    /// PCI vendor id, where known.
    pub vendor: Option<u32>,
    /// A GPU or other dedicated encoder, not the CPU.
    pub hardware: bool,
}

/// Which encoder a session's picture comes from, as the tablet is told
/// (protocol `Encoder`): it says so when this isn't the encoder the host
/// meant to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    /// The device's name, as `--list-encoders` and Advanced show it.
    pub name: String,
    /// It encodes on the CPU.
    pub software: bool,
    /// It is the encoder the host meant to use: the one the user chose
    /// (`--encoder`, Advanced) or, without a choice, the first of
    /// [`candidates`]; not one it fell back to.
    pub first_choice: bool,
}

impl EncoderInfo {
    /// The encoder on `device`, the host's first choice or not.
    pub fn new(device: &EncodeDevice, first_choice: bool) -> Self {
        Self {
            name: device.name.clone(),
            software: !device.hardware,
            first_choice,
        }
    }
}

/// An encoder a backend opened, with what the host logs about it.
pub struct Opened {
    pub encoder: Box<dyn VideoEncoder>,
    /// Which encoder on the device, where the backend chooses among
    /// several, e.g. the Media Foundation transform's name.
    pub detail: Option<String>,
    /// Encoders the backend tried first on this device that failed to set
    /// up, as `"<name>: <error>"`.
    pub skipped: Vec<String>,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("encoder", &self.encoder.name())
            .field("detail", &self.detail)
            .field("skipped", &self.skipped)
            .finish()
    }
}

pub trait EncoderBackend: Send + Sync {
    /// The same as the [`VideoEncoder::name`] of the encoders it opens.
    fn name(&self) -> &'static str;

    fn codecs(&self) -> &'static [VideoCodec];

    fn input(&self) -> InputFormat;

    /// The devices it can encode on; cheap after the first call. Empty
    /// when it can't encode on this machine.
    fn devices(&self) -> Vec<EncodeDevice>;

    /// Opens an encoder on `device` for frames like `frame`.
    fn open(
        &self,
        device: &EncodeDevice,
        config: EncoderConfig,
        frame: &Frame,
    ) -> Result<Opened, EncodeError>;
}

/// One encoder to try: a backend on one of its devices.
#[derive(Clone)]
pub struct Candidate<'a> {
    pub backend: &'a dyn EncoderBackend,
    pub device: EncodeDevice,
}

impl std::fmt::Debug for Candidate<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Candidate")
            .field("backend", &self.backend.name())
            .field("device", &self.device)
            .finish()
    }
}

/// What the choice depends on besides the backends.
#[derive(Debug, Clone, Copy)]
pub struct Want<'a> {
    pub codec: VideoCodec,
    pub input: InputFormat,
    /// The device a GPU frame lives on ([`frame_device`]). Until frames
    /// can be copied between GPUs, a GPU frame can only be encoded there.
    pub frame_device: Option<&'a str>,
    /// The device the user chose (Advanced), tried first when present.
    pub chosen: Option<&'a str>,
}

/// The encoders to try for a frame, best first: the user's chosen device,
/// then hardware, then software. Only backends that produce `codec`, take
/// the frame as it is and aren't `excluded` (by name) are candidates.
pub fn candidates<'a>(
    backends: &[&'a dyn EncoderBackend],
    want: Want<'_>,
    excluded: impl Fn(&str) -> bool,
) -> Vec<Candidate<'a>> {
    let mut all: Vec<Candidate<'a>> = backends
        .iter()
        .filter(|b| b.codecs().contains(&want.codec) && b.input() == want.input)
        .filter(|b| !excluded(b.name()))
        .flat_map(|&backend| {
            backend
                .devices()
                .into_iter()
                .map(move |device| Candidate { backend, device })
        })
        .filter(|c| {
            want.input != InputFormat::Gpu || want.frame_device.is_none_or(|d| d == c.device.id)
        })
        .collect();
    // Stable: within a rank, the backends' and devices' own order.
    all.sort_by_key(|c| {
        (
            want.chosen != Some(c.device.id.as_str()),
            !c.device.hardware,
        )
    });
    all
}

/// The device a GPU frame lives on, as an [`EncodeDevice::id`]; `None`
/// for frames in memory.
pub fn frame_device(frame: &Frame) -> Option<String> {
    match &frame.data {
        #[cfg(windows)]
        FrameData::Gpu(gpu) => crate::mf::device_id(&gpu.device),
        #[cfg(not(windows))]
        FrameData::Gpu(_) => None,
        FrameData::Cpu(_) => None,
    }
}

/// This OS's backends, hardware first.
pub fn backends() -> Vec<&'static dyn EncoderBackend> {
    vec![
        #[cfg(windows)]
        &crate::mf::MediaFoundation,
        #[cfg(target_os = "macos")]
        &crate::videotoolbox::VideoToolbox,
        #[cfg(all(target_os = "linux", feature = "vaapi"))]
        &crate::vaapi::Vaapi,
        &crate::openh264::OpenH264,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        name: &'static str,
        codecs: &'static [VideoCodec],
        input: InputFormat,
        devices: Vec<EncodeDevice>,
    }

    impl EncoderBackend for Fake {
        fn name(&self) -> &'static str {
            self.name
        }

        fn codecs(&self) -> &'static [VideoCodec] {
            self.codecs
        }

        fn input(&self) -> InputFormat {
            self.input
        }

        fn devices(&self) -> Vec<EncodeDevice> {
            self.devices.clone()
        }

        fn open(
            &self,
            _: &EncodeDevice,
            _: EncoderConfig,
            _: &Frame,
        ) -> Result<Opened, EncodeError> {
            Err(EncodeError::Unavailable("fake".into()))
        }
    }

    fn device(id: &str, hardware: bool) -> EncodeDevice {
        EncodeDevice {
            id: id.into(),
            name: id.into(),
            vendor: None,
            hardware,
        }
    }

    const H264: &[VideoCodec] = &[VideoCodec::H264];

    fn gpu(name: &'static str, ids: &[&str]) -> Fake {
        Fake {
            name,
            codecs: H264,
            input: InputFormat::Gpu,
            devices: ids.iter().map(|id| device(id, true)).collect(),
        }
    }

    fn cpu(name: &'static str, ids: &[&str], hardware: bool) -> Fake {
        Fake {
            name,
            codecs: H264,
            input: InputFormat::CpuBgra,
            devices: ids.iter().map(|id| device(id, hardware)).collect(),
        }
    }

    fn want(input: InputFormat) -> Want<'static> {
        Want {
            codec: VideoCodec::H264,
            input,
            frame_device: None,
            chosen: None,
        }
    }

    fn ids(c: &[Candidate<'_>]) -> Vec<String> {
        c.iter()
            .map(|c| format!("{}/{}", c.backend.name(), c.device.id))
            .collect()
    }

    /// CPU frames: hardware that takes them first (VA-API on Linux), the
    /// software encoder last, whatever the list's order.
    #[test]
    fn cpu_frames_go_to_hardware_first_then_software() {
        let (sw, va) = (
            cpu("openh264", &["cpu"], false),
            cpu("vaapi", &["renderD128"], true),
        );
        let mf = gpu("mf", &["igpu"]);
        let list: [&dyn EncoderBackend; 3] = [&sw, &mf, &va];
        let got = candidates(&list, want(InputFormat::CpuBgra), |_| false);
        assert_eq!(ids(&got), ["vaapi/renderD128", "openh264/cpu"]);
    }

    /// A GPU frame goes only to the device it lives on: there is no copy
    /// between GPUs yet.
    #[test]
    fn a_gpu_frame_stays_on_its_device() {
        let mf = gpu("mf", &["igpu", "dgpu"]);
        let sw = cpu("openh264", &["cpu"], false);
        let list: [&dyn EncoderBackend; 2] = [&mf, &sw];
        let w = Want {
            frame_device: Some("dgpu"),
            ..want(InputFormat::Gpu)
        };
        assert_eq!(ids(&candidates(&list, w, |_| false)), ["mf/dgpu"]);
        let unknown = Want {
            frame_device: None,
            ..want(InputFormat::Gpu)
        };
        assert_eq!(
            ids(&candidates(&list, unknown, |_| false)),
            ["mf/igpu", "mf/dgpu"],
            "a GPU frame of unknown device may try them all"
        );
    }

    /// The user's chosen device comes first; a choice that isn't there
    /// changes nothing.
    #[test]
    fn the_chosen_device_is_tried_first() {
        let a = cpu("a", &["a1", "a2"], true);
        let sw = cpu("openh264", &["cpu"], false);
        let list: [&dyn EncoderBackend; 2] = [&a, &sw];
        let w = |chosen| Want {
            chosen,
            ..want(InputFormat::CpuBgra)
        };
        assert_eq!(
            ids(&candidates(&list, w(Some("a2")), |_| false)),
            ["a/a2", "a/a1", "openh264/cpu"]
        );
        assert_eq!(
            ids(&candidates(&list, w(Some("cpu")), |_| false)),
            ["openh264/cpu", "a/a1", "a/a2"],
            "even the CPU, if chosen"
        );
        assert_eq!(
            ids(&candidates(&list, w(Some("gone")), |_| false)),
            ["a/a1", "a/a2", "openh264/cpu"]
        );
    }

    /// Backends given up, or that can't produce the codec, are left out.
    #[test]
    fn excluded_backends_and_other_codecs_are_left_out() {
        let va = cpu("vaapi", &["renderD128"], true);
        let sw = cpu("openh264", &["cpu"], false);
        let hevc = Fake {
            codecs: &[VideoCodec::Hevc],
            ..cpu("hevc", &["x"], true)
        };
        let list: [&dyn EncoderBackend; 3] = [&va, &hevc, &sw];
        let got = candidates(&list, want(InputFormat::CpuBgra), |b| b == "vaapi");
        assert_eq!(ids(&got), ["openh264/cpu"]);
    }

    /// The tablet hears the device's name, and that the CPU is software.
    #[test]
    fn encoder_info_names_the_device() {
        assert_eq!(
            EncoderInfo::new(&device("cpu", false), true),
            EncoderInfo {
                name: "cpu".into(),
                software: true,
                first_choice: true,
            }
        );
        let gpu = EncoderInfo::new(&device("igpu", true), false);
        assert!(!gpu.software && !gpu.first_choice);
    }

    /// Each OS lists its software encoder last and names are unique.
    #[test]
    fn this_os_ends_with_the_software_encoder() {
        let list = backends();
        assert_eq!(list.last().map(|b| b.name()), Some("openh264"));
        let mut names: Vec<_> = list.iter().map(|b| b.name()).collect();
        names.dedup();
        assert_eq!(names.len(), list.len());
    }
}
