//! Firmware Flasher Module
//!
//! Flashes firmware (like `StandardFirmata`) onto Arduino boards.
//!
//! The bootloader protocols (`STK500v1`, `STK500v2`, AVR109) are not here: they
//! are the sans-IO `FlashDriver`s in `microflow_core::flasher`, shared with the
//! browser. This module is the desktop's executor of those drivers: it carries
//! their steps out on a serial port.
//!
//! ```text
//! flasher/
//! ├── mod.rs           - Public API: parse the hex, pick the driver, run it
//! ├── executor.rs      - Runs a FlashDriver's steps on a serial port
//! ├── baud_memory.rs   - The bootloader baud each device last answered at
//! ├── serial.rs        - SerialHost: the seam to the OS's serial ports
//! ├── sim_serial.rs    - Test adapter of that seam: a modelled board
//! ├── hardware_smoke.rs - Ignored test: flash a real board
//! ├── commands.rs      - Tauri command handlers
//! └── types.rs         - Command result payloads
//! ```
//!
//! The board catalogue, the embedded firmware, the hex parser and the error
//! type are core's too.

mod baud_memory;
mod executor;
#[cfg(test)]
mod hardware_smoke;
mod serial;
#[cfg(test)]
mod sim_serial;
#[cfg(test)]
mod tests;
mod types;

// Public modules
pub mod commands;

pub use microflow_core::flasher::{BoardConfig, BoardType, FlashError, FlashProgress};
pub use types::FlashResult;

use microflow_core::flasher::{bootloader_baud_is_a_guess, firmware, hex, new_driver_starting_at};
use baud_memory::BootloaderBauds;
use std::path::Path;
use std::sync::OnceLock;
use serial::{SerialHost, SystemSerial};

/// Main flasher interface - orchestrates the flashing process
pub struct Flasher;

impl Flasher {
    /// Keep the bootloader baud each device answered at in `data_dir`, so the
    /// next run of the app starts there too.
    pub fn remember_bauds_in(data_dir: &Path) {
        bootloader_bauds().persist_to(data_dir.join(baud_memory::FILE_NAME));
    }

    /// Flash firmware to a board
    pub fn flash(
        port_name: &str,
        board_type: BoardType,
        hex_content: &str,
    ) -> Result<FlashResult, FlashError> {
        Self::flash_reporting(port_name, board_type, hex_content, &mut |_| {})
    }

    /// [`flash`](Self::flash), telling `on_progress` where it is (at most ten
    /// times a second, and at every new phase).
    pub fn flash_reporting(
        port_name: &str,
        board_type: BoardType,
        hex_content: &str,
        on_progress: &mut dyn FnMut(FlashProgress),
    ) -> Result<FlashResult, FlashError> {
        let config = BoardConfig::find(board_type);

        log::info!(
            "Flashing {:?} on {} using {:?} protocol",
            board_type,
            port_name,
            config.protocol
        );

        let hex_data = hex::parse(hex_content)?;
        log::info!("Parsed {} bytes from hex file", hex_data.len());

        flash_image(&SystemSerial, bootloader_bauds(), port_name, board_type, &hex_data, on_progress)?;

        Ok(FlashResult {
            success: true,
            message: "Firmware flashed successfully".to_string(),
            board: format!("{board_type:?}"),
            port: port_name.to_string(),
        })
    }

    /// Flash `StandardFirmata` to a board (auto-selects the correct hex file)
    pub fn flash_standard_firmata(
        port_name: &str,
        board_type: BoardType,
    ) -> Result<FlashResult, FlashError> {
        Self::flash_standard_firmata_reporting(port_name, board_type, &mut |_| {})
    }

    /// [`flash_standard_firmata`](Self::flash_standard_firmata), telling
    /// `on_progress` where it is.
    pub fn flash_standard_firmata_reporting(
        port_name: &str,
        board_type: BoardType,
        on_progress: &mut dyn FnMut(FlashProgress),
    ) -> Result<FlashResult, FlashError> {
        let hex_content = firmware::standard_firmata_hex(board_type);

        log::info!("Flashing StandardFirmata to {board_type:?} on {port_name}");
        Self::flash_reporting(port_name, board_type, hex_content, on_progress)
    }

    /// Detect board type from USB VID/PID and flash `StandardFirmata`
    pub fn auto_flash_firmata(
        port_name: &str,
        vid: u16,
        pid: u16,
    ) -> Result<FlashResult, FlashError> {
        let board_type = BoardConfig::detect_from_usb(vid, pid)
            .ok_or_else(|| FlashError::UnsupportedBoard(format!("VID:{vid:04x} PID:{pid:04x}")))?;

        log::info!(
            "Auto-detected board type {board_type:?} from VID:{vid:04x} PID:{pid:04x}"
        );

        Self::flash_standard_firmata(port_name, board_type)
    }
}

/// The app's memory of bootloader bauds (see [`baud_memory`]): in memory
/// until [`Flasher::remember_bauds_in`] gives it a file.
fn bootloader_bauds() -> &'static BootloaderBauds {
    static BAUDS: OnceLock<BootloaderBauds> = OnceLock::new();
    BAUDS.get_or_init(BootloaderBauds::default)
}

/// Program the raw flash `image` onto the board on `port_name`, through `host`:
/// the board's core driver, run by the desktop executor. Starts at the baud
/// `remembered` holds for the device, and leaves the one that worked there.
fn flash_image(
    host: &dyn SerialHost,
    remembered: &BootloaderBauds,
    port_name: &str,
    board_type: BoardType,
    image: &[u8],
    on_progress: &mut dyn FnMut(FlashProgress),
) -> Result<(), FlashError> {
    let guessed = bootloader_baud_is_a_guess(board_type);
    let key = host.device_key(port_name);
    let known = guessed.then(|| remembered.get(&key)).flatten();
    if let Some(baud) = known {
        log::info!("{key}: the bootloader last answered at {baud} baud; starting there");
    }
    let baud = known.unwrap_or(BoardConfig::find(board_type).baud_rate);
    let mut driver = new_driver_starting_at(board_type, image.to_vec(), known);
    let answered_at = executor::run(host, port_name, baud, driver.as_mut(), on_progress)?;
    if guessed {
        remembered.set(&key, answered_at);
    }
    Ok(())
}
