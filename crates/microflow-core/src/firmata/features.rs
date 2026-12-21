//! Firmware features beyond `StandardFirmata` — what a node needs from the
//! board's firmware, and whether the board's capability response says it has
//! it.
//!
//! A board without an extension ignores its sysex in silence, so a Pixel or
//! Stepper node on stock firmware looks like it runs while nothing on the board
//! moves. Firmware that has the extension advertises a pin mode for it on every
//! digital pin of its `CAPABILITY_RESPONSE`, which the detection handshake
//! already reads and both hosts seed into the runtime (`supportedModes`):
//!
//! - Microflow's `StandardFirmata` (`flasher/hex/StandardFirmata`) writes
//!   `PIXEL_COMMAND` (`0x51`) as a mode on each digital pin.
//! - `ConfigurableFirmata`'s `AccelStepperFirmata::handleCapability` writes
//!   `PIN_MODE_STEPPER` (`0x08`) on each digital pin.
//! - Microflow's `StandardFirmata` 2.6 writes [`PIN_MODE_MICROFLOW_I2C`]
//!   (`0x76`) on its I2C pins: I2C streams with intervals of their own and the
//!   bus clock in `I2C_CONFIG`. Its "resolution" is the [`MicroflowFeatures`]
//!   bit set, which only the detection codec sees (the hosts' pin seed carries
//!   modes, not resolutions): the baud switch is decided in the probe.

use super::FirmataClient;
use std::fmt;

/// `PIN_MODE_STEPPER`, advertised by `ConfigurableFirmata`'s `AccelStepper`.
pub const PIN_MODE_STEPPER: u8 = 0x08;
/// The pin mode Microflow's `StandardFirmata` advertises for its WS2812 support
/// (it reuses node-pixel's `PIXEL_COMMAND` sysex id).
pub const PIN_MODE_PIXEL: u8 = 0x51;

/// The pin mode Microflow's `StandardFirmata` advertises on its I2C pins for
/// its I2C extensions (the `I2C_REQUEST` sysex id). See the module docs.
pub const PIN_MODE_MICROFLOW_I2C: u8 = 0x76;

/// What Microflow's firmware extensions a board has: the "resolution" of its
/// [`PIN_MODE_MICROFLOW_I2C`] capability entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MicroflowFeatures(u8);

impl MicroflowFeatures {
    /// I2C streams: a continuous read with an interval of its own, re-armed
    /// in place, stopped by address and register.
    pub const STREAMS: u8 = 0x01;
    /// The bus clock in `I2C_CONFIG` (and the delay as given, 0 included).
    pub const I2C_CLOCK: u8 = 0x02;
    /// `MICROFLOW_BAUD`: the serial baud switches in a running session.
    pub const BAUD: u8 = 0x04;
    /// A confirmed baud survives a reset: the board boots at it and announces
    /// there, and goes back to 57600 when no host confirms it again.
    pub const BAUD_RESUME: u8 = 0x08;

    #[must_use]
    pub fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
    #[must_use]
    pub fn streams(self) -> bool {
        self.0 & Self::STREAMS != 0
    }
    #[must_use]
    pub fn i2c_clock(self) -> bool {
        self.0 & Self::I2C_CLOCK != 0
    }
    #[must_use]
    pub fn baud(self) -> bool {
        self.0 & Self::BAUD != 0
    }
    #[must_use]
    pub fn baud_resume(self) -> bool {
        self.0 & Self::BAUD_RESUME != 0
    }
}

/// A firmware extension a node depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirmwareFeature {
    /// WS2812 (`NeoPixel`) LED strips (sysex `0x51`).
    Pixel,
    /// `AccelStepper` motors (sysex `0x62`).
    AccelStepper,
}

impl FirmwareFeature {
    /// The pin mode firmware with this feature advertises in its capability
    /// response.
    #[must_use]
    pub fn pin_mode(self) -> u8 {
        match self {
            Self::Pixel => PIN_MODE_PIXEL,
            Self::AccelStepper => PIN_MODE_STEPPER,
        }
    }
}

/// What the user sees on the node's badge, after "Could not set up on the
/// board: ".
impl fmt::Display for FirmwareFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pixel => {
                "this board's firmware does not support LED strips. Flash Microflow's \
                 StandardFirmata (see \"Flash firmware manually\")"
            }
            Self::AccelStepper => {
                "this board's firmware does not support stepper motors. Flash \
                 ConfigurableFirmata with AccelStepperFirmata"
            }
        })
    }
}

impl FirmataClient {
    /// Whether the board's firmware has `feature`: `Some(true)` when any pin
    /// advertises its mode, `Some(false)` when the capability table is known
    /// and none does, `None` when there is no capability table to judge by (a
    /// seed without `supportedModes`, or no response yet) — never a false alarm.
    #[must_use]
    pub fn supports(&self, feature: FirmwareFeature) -> Option<bool> {
        self.profile.any_pin_supports(feature.pin_mode())
    }

    /// Microflow's firmware extensions, from the capability response this
    /// codec decoded itself (the resolution is the bit set). A seeded profile
    /// carries no resolutions: see [`has_i2c_streams`](Self::has_i2c_streams).
    #[must_use]
    pub fn microflow_features(&self) -> MicroflowFeatures {
        let bits = (0..self.profile.len())
            .filter_map(|pin| self.profile.caps(pin as u8))
            .flat_map(|caps| caps.modes.iter())
            .filter(|m| m.mode == PIN_MODE_MICROFLOW_I2C)
            .fold(0, |bits, m| bits | m.resolution);
        MicroflowFeatures::from_bits(bits)
    }

    /// Whether the board takes I2C streams and the bus clock: any pin
    /// advertises [`PIN_MODE_MICROFLOW_I2C`]. Works on the runtime's seeded
    /// profile, which knows modes but not resolutions; every firmware that
    /// advertises the mode has both.
    #[must_use]
    pub fn has_i2c_streams(&self) -> bool {
        self.profile.any_pin_supports(PIN_MODE_MICROFLOW_I2C) == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmata::{Mode, PinCaps, PinProfile, MODE_INPUT, MODE_OUTPUT};

    fn client(modes: &[u8]) -> FirmataClient {
        let mut c = FirmataClient::new();
        let pin = PinCaps {
            modes: modes.iter().map(|&mode| Mode { mode, resolution: 1 }).collect(),
            ..PinCaps::default()
        };
        c.set_profile(PinProfile::new(vec![PinCaps::default(), pin]));
        c
    }

    #[test]
    fn a_feature_is_supported_when_any_pin_advertises_its_mode() {
        let c = client(&[MODE_INPUT, MODE_OUTPUT, PIN_MODE_PIXEL]);
        assert_eq!(c.supports(FirmwareFeature::Pixel), Some(true));
        assert_eq!(c.supports(FirmwareFeature::AccelStepper), Some(false));
    }

    #[test]
    fn microflow_features_are_the_resolution_of_the_i2c_pins_mode() {
        let mut c = FirmataClient::new();
        let i2c = |bits| PinCaps {
            modes: vec![Mode { mode: MODE_INPUT, resolution: 1 }, Mode { mode: PIN_MODE_MICROFLOW_I2C, resolution: bits }],
            ..PinCaps::default()
        };
        c.set_profile(PinProfile::new(vec![PinCaps::default(), i2c(0x07), i2c(0x07)]));
        let features = c.microflow_features();
        assert!(features.streams() && features.i2c_clock() && features.baud());
        assert!(c.has_i2c_streams());
        // A native-USB board has no baud to switch.
        c.set_profile(PinProfile::new(vec![i2c(0x03)]));
        assert!(!c.microflow_features().baud());
        // Stock firmware.
        assert_eq!(client(&[MODE_INPUT]).microflow_features(), MicroflowFeatures::default());
        assert!(!client(&[MODE_INPUT]).has_i2c_streams());
    }

    #[test]
    fn a_seeded_profile_still_shows_the_streams() {
        // The hosts' seed keeps modes, not resolutions.
        let mut c = FirmataClient::new();
        c.set_profile(PinProfile::from_pin_infos(&[crate::firmata::PinInfo {
            pin: 18,
            supported_modes: vec![6, PIN_MODE_MICROFLOW_I2C],
            analog_channel: 4,
        }]));
        assert!(c.has_i2c_streams());
    }

    #[test]
    fn without_a_capability_table_there_is_no_verdict() {
        assert_eq!(FirmataClient::new().supports(FirmwareFeature::Pixel), None);
        assert_eq!(client(&[]).supports(FirmwareFeature::AccelStepper), None);
    }
}
