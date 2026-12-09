//! I2C Device Component - Input
//!
//! Generic I2C device node that can read from and write to any I2C peripheral.
//! Uses Firmata's I2C protocol via the [`BoardWriter`](crate::runtime::BoardWriter) surface.
//!
//! ## Lifecycle
//! 1. `initialize()` — Sends `I2C_CONFIG`, then writes the register address and
//!    starts a continuous read for the configured number of bytes.
//! 2. The runtime's inbound path drains `I2cReply` frames and routes them here
//!    via the typed `HardwareComponent::on_i2c_reply` callback (see `CONTEXT.md`
//!    § Hardware Callback).

use super::config::{fold_bytes, ByteDecode, I2cDeviceConfig, OutputFormat};
use crate::runtime::{
    BoardWiring, Component, ComponentBase, ComponentBuilder, ComponentValue, DiagnosticLevel,
    HardwareComponent, I2cContinuousRead, ListenerWiring, RuntimeContext, RuntimeError,
};

pub(crate) struct I2cDevice {
    base: ComponentBase,
    config: I2cDeviceConfig,
    initialized: bool,
    /// Whether the node is currently showing a short-read fault, so a diagnostic
    /// is raised/cleared only on a transition (not every 100ms poll).
    faulted: bool,
}

impl I2cDevice {
    #[must_use]
    pub(crate) fn new(id: String, config: I2cDeviceConfig) -> Self {
        Self {
            base: ComponentBase::new(id, ComponentValue::Number(0.0)),
            config,
            initialized: false,
            faulted: false,
        }
    }

    /// One-time I2C writes this device needs before it produces data. Thin wrapper
    /// over the ungated [`super::config::device_init_writes`] table so
    /// the live runtime and the generated sketch stay byte-identical — sent once in
    /// `initialize()`.
    fn device_init_writes(&self) -> &'static [&'static [u8]] {
        super::config::device_init_writes(&self.config.device)
    }

    /// The register actually streamed, with the hold-master → no-hold safety
    /// override. Thin wrapper over the shared
    /// [`super::config::effective_register`] (see there for why a stale
    /// hold-master 0xE3/0xE5 must be remapped before it can hang the AVR bus).
    fn effective_register(&self) -> u8 {
        super::config::effective_register(
            &self.config.device,
            self.config.address,
            self.config.register,
        )
    }

    /// Send a one-shot I2C read: write register address, then read N bytes.
    fn request_read(&self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        // Write the register address first (sets the device's internal pointer).
        // Use the no-hold-safe register so a stale hold-master SHT2x value can't
        // hang the bus (see `effective_register`).
        let register = self.effective_register();
        if register != 0 {
            ctx.i2c().i2c_write(i32::from(self.config.address), &[register])?;
        }
        // Request a read
        ctx.i2c()
            .i2c_read(i32::from(self.config.address), i32::from(self.config.read_length))?;
        Ok(())
    }
}

/// Decode raw I2C reply bytes into a `ComponentValue` by INTERPRETING the
/// shared decode descriptor ([`OutputFormat::decode`] → [`fold_bytes`]). The
/// arithmetic lives once in the sibling `config`; the sketch emitter
/// (`nodes/i2c_device/codegen.rs`) transcribes the same descriptor to C++, and
/// `codegen/parity.rs` pins the two. Only the `Raw` array shape is runtime-own
/// (`ComponentValue` doesn't exist on-device).
fn convert_bytes(output: OutputFormat, data: &[u8]) -> ComponentValue {
    match output.decode() {
        ByteDecode::Raw => ComponentValue::Array(
            data.iter().map(|&b| ComponentValue::Number(f64::from(b))).collect(),
        ),
        ByteDecode::Fold { sign_extend } => ComponentValue::Number(fold_bytes(sign_extend, data)),
    }
}

impl Component for I2cDevice {
    fn ports() -> &'static [&'static str] {
        &["write", "trigger"]
    }

    fn emits() -> &'static [&'static str] {
        &[ComponentBase::VALUE_HANDLE]
    }

    fn base(&self) -> &ComponentBase {
        &self.base
    }
    fn base_mut(&mut self) -> &mut ComponentBase {
        &mut self.base
    }
    fn component_type(&self) -> &'static str {
        "I2cDevice"
    }

    fn listener_wiring(&self) -> Vec<ListenerWiring> {
        vec![ListenerWiring::I2cAddress {
            address: self.config.address,
            register: self.effective_register(),
        }]
    }

    /// Board-wide reconcile votes for this device — all reconciled centrally by
    /// the runtime ([`reconcile::plan_board`](crate::runtime::reconcile::plan_board)),
    /// never applied per-node (per-node let the last-initialized I2C node win and
    /// zero another's required setting):
    /// - **`sampling_interval_ms`** — this device's stream rate. Reconciled to the
    ///   MAX across nodes (the board's single global interval), so a fast node
    ///   can't out-pace a slower sensor's conversion and read stale/zero data.
    /// - **`i2c_read_delay_us`** — no-hold SHT2x/HTU21 NACK until the conversion
    ///   completes, so the board must pause between the register write and the
    ///   read. At 11-bit (`device_init_writes` → user reg 0x83) the worst case is
    ///   RH 15ms / T 11ms, so 16ms covers both. Firmata's `I2C_CONFIG` delay is two
    ///   **7-bit** sysex bytes → it caps at 16383 µs (≈16.4ms); 16000 sits just
    ///   under. (The 11/11-bit pair is the only one whose *both* conversions fit
    ///   the cap.) Other devices read immediately. Reconciled to the MAX.
    /// - **`i2c_continuous_read`** — the read this node streams (via the
    ///   no-hold-safe `effective_register` so a stale hold-master `SHT2x` register
    ///   can't reach the bus). `None` when `autoread` is off: the node then reads
    ///   only on demand via the `trigger` handle (`dispatch` → `request_read`), so
    ///   nothing is armed and the bus stays quiet until triggered.
    fn board_wiring(&self) -> BoardWiring {
        BoardWiring {
            sampling_interval_ms: Some(self.config.sample_interval_ms),
            i2c_read_delay_us: super::config::is_no_hold_sht2x(&self.config.device)
                .then_some(16_000),
            i2c_continuous_read: self.config.autoread.then(|| I2cContinuousRead {
                address: self.config.address,
                register: self.effective_register(),
                length: self.config.read_length,
            }),
        }
    }

    fn as_hardware_mut(&mut self) -> Option<&mut dyn HardwareComponent> {
        Some(self)
    }

    fn dispatch(
        &mut self,
        method: &str,
        args: ComponentValue,
        ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        match method {
            "write" => {
                // Write data to the I2C device. Input can be a number or array of numbers.
                let mut data = vec![self.config.register];
                match &args {
                    ComponentValue::Number(n) => {
                        data.push(*n as u8);
                    }
                    ComponentValue::Array(arr) => {
                        for v in arr {
                            if let Some(n) = v.as_number() {
                                data.push(n as u8);
                            }
                        }
                    }
                    _ => {}
                }
                ctx.i2c().i2c_write(i32::from(self.config.address), &data)?;
                self.base.emit(ComponentBase::VALUE_HANDLE);
                Ok(())
            }
            "trigger" => {
                // One-shot read triggered by command handle
                self.request_read(ctx)?;
                Ok(())
            }
            _ => Err(RuntimeError::ComponentError(format!(
                "I2cDevice: unknown method '{method}'"
            ))),
        }
    }

    fn destroy(&mut self) {
        // The board is no longer held by the node; the I2C stop-reading command
        // cannot be issued here (destroy has no `ctx`). Reporting/reads are
        // reconciled centrally by the runtime when this node leaves the flow.
        self.initialized = false;
    }
}

impl HardwareComponent for I2cDevice {
    fn initialize(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        // I2C bus enable + read-delay is a single GLOBAL Firmata setting, so it
        // is reconciled centrally (to the MAX `i2c_read_delay_us` across nodes)
        // in `update_flow` BEFORE this runs — not per-node here, where the last
        // node would win and could zero a no-hold sensor's required delay.

        self.initialized = true;

        // Power on / configure known devices (e.g. the TCS34725 ADC, or the
        // SHT2x resolution register) before the first read, so the very first
        // reply already carries live data.
        for &payload in self.device_init_writes() {
            ctx.i2c().i2c_write(i32::from(self.config.address), payload)?;
        }

        // The board's report-loop period (which clocks continuous I2C reads) is
        // a single GLOBAL Firmata setting, so it is NOT set here per-node — the
        // runtime reconciles it to the MAX of every component's
        // `sampling_interval_hint` in `update_flow`. Setting it here let the
        // last-initialized node win and out-pace a slower sensor.

        // Stream, don't poll: the board re-reads the register and pushes an
        // `I2C_REPLY` every sampling interval on its own. The continuous read is
        // NOT armed here per-node — it is armed CENTRALLY by the runtime (all
        // stops, then all starts) in `update_flow` via `i2c_continuous_read`,
        // because StandardFirmata's `I2C_STOP_READING` clears the lone remaining
        // query regardless of address: a per-node stop+start would drop a sibling
        // device the moment a second sensor registers on the shared bus.
        Ok(())
    }

    fn on_i2c_reply(&mut self, bytes: &[u8], ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        // A reply shorter than the requested read length means the device didn't
        // return its data — an unACKed read (the board's "I2C: Too few bytes
        // received"). Surface it on the node and keep the last good value rather
        // than overwriting it with a truncated/empty decode. Raise/clear only on
        // a transition so a per-poll fault doesn't spam the diagnostic channel.
        let expected = usize::from(self.config.read_length);
        if bytes.len() < expected {
            if !self.faulted {
                self.faulted = true;
                ctx.report_diagnostic(
                    DiagnosticLevel::Error,
                    format!(
                        "No response from 0x{:02X}: got {} of {expected} bytes. Check wiring (SDA/SCL/power), the address, and pull-ups.",
                        self.config.address,
                        bytes.len(),
                    ),
                );
            }
            return Ok(());
        }
        if self.faulted {
            self.faulted = false;
            ctx.clear_diagnostic();
        }
        // The runtime unmarshals the I2C-reply Hardware Callback to raw bytes
        // once at the dispatch site (`ComponentValue::as_byte_vec`), so decode
        // straight from the slice — no per-node re-unwrap.
        let converted = convert_bytes(self.config.output, bytes);
        // `set_value` already emits "value" on change; a second explicit emit
        // would re-fire on every poll (even when unchanged) now that the emit
        // layer no longer value-dedupes.
        self.base.set_value(converted);
        // No re-request here: the board streams these replies on its own
        // (continuous read armed in `initialize`), so each reply is a value update.
        Ok(())
    }
}

impl ComponentBuilder for I2cDevice {
    type Config = I2cDeviceConfig;
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError> {
        Ok(Self::new(id, config))
    }
}

#[cfg(test)]
mod sim_tests {
    use crate::firmata::sim::rig::{node, SimRig};
    use crate::firmata::sim::{BoardLayout, I2cQuery, SimBoard};
    use crate::runtime::{ComponentValue, DiagnosticLevel};
    use serde_json::json;

    fn device(id: &str, address: u8, register: u8, autoread: bool) -> crate::flow::FlowNode {
        node(
            id,
            "I2cDevice",
            json!({
                "address": address, "register": register, "readLength": 2,
                "output": "raw", "freq": 50, "autoread": autoread,
            }),
        )
    }

    fn bytes(values: &[u8]) -> ComponentValue {
        ComponentValue::Array(values.iter().map(|&b| ComponentValue::Number(f64::from(b))).collect())
    }

    #[test]
    fn continuous_read_streams_the_register_every_sample() {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.board.i2c_device(0x29).set_registers(0x14, &[0x12, 0x34]);
        rig.apply_flow(vec![device("tcs", 0x29, 0x14, true)], vec![]);
        assert!(rig.board.i2c_enabled());
        assert_eq!(rig.board.sampling_interval_ms(), 50);
        assert_eq!(
            rig.board.i2c_queries(),
            &[I2cQuery { address: 0x29, register: Some(0x14), length: 2 }]
        );
        rig.sample();
        assert_eq!(rig.last_value("tcs"), Some(&bytes(&[0x12, 0x34])));
        rig.board.i2c_device(0x29).set_registers(0x14, &[0xAB, 0xCD]);
        rig.sample();
        assert_eq!(rig.last_value("tcs"), Some(&bytes(&[0xAB, 0xCD])));
    }

    #[test]
    fn a_device_that_stops_answering_raises_then_clears_a_diagnostic() {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.board.i2c_device(0x40).set_registers(0, &[1, 2]);
        rig.apply_flow(vec![device("sht", 0x40, 0, true)], vec![]);
        rig.sample();
        rig.take_events();

        rig.board.i2c_device(0x40).set_nack(true);
        rig.sample();
        rig.sample();
        assert_eq!(rig.diagnostics().len(), 1, "raised once: {:?}", rig.diagnostics());
        assert!(matches!(rig.diagnostics()[0].level, DiagnosticLevel::Error));
        assert!(rig.last_value("sht").is_none(), "a NACK keeps the last good value");

        rig.board.i2c_device(0x40).set_nack(false).set_registers(0, &[3, 4]);
        rig.sample();
        assert_eq!(rig.diagnostics().len(), 2);
        assert!(rig.diagnostics()[1].message.is_none(), "cleared");
        assert_eq!(rig.last_value("sht"), Some(&bytes(&[3, 4])));
    }

    /// The board-level view of the no-ACK throttle: a device that stays away is
    /// taken off the board's query list and asked for once a second; when it
    /// answers, its stream is back at the flow's rate. One badge up, one down.
    #[test]
    fn a_device_that_stays_away_is_probed_once_a_second_until_it_answers() {
        use crate::runtime::i2c_throttle::NO_ACK_LIMIT;
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.board.i2c_device(0x40).set_nack(true);
        rig.board.i2c_device(0x29).set_registers(0x14, &[7, 8]);
        rig.apply_flow(vec![device("sht", 0x40, 0, true), device("tcs", 0x29, 0x14, true)], vec![]);
        for _ in 0..NO_ACK_LIMIT {
            assert_eq!(rig.board.i2c_queries().len(), 2, "still streaming");
            rig.sample();
        }
        assert_eq!(
            rig.board.i2c_queries(),
            &[I2cQuery { address: 0x29, register: Some(0x14), length: 2 }],
            "the unanswered read is off the board; its neighbour streams on"
        );
        assert_eq!(rig.diagnostics().len(), 1, "one badge: {:?}", rig.diagnostics());
        assert!(rig.board.violations().is_empty(), "{:?}", rig.board.violations());

        // Still away: a probe a second, no stream, no second badge.
        rig.advance(3000);
        assert_eq!(rig.board.i2c_queries().len(), 1);
        assert_eq!(rig.diagnostics().len(), 1);
        rig.sample();
        assert_eq!(rig.last_value("tcs"), Some(&bytes(&[7, 8])), "the neighbour was never interrupted");

        // Back: the next probe is answered, the badge clears, the stream is armed.
        rig.board.i2c_device(0x40).set_nack(false).set_registers(0, &[3, 4]);
        rig.advance(1000);
        assert_eq!(rig.diagnostics().len(), 2);
        assert!(rig.diagnostics()[1].message.is_none(), "cleared");
        assert_eq!(rig.last_value("sht"), Some(&bytes(&[3, 4])));
        assert_eq!(rig.board.i2c_queries().len(), 2, "streaming again");
        rig.board.i2c_device(0x40).set_registers(0, &[5, 6]);
        rig.sample();
        assert_eq!(rig.last_value("sht"), Some(&bytes(&[5, 6])));
    }

    /// The board-level view of the reconcile diff: an update that leaves the
    /// I2C nodes alone sends the board nothing, so its queries are never
    /// stopped — not even for the instant a stop-and-re-arm would take.
    #[test]
    fn an_unrelated_flow_update_sends_the_board_nothing() {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.board.i2c_device(0x29).set_registers(0x14, &[1, 2]);
        let flow = |interval: u32| {
            vec![device("tcs", 0x29, 0x14, true), node("iv", "Interval", json!({ "interval": interval }))]
        };
        rig.apply_flow(flow(500), vec![]);
        let received = rig.board.bytes_received();
        rig.apply_flow(flow(700), vec![]);
        rig.apply_flow(flow(700), vec![]);
        assert_eq!(rig.board.bytes_received(), received, "nothing was written to the board");
        assert_eq!(rig.board.i2c_queries().len(), 1);
    }

    /// The board-level view of the per-address reconcile: adding a second
    /// device keeps the first one streaming, removing one leaves the other.
    #[test]
    fn devices_on_one_bus_keep_streaming_as_the_flow_changes() {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.apply_flow(vec![device("a", 0x40, 0, true)], vec![]);
        rig.apply_flow(vec![device("a", 0x40, 0, true), device("b", 0x29, 0x14, true)], vec![]);
        let mut addresses: Vec<u8> = rig.board.i2c_queries().iter().map(|q| q.address).collect();
        addresses.sort_unstable();
        assert_eq!(addresses, vec![0x29, 0x40]);

        rig.apply_flow(vec![device("b", 0x29, 0x14, true)], vec![]);
        let addresses: Vec<u8> = rig.board.i2c_queries().iter().map(|q| q.address).collect();
        assert_eq!(addresses, vec![0x29]);
    }

    #[test]
    fn trigger_reads_once_when_autoread_is_off() {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.board.i2c_device(0x48).set_registers(0x05, &[7, 8]);
        rig.apply_flow(vec![device("adc", 0x48, 0x05, false)], vec![]);
        assert!(rig.board.i2c_queries().is_empty(), "nothing streams until triggered");
        rig.dispatch("adc", "trigger", true);
        assert_eq!(rig.board.i2c_device(0x48).writes(), &[vec![0x05]], "register pointer first");
        assert_eq!(rig.last_value("adc"), Some(&bytes(&[7, 8])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(device: &str) -> I2cDevice {
        let config = I2cDeviceConfig { device: device.to_string(), ..Default::default() };
        I2cDevice::new("d-1".to_string(), config)
    }

    // Device-preset knowledge (normalisation, the full init-writes table, the
    // hold-master remap) is unit-tested authoritatively in `crate::nodes::i2c_device::config`.
    // The tests here cover the *runtime* wiring: that the wrappers thread the
    // config through, and the runtime-specific read-delay / autoread behaviour.

    #[test]
    fn tcs34725_enable_write_fires_for_label_or_id() {
        // Whether the node stored the id ("tcs34725") or the stale label
        // ("TCS34725"), the ADC-enable write must be issued, else reads are all 0.
        for id in ["tcs34725", "TCS34725"] {
            let writes = device(id).device_init_writes();
            assert_eq!(writes.len(), 1, "device {id} must enable the ADC");
            assert_eq!(writes[0].to_vec(), vec![0x80u8, 0x03]);
        }
    }

    #[test]
    fn custom_device_emits_no_init_writes() {
        assert!(device("custom").device_init_writes().is_empty(), "{:?}", device("custom").device_init_writes());
    }

    #[test]
    fn advanced_devices_init_through_the_wrapper() {
        // Spot-check the wrapper threads the config `device` into the shared table:
        // the newly-supported sensors must each arm their power-on/config write.
        assert_eq!(device("mpu6050_accel").device_init_writes(), &[&[0x6Bu8, 0x00][..]]);
        assert_eq!(device("mpu6050_gyro").device_init_writes(), &[&[0x6Bu8, 0x00][..]]);
        assert_eq!(device("bmp280_pressure").device_init_writes().len(), 2);
        assert!(device("vl53l0x").device_init_writes().is_empty(), "vl53l0x stays uninitialised");
    }

    #[test]
    fn sht21_drops_resolution_and_requests_read_delay() {
        // No-hold SHT2x reads need (1) a one-time user-register write to 11-bit so
        // the conversion fits the delay, and (2) a non-zero read-delay so the read
        // lands after the conversion. Both temp and humidity presets qualify.
        for id in ["sht21_temp", "sht21_humidity"] {
            let dev = device(id);
            assert_eq!(
                dev.device_init_writes().iter().map(|p| p.to_vec()).collect::<Vec<_>>(),
                vec![vec![0xE6u8, 0x83]],
                "device {id} must drop resolution via the user register",
            );
            let delay = dev.board_wiring().i2c_read_delay_us;
            assert_eq!(delay, Some(16_000), "device {id} needs a read-delay");
            // Must stay within Firmata's 7-bit I2C_CONFIG cap (16383 µs).
            assert!(delay.unwrap() <= 16_383, "delay exceeds the sysex cap");
        }
    }

    #[test]
    fn sht21_hold_master_register_is_remapped_to_no_hold() {
        // A flow saved before the no-hold preset change keeps 0xE3/0xE5 in its
        // doc; those hold-master triggers hang the AVR bus, so they must be
        // remapped to the no-hold equivalents before reaching the board.
        let reg = |device: &str, register: u8| {
            let config =
                I2cDeviceConfig { device: device.to_string(), register, ..Default::default() };
            I2cDevice::new("d-1".to_string(), config).effective_register()
        };
        assert_eq!(reg("sht21_temp", 0xE3), 0xF3, "stale hold-master temp -> no-hold");
        assert_eq!(reg("sht21_humidity", 0xE5), 0xF5, "stale hold-master humidity -> no-hold");
        // Already-correct no-hold registers pass through unchanged.
        assert_eq!(reg("sht21_temp", 0xF3), 0xF3);
        // A non-SHT device at a non-SHT address (default 0x48) is never rewritten,
        // even if its register happens to collide with a hold-master value.
        assert_eq!(reg("custom", 0xE3), 0xE3);
        assert_eq!(reg("tcs34725", 0xE5), 0xE5);

        // Broadened guard: a node left on `Custom` but pointed at the SHT2x bus
        // address (0x40) with a stale hold-master reg is still protected — that
        // combination only ever hits an SHT2x and would otherwise hang the bus.
        let reg_at = |address: u8, register: u8| {
            let config = I2cDeviceConfig {
                device: "custom".to_string(),
                address,
                register,
                ..Default::default()
            };
            I2cDevice::new("d-1".to_string(), config).effective_register()
        };
        assert_eq!(reg_at(0x40, 0xE3), 0xF3, "custom@0x40 hold-master -> no-hold");
        assert_eq!(reg_at(0x40, 0xE5), 0xF5);
        assert_eq!(reg_at(0x48, 0xE3), 0xE3, "non-0x40 custom untouched");
    }

    #[test]
    fn non_sht_devices_request_no_read_delay() {
        // A read-delay is global; only no-hold sensors should raise it. Everything
        // else reads immediately (the TCS/BME/etc. would just be slowed for free).
        for id in ["custom", "tcs34725", "bme280_temp"] {
            assert_eq!(
                device(id).board_wiring().i2c_read_delay_us,
                None,
                "device {id} must not delay reads"
            );
        }
    }

    #[test]
    fn autoread_defaults_on_and_arms_a_continuous_read() {
        // Default (and flows saved before `autoread` existed, via serde default)
        // stream: a continuous read is armed for the central runtime to fire.
        let dev = device("custom");
        assert!(dev.config.autoread, "autoread must default to on");
        let read = dev
            .board_wiring()
            .i2c_continuous_read
            .expect("autoread on must arm a continuous read");
        assert_eq!(read.address, dev.config.address);
        assert_eq!(read.length, dev.config.read_length);
    }

    #[test]
    fn autoread_off_arms_no_continuous_read() {
        // With autoread off the node is trigger-only: nothing is armed, so the
        // runtime's central stop-all-then-start-all leaves this address quiet.
        let config = I2cDeviceConfig { autoread: false, ..Default::default() };
        let dev = I2cDevice::new("d-1".to_string(), config);
        assert!(
            dev.board_wiring().i2c_continuous_read.is_none(),
            "autoread off must not stream"
        );
    }

    #[test]
    fn autoread_absent_key_defaults_to_streaming() {
        // A pre-`autoread` doc omits the key entirely; serde's default must keep
        // it streaming so existing flows don't silently go quiet after upgrade.
        let cfg: I2cDeviceConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(cfg.autoread);
    }

    #[test]
    fn output_format_accepts_stale_leva_labels() {
        // Canonical values and the human labels older flows persisted both decode.
        let parse = |s: &str| serde_json::from_str::<OutputFormat>(s).unwrap();
        assert_eq!(parse("\"raw\""), OutputFormat::Raw);
        assert_eq!(parse("\"Raw bytes\""), OutputFormat::Raw);
        assert_eq!(parse("\"unsigned_int\""), OutputFormat::UnsignedInt);
        assert_eq!(parse("\"Unsigned int\""), OutputFormat::UnsignedInt);
        assert_eq!(parse("\"Signed int\""), OutputFormat::SignedInt);
    }

    #[test]
    fn config_survives_camelcase_keys_and_stale_label_output() {
        // Exactly what the web sends for a stale TCS node: camelCase `readLength`,
        // label-valued `output`/`device`. Must NOT silently fall back to defaults
        // (which would point reads at 0x48 and skip the ADC enable).
        let cfg: I2cDeviceConfig = serde_json::from_value(serde_json::json!({
            "address": 0x29,
            "register": 0xB4,
            "readLength": 8,
            "output": "Raw bytes",
            "device": "TCS34725",
            "freq": 50,
        }))
        .unwrap();
        assert_eq!(cfg.address, 0x29);
        assert_eq!(cfg.read_length, 8);
        assert_eq!(cfg.output, OutputFormat::Raw);
        assert_eq!(cfg.sample_interval_ms, 50);
    }

    // --- convert_bytes: the descriptor interpretation, pinned end-to-end here
    // (the fold arithmetic itself is unit-tested in `nodes/i2c_device/config.rs`) ---

    #[test]
    fn convert_bytes_raw_preserves_every_byte() {
        assert_eq!(
            convert_bytes(OutputFormat::Raw, &[0x01, 0xFF, 0x00]),
            ComponentValue::Array(vec![
                ComponentValue::Number(1.0),
                ComponentValue::Number(255.0),
                ComponentValue::Number(0.0),
            ]),
        );
    }

    #[test]
    fn convert_bytes_unsigned_is_big_endian() {
        // 0x0102 = 258 across two bytes, MSB first.
        assert_eq!(
            convert_bytes(OutputFormat::UnsignedInt, &[0x01, 0x02]),
            ComponentValue::Number(258.0),
        );
        // High bit set stays positive when unsigned.
        assert_eq!(
            convert_bytes(OutputFormat::UnsignedInt, &[0xFF, 0xFF]),
            ComponentValue::Number(65535.0),
        );
    }

    #[test]
    fn convert_bytes_signed_sign_extends_from_msb() {
        // 0xFFFF as signed 16-bit is -1; the fold sign-extends from the MSB.
        assert_eq!(convert_bytes(OutputFormat::SignedInt, &[0xFF, 0xFF]), ComponentValue::Number(-1.0));
        // A clear high byte stays positive.
        assert_eq!(convert_bytes(OutputFormat::SignedInt, &[0x00, 0x2A]), ComponentValue::Number(42.0));
    }

    #[test]
    fn convert_bytes_signed_empty_is_zero() {
        assert_eq!(convert_bytes(OutputFormat::SignedInt, &[]), ComponentValue::Number(0.0));
    }

    #[test]
    fn convert_bytes_folds_at_most_four_bytes() {
        // Only the first 4 bytes fold in; trailing bytes are ignored (u32 cap).
        assert_eq!(
            convert_bytes(OutputFormat::UnsignedInt, &[0x01, 0x02, 0x03, 0x04, 0x05]),
            ComponentValue::Number(f64::from(0x0102_0304_u32)),
        );
    }
}
