//! Endpoint descriptions and VB-CABLE detection by endpoint name (ADR-0001).

use serde::{Deserialize, Serialize};

use crate::format::{FormatCheck, MixFormat};
use crate::period::PeriodReport;

/// Data-flow direction of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Playback endpoint (`eRender`).
    Render,
    /// Recording endpoint (`eCapture`).
    Capture,
}

/// `DEVICE_STATE_*` of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointState {
    /// Present and enabled; the only state that can be opened.
    Active,
    /// Disabled by the user in Sound settings.
    Disabled,
    /// Driver installed but hardware absent.
    NotPresent,
    /// Jack-detecting endpoint with nothing plugged in.
    Unplugged,
    /// Unrecognised state bits.
    Unknown,
}

impl EndpointState {
    /// Decode a `DEVICE_STATE` value.
    pub fn from_bits(bits: u32) -> Self {
        match bits {
            0x1 => Self::Active,
            0x2 => Self::Disabled,
            0x4 => Self::NotPresent,
            0x8 => Self::Unplugged,
            _ => Self::Unknown,
        }
    }
}

/// Windows default-device roles (`ERole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultRole {
    /// `eConsole`: the "default device" shown in Sound settings.
    Console,
    /// `eMultimedia`.
    Multimedia,
    /// `eCommunications`: the "default communications device".
    Communications,
}

/// Which side of VB-CABLE an endpoint is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VbCableRole {
    /// "CABLE Input": render endpoint the game is routed to.
    Input,
    /// "CABLE Output": capture endpoint gamemix reads.
    Output,
}

/// Recognise the free VB-CABLE's endpoints by friendly name.
///
/// Matches `CABLE Input` on render endpoints and `CABLE Output` on capture endpoints,
/// case-insensitively, either alone or followed by a parenthesised interface name, e.g.
/// `CABLE Input (VB-Audio Virtual Cable)`. The paid A+B / C+D cables (`CABLE-A Input`, ...) are
/// deliberately not matched, and neither is a name that merely contains the words.
pub fn vb_cable_role(friendly_name: &str, direction: Direction) -> Option<VbCableRole> {
    let (prefix, role) = match direction {
        Direction::Render => ("cable input", VbCableRole::Input),
        Direction::Capture => ("cable output", VbCableRole::Output),
    };
    let name = friendly_name.trim().to_lowercase();
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let rest = collapsed.strip_prefix(prefix)?;
    if rest.is_empty() || rest.starts_with(" (") || rest.starts_with('(') {
        Some(role)
    } else {
        None
    }
}

/// A friendly name the selftest can show and match: `Err` (recorded as an endpoint error) when
/// it is empty or only whitespace.
pub fn check_friendly_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        Err("empty friendly name; VB-CABLE detection impossible for this endpoint".to_owned())
    } else {
        Ok(())
    }
}

/// Where an endpoint's [`MixFormat`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatSource {
    /// `IAudioClient::GetMixFormat` (render endpoints and VB-CABLE Output): the format gamemix
    /// would open the stream with.
    MixFormat,
    /// The endpoint's `PKEY_AudioEngine_DeviceFormat` property (other capture endpoints, read
    /// without activating an audio client so no microphone is opened): the shared-mode device
    /// format, which may differ from the mix format in sample encoding.
    DeviceFormatProperty,
}

/// Everything the selftest learns about one endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointInfo {
    /// Endpoint ID string (`IMMDevice::GetId`).
    pub id: String,
    /// Friendly name, e.g. `Headphones (USB Audio)`.
    pub name: String,
    /// Render or capture.
    pub direction: Direction,
    /// Device state.
    pub state: EndpointState,
    /// Roles for which this endpoint is the Windows default.
    pub default_roles: Vec<DefaultRole>,
    /// Set when the name identifies a VB-CABLE endpoint.
    pub vb_cable: Option<VbCableRole>,
    /// Shared-mode format (active endpoints only); see `format_source`.
    pub mix_format: Option<MixFormat>,
    /// Where `mix_format` was read from.
    pub format_source: Option<FormatSource>,
    /// 48 kHz / stereo verdict for `mix_format`.
    pub format_check: Option<FormatCheck>,
    /// Period probes (active render endpoints and VB-CABLE Output only).
    pub periods: Option<PeriodReport>,
    /// Probe failures for this endpoint (property store, activation, mix format).
    pub errors: Vec<String>,
}

impl EndpointInfo {
    /// Whether the endpoint can be opened.
    pub fn is_active(&self) -> bool {
        self.state == EndpointState::Active
    }

    /// Whether this is the Windows default device for `role`.
    pub fn is_default(&self, role: DefaultRole) -> bool {
        self.default_roles.contains(&role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_vb_cable_names_and_variants() {
        use Direction::{Capture, Render};
        for name in [
            "CABLE Input",
            "CABLE Input (VB-Audio Virtual Cable)",
            "cable input (vb-audio virtual cable)",
            "  CABLE   Input  (VB-Audio Virtual Cable) ",
            "CABLE Input(VB-Audio Virtual Cable)",
        ] {
            assert_eq!(
                vb_cable_role(name, Render),
                Some(VbCableRole::Input),
                "{name}"
            );
            assert_eq!(
                vb_cable_role(name, Capture),
                None,
                "{name} is not a capture name"
            );
        }
        for name in ["CABLE Output", "CABLE Output (VB-Audio Virtual Cable)"] {
            assert_eq!(
                vb_cable_role(name, Capture),
                Some(VbCableRole::Output),
                "{name}"
            );
            assert_eq!(
                vb_cable_role(name, Render),
                None,
                "{name} is not a render name"
            );
        }
    }

    #[test]
    fn rejects_lookalikes() {
        for name in [
            "",
            "CABLE",
            "CABLE Inputs",
            "My CABLE Input",
            "CABLE-A Input (VB-Audio Cable A)",
            "CABLE In 16ch (VB-Audio Virtual Cable)",
            "Speakers (VB-Audio Virtual Cable)",
            "Headphones (Realtek(R) Audio)",
        ] {
            assert_eq!(vb_cable_role(name, Direction::Render), None, "{name}");
            assert_eq!(vb_cable_role(name, Direction::Capture), None, "{name}");
        }
    }

    #[test]
    fn empty_friendly_names_are_errors() {
        assert!(check_friendly_name("Headphones").is_ok());
        for name in ["", "   ", "\t"] {
            assert!(check_friendly_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn decodes_device_state() {
        assert_eq!(EndpointState::from_bits(1), EndpointState::Active);
        assert_eq!(EndpointState::from_bits(2), EndpointState::Disabled);
        assert_eq!(EndpointState::from_bits(4), EndpointState::NotPresent);
        assert_eq!(EndpointState::from_bits(8), EndpointState::Unplugged);
        assert_eq!(EndpointState::from_bits(3), EndpointState::Unknown);
    }
}
