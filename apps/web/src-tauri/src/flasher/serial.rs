//! The flasher's serial seam: everything it asks of the machine.
//!
//! Two adapters: [`SystemSerial`] (the OS, through `serialport`) and, in tests,
//! `SimSerial` (a modelled board behind a recording port).

use std::time::{Duration, Instant};

/// Serial ports and time, as the flasher needs them.
pub(super) trait SerialHost {
    /// Open `port_name` at `baud`; `timeout` is how long one read waits for
    /// bytes. The open is exclusive: a port that is still open elsewhere, this
    /// process included, cannot be opened again.
    fn open(
        &self,
        port_name: &str,
        baud: u32,
        timeout: Duration,
    ) -> serialport::Result<Box<dyn serialport::SerialPort>>;

    /// The names of the serial ports present right now.
    fn port_names(&self) -> serialport::Result<Vec<String>>;

    /// What identifies the device behind `port_name` from one flash to the
    /// next: its USB ids and serial number where it has them, with the port
    /// name for a device without a serial number (two identical clones differ
    /// only in the port they are on).
    fn device_key(&self, port_name: &str) -> String {
        port_name.to_string()
    }

    /// Block for `duration`.
    fn sleep(&self, duration: Duration);

    /// The time now, on the clock that `sleep` and a port's reads run on.
    fn now(&self) -> Instant;
}

/// The real machine.
pub(super) struct SystemSerial;

impl SerialHost for SystemSerial {
    fn open(
        &self,
        port_name: &str,
        baud: u32,
        timeout: Duration,
    ) -> serialport::Result<Box<dyn serialport::SerialPort>> {
        serialport::new(port_name, baud).timeout(timeout).open()
    }

    fn port_names(&self) -> serialport::Result<Vec<String>> {
        Ok(serialport::available_ports()?.into_iter().map(|p| p.port_name).collect())
    }

    fn device_key(&self, port_name: &str) -> String {
        let usb = serialport::available_ports().ok().and_then(|ports| {
            ports.into_iter().find(|p| p.port_name == port_name).and_then(|p| match p.port_type {
                serialport::SerialPortType::UsbPort(usb) => Some(usb),
                _ => None,
            })
        });
        match usb {
            Some(serialport::UsbPortInfo { vid, pid, serial_number: Some(serial), .. }) => {
                format!("{vid:04x}:{pid:04x}:{serial}")
            }
            Some(usb) => format!("{:04x}:{:04x}@{port_name}", usb.vid, usb.pid),
            None => port_name.to_string(),
        }
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}
