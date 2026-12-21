//! Embedded `StandardFirmata` firmware images, shared by the desktop flasher
//! and the browser (via wasm). Each is the compiled `.hex` for that board's
//! MCU; the flasher parses it with [`super::hex::parse`] and programs the bytes.
//!
//! The images are built from
//! `apps/web/src-tauri/src/flasher/hex/StandardFirmata/` by
//! `scripts/build-firmata.sh` (Docker, pinned toolchain).

use super::BoardType;

/// The firmware name the bundled images report (`REPORT_FIRMWARE`): the
/// sketch's file name, as `Firmata.setFirmwareVersion` takes it from `__FILE__`.
pub const BUNDLED_FIRMWARE_NAME: &str = "StandardFirmata.ino";

/// The firmware version the bundled images report
/// (`MICROFLOW_FIRMWARE_*_VERSION` in the sketch). 2.5 is upstream
/// `StandardFirmata` (version blink at boot, I2C reads on the sampling
/// interval only); 2.6 adds no blink, I2C streams, the bus clock and the baud
/// switch (`docs/proposals/firmata-i2c-speed.md`); 2.7 keeps a confirmed baud
/// across a reset. Raised together with the sketch whenever the images
/// change, so the app can offer the new one.
pub const BUNDLED_FIRMWARE_VERSION: (u8, u8) = (2, 7);

/// True when a board reports an older build of the bundled firmware: the same
/// name and a lower version than [`BUNDLED_FIRMWARE_VERSION`]. Anything else —
/// another sketch, a newer or unparsable version — is left alone.
#[must_use]
pub fn is_outdated_bundled_firmware(name: &str, version: &str) -> bool {
    if name != BUNDLED_FIRMWARE_NAME {
        return false;
    }
    let Some((major, minor)) = version.split_once('.') else { return false };
    match (major.parse::<u8>(), minor.parse::<u8>()) {
        (Ok(major), Ok(minor)) => (major, minor) < BUNDLED_FIRMWARE_VERSION,
        _ => false,
    }
}

/// `"<name> <version>"` when a board reports an older build of the bundled
/// firmware ([`is_outdated_bundled_firmware`]): what both hosts feed the
/// bring-up machine as `ProbeOutdated`.
#[must_use]
pub fn outdated_bundled_firmware(name: &str, version: &str) -> Option<String> {
    is_outdated_bundled_firmware(name, version).then(|| format!("{name} {version}"))
}

/// `StandardFirmata` for the Arduino Uno (`ATmega328P`).
pub const UNO: &str = include_str!("firmware/uno.hex");
/// `StandardFirmata` for the Arduino Nano (same `ATmega328P` image as the Uno).
pub const NANO: &str = include_str!("firmware/nano.hex");
/// `StandardFirmata` for the Arduino Mega (`ATmega2560`).
pub const MEGA: &str = include_str!("firmware/mega.hex");
/// `StandardFirmata` for the Arduino Leonardo (`ATmega32U4`).
pub const LEONARDO: &str = include_str!("firmware/leonardo.hex");
/// `StandardFirmata` for the Arduino Micro (`ATmega32U4`).
pub const MICRO: &str = include_str!("firmware/micro.hex");

/// The `StandardFirmata` hex content for a board type.
#[must_use]
pub fn standard_firmata_hex(board_type: BoardType) -> &'static str {
    match board_type {
        BoardType::Uno => UNO,
        BoardType::Nano | BoardType::NanoNew => NANO,
        BoardType::Mega => MEGA,
        BoardType::Leonardo => LEONARDO,
        BoardType::Micro => MICRO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_older_build_of_the_bundled_firmware_is_outdated() {
        assert!(is_outdated_bundled_firmware("StandardFirmata.ino", "2.5"));
        assert!(is_outdated_bundled_firmware("StandardFirmata.ino", "1.9"));
        assert!(is_outdated_bundled_firmware("StandardFirmata.ino", "2.6"));
        assert!(!is_outdated_bundled_firmware("StandardFirmata.ino", "2.7"));
        assert!(!is_outdated_bundled_firmware("StandardFirmata.ino", "2.10"), "decimal, not octal");
        assert!(!is_outdated_bundled_firmware("StandardFirmataPlus.ino", "2.5"), "another sketch");
        assert!(!is_outdated_bundled_firmware("ConfigurableFirmata.ino", "2.5"));
        assert!(!is_outdated_bundled_firmware("StandardFirmata.ino", "two"));
        assert_eq!(
            outdated_bundled_firmware("StandardFirmata.ino", "2.5").as_deref(),
            Some("StandardFirmata.ino 2.5")
        );
        assert_eq!(outdated_bundled_firmware("StandardFirmata.ino", "2.7"), None);
    }
}
