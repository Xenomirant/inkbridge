//! Helpers for the iPad app, kept here so they are tested with the rest of
//! the core: the H.264 stream in the form Apple's decoder takes, and
//! Apple Pencil angles as the protocol's tilt.

/// One frame of the host's Annex-B H.264 stream, split for VideoToolbox:
/// the parameter sets (to build a format description) and the remaining
/// NAL units, each prefixed with its 4-byte big-endian length (AVCC).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AvcFrame {
    /// Sequence parameter set, when the frame carries one (keyframes).
    pub sps: Option<Vec<u8>>,
    /// Picture parameter set, when the frame carries one.
    pub pps: Option<Vec<u8>>,
    /// The other NAL units, length-prefixed; access unit delimiters dropped.
    pub sample: Vec<u8>,
}

const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

/// The NAL units of an Annex-B byte stream (start codes of 3 or 4 bytes).
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
            // A 4-byte start code leaves a zero before the next unit's 3-byte one.
            let mut unit = &data[start..end];
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|u| !u.is_empty())
        .collect()
}

/// Splits one Annex-B access unit for VideoToolbox.
#[uniffi::export]
pub fn avc_frame(data: Vec<u8>) -> AvcFrame {
    let mut frame = AvcFrame {
        sps: None,
        pps: None,
        sample: Vec::with_capacity(data.len() + 16),
    };
    for unit in nal_units(&data) {
        match unit[0] & 0x1F {
            NAL_SPS => frame.sps = Some(unit.to_vec()),
            NAL_PPS => frame.pps = Some(unit.to_vec()),
            NAL_AUD => {}
            _ => {
                let len = u32::try_from(unit.len()).unwrap_or(u32::MAX);
                frame.sample.extend_from_slice(&len.to_be_bytes());
                frame.sample.extend_from_slice(unit);
            }
        }
    }
    frame
}

/// Tilt in the protocol's convention (degrees per axis, as Windows and the
/// W3C Pointer Events spec: +x = the pen's top leans right, +y = leans
/// towards the user).
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct Tilt {
    pub x: f32,
    pub y: f32,
}

/// Apple Pencil angles (radians) as tilt: `altitude` from the screen's
/// plane (π/2 = upright), `azimuth` the direction the pencil points in the
/// view (0 = right, increasing towards the bottom of the screen). The W3C
/// conversion from altitude/azimuth to tilt.
#[uniffi::export]
pub fn pencil_tilt(altitude: f32, azimuth: f32) -> Tilt {
    let altitude = f64::from(altitude).clamp(0.01, std::f64::consts::FRAC_PI_2);
    let azimuth = f64::from(azimuth);
    let t = altitude.tan();
    #[expect(clippy::cast_possible_truncation, reason = "degrees fit in f32")]
    Tilt {
        x: (azimuth.cos() / t).atan().to_degrees() as f32,
        y: (azimuth.sin() / t).atan().to_degrees() as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};

    #[test]
    fn a_keyframe_splits_into_parameter_sets_and_a_length_prefixed_sample() {
        // AUD, SPS, PPS with 4-byte start codes; an IDR slice with a 3-byte one.
        let data = [
            0, 0, 0, 1, 0x09, 0xF0, //
            0, 0, 0, 1, 0x67, 1, 2, 3, //
            0, 0, 0, 1, 0x68, 4, 5, //
            0, 0, 1, 0x65, 9, 9, 9, 9,
        ];
        let f = avc_frame(data.to_vec());
        assert_eq!(f.sps.as_deref(), Some(&[0x67, 1, 2, 3][..]));
        assert_eq!(f.pps.as_deref(), Some(&[0x68, 4, 5][..]));
        assert_eq!(f.sample, [0, 0, 0, 5, 0x65, 9, 9, 9, 9]);
    }

    #[test]
    fn a_delta_frame_has_no_parameter_sets_and_keeps_every_slice() {
        let data = [0, 0, 0, 1, 0x41, 7, 0, 0, 0, 1, 0x41, 8, 8];
        let f = avc_frame(data.to_vec());
        assert_eq!((f.sps, f.pps), (None, None));
        assert_eq!(f.sample, [0, 0, 0, 2, 0x41, 7, 0, 0, 0, 3, 0x41, 8, 8]);
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn an_upright_pencil_has_no_tilt_and_a_leaning_one_tilts_its_way() {
        let up = pencil_tilt(FRAC_PI_2, 0.0);
        assert!(close(up.x, 0.0) && close(up.y, 0.0), "{up:?}");
        // 45° from the screen, pointing right: +45° on x.
        let right = pencil_tilt(FRAC_PI_4, 0.0);
        assert!(close(right.x, 45.0) && close(right.y, 0.0), "{right:?}");
        // Pointing to the bottom of the screen (towards the user): +y.
        let down = pencil_tilt(FRAC_PI_4, FRAC_PI_2);
        assert!(close(down.x, 0.0) && close(down.y, 45.0), "{down:?}");
        let left = pencil_tilt(FRAC_PI_4, PI);
        assert!(close(left.x, -45.0), "{left:?}");
        // Lying flat is clamped, not infinite.
        assert!(pencil_tilt(0.0, 0.0).x < 90.0);
    }
}
