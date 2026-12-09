//! Hardware smoke: the desktop flasher on a real board.
//!
//! The modelled bootloaders this module is tested against are transcriptions.
//! This is the check that a real bootloader agrees with them: it flashes
//! `StandardFirmata` and then asks the board for Firmata.
//!
//! It overwrites the firmware on a board, so it never picks one: it is
//! `#[ignore]`d, and even under `--ignored` it does nothing until both the
//! port and the board type are named.
//!
//! ```sh
//! # from apps/web; runs first in the hardware smoke suite, then the runtime
//! # tests run on the freshly flashed board
//! MICROFLOW_HW_PORT=/dev/cu.usbserial-2110 MICROFLOW_HW_FLASH=nano bun run smoke:hardware
//! ```
//!
//! `MICROFLOW_HW_FLASH` is a board id (`uno`, `nano`, `nanoNew`, `mega`,
//! `leonardo`, `micro`). One board per protocol covers the flasher: an Uno or
//! Nano (`STK500v1`), a Mega 2560 (`STK500v2`), a Leonardo or Micro (AVR109).
//! On a Nano, running it once as `nano` and once as `nanoNew` also covers the
//! baud fallback: one of the two starts at the wrong rate.

use super::{BoardType, Flasher};
use std::time::{Duration, Instant};

#[test]
#[ignore = "flashes a real board: set MICROFLOW_HW_PORT and MICROFLOW_HW_FLASH"]
fn flashes_standard_firmata_and_the_board_then_answers_firmata() {
    let Ok(board_id) = std::env::var("MICROFLOW_HW_FLASH") else {
        eprintln!("MICROFLOW_HW_FLASH is not set: no board was flashed");
        return;
    };
    let board = BoardType::from_id(&board_id)
        .unwrap_or_else(|| panic!("MICROFLOW_HW_FLASH={board_id} is not a board id"));
    let port = std::env::var("MICROFLOW_HW_PORT")
        .expect("MICROFLOW_HW_PORT must name the port to flash; the flash check never picks one");

    // A failed probe comes first in the app, and closes its port on the way
    // out: the flash follows with nothing in between.
    drop(serialport::new(&port, 57_600).timeout(Duration::from_millis(10)).open());
    let flashing = Instant::now();
    Flasher::flash_standard_firmata(&port, board)
        .unwrap_or_else(|e| panic!("flashing {board_id} on {port} failed: {e}"));
    let flashed = Instant::now();

    // The board reboots into the fresh sketch, as after a flash in the app: a
    // board that keeps its port is probed at once, and the probe waits for the
    // sketch's announcement.
    std::thread::sleep(Duration::from_millis(u64::from(microflow_core::flasher::post_flash_wait_ms(Some(board)))));
    let detected = crate::hardware::detect_firmata(&port);
    eprintln!(
        "flash {board_id}: {:.2?}; flash end → Firmata answering: {:.2?}; total {:.2?}",
        flashed - flashing,
        flashed.elapsed(),
        flashing.elapsed()
    );
    let Some(crate::hardware::BoardState::Connected { firmware_name, firmware_version, .. }) = detected.map(|d| d.state)
    else {
        panic!("flashed {board_id} on {port}, but it does not answer Firmata");
    };
    eprintln!("the board reports {firmware_name} {firmware_version}");
}
