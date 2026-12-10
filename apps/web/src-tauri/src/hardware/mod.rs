//! Hardware Module
//!
//! Orchestrates all hardware-related operations: port monitoring, board detection,
//! firmware flashing, and Firmata communication.
//!
//! # Architecture
//!
//! ```text
//! hardware/
//! ├── mod.rs           - Module exports, HardwareService, the desktop LinkIo adapter
//! ├── board_link.rs    - BoardLink: the one owner of board connection state
//! ├── types.rs         - Shared types (BoardState, events, etc.)
//! ├── port_monitor.rs  - Serial port discovery and monitoring
//! ├── firmata.rs       - Firmata protocol detection
//! └── events.rs        - Event emission (single source of truth)
//! ```
//!
//! # Design Principles
//!
//! 1. **One owner of connection state**: [`board_link`] decides which port is
//!    the board and whether it is connected; port scans and the runtime actor
//!    only feed it facts
//! 2. **Dependency Inversion**: `HardwareService` orchestrates, submodules don't know each other
//! 3. **Event Centralization**: All Tauri events flow through `events.rs`
//! 4. **Clean Boundaries**: Flasher module is called, never calls back

mod board_link;
mod events;
mod firmata;
#[cfg(test)]
mod hardware_smoke;
mod port_monitor;
mod types;

pub use board_link::{FlashAnswer, OfferId, SessionId};
pub use events::{BoardStateObserver, EventEmitter};
pub use port_monitor::{PortMonitor, SerialPortInfo};
pub use types::BoardState;
/// Firmata detection on one port, for the hardware smoke tests.
#[cfg(test)]
pub(crate) use firmata::detect as detect_firmata;

use crate::flasher::{BoardType, Flasher};
use microflow_core::flasher::post_flash_wait_ms;
use crate::runtime::host::ActorLink;
use board_link::{BoardLink, LinkIo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::Manager;

/// Central orchestrator for all hardware operations.
///
/// Coordinates between port monitoring, Firmata detection, and flashing
/// while maintaining a clean separation of concerns.
pub struct HardwareService {
    app_handle: Option<tauri::AppHandle>,
    monitoring: Arc<AtomicBool>,
    monitor_handle: Option<thread::JoinHandle<()>>,
    /// The UI's answers to a flash offer, drained by the monitor loop.
    flash_answers: Option<Sender<FlashAnswer>>,
}

impl HardwareService {
    /// How often the ports are listed while a board is connected: an unplug or
    /// an ended session is picked up within this.
    const POLL_INTERVAL_MS: u64 = 250;
    /// How often they are listed while no board is connected: how long a board
    /// just plugged in waits before its probe starts.
    const DISCONNECTED_POLL_INTERVAL_MS: u64 = 100;

    #[must_use]
    pub fn new() -> Self {
        Self {
            app_handle: None,
            monitoring: Arc::new(AtomicBool::new(false)),
            monitor_handle: None,
            flash_answers: None,
        }
    }

    /// Start monitoring for hardware changes.
    /// When Firmata is detected the open port is handed to the runtime actor
    /// through `actor`; the actor reports a failed session back on
    /// `session_ended`. The `observer` runs in-process on every `board-state`
    /// transition (before the Tauri emit) so the host can mutate `AppState`
    /// without listening to its own event bus.
    pub fn start_monitoring(
        &mut self,
        app_handle: tauri::AppHandle,
        actor: ActorLink,
        session_ended: Receiver<SessionId>,
        observer: BoardStateObserver,
    ) {
        if self.monitoring.load(Ordering::Relaxed) {
            log::warn!("Hardware monitoring already running");
            return;
        }

        self.app_handle = Some(app_handle.clone());
        self.monitoring.store(true, Ordering::Relaxed);
        match app_handle.path().app_data_dir() {
            Ok(dir) => Flasher::remember_bauds_in(&dir),
            Err(e) => log::warn!("No app data dir; bootloader bauds are kept for this run only: {e}"),
        }

        let monitoring = Arc::clone(&self.monitoring);
        let (answers_tx, flash_answers) = mpsc::channel();
        self.flash_answers = Some(answers_tx);
        let handle = thread::spawn(move || {
            let io = DesktopLinkIo {
                events: EventEmitter::with_observer(app_handle, observer),
                actor,
                flashed: None,
            };
            HardwareMonitorLoop { monitoring, link: BoardLink::new(io), session_ended, flash_answers }
                .run();
        });

        self.monitor_handle = Some(handle);
        log::info!("Hardware monitoring started");
    }

    /// Stop monitoring
    pub fn stop_monitoring(&mut self) {
        if !self.monitoring.load(Ordering::Relaxed) {
            return;
        }

        self.monitoring.store(false, Ordering::Relaxed);

        if let Some(handle) = self.monitor_handle.take() {
            let _ = handle.join();
        }

        log::info!("Hardware monitoring stopped");
    }

    /// Hand the user's answer to a flash offer to the monitor loop. Never
    /// blocks: the loop picks it up on its next tick.
    ///
    /// # Errors
    /// When monitoring is not running.
    pub fn answer_flash(&self, answer: FlashAnswer) -> Result<(), String> {
        let sender = self.flash_answers.as_ref().ok_or("Hardware monitoring is not running")?;
        sender.send(answer).map_err(|_| "Hardware monitoring has stopped".to_string())
    }

    /// Get available serial ports (static method for commands)
    pub fn get_available_ports() -> Result<Vec<SerialPortInfo>, String> {
        PortMonitor::get_ports().map_err(|e| e.to_string())
    }
}

impl Default for HardwareService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HardwareService {
    fn drop(&mut self) {
        self.stop_monitoring();
    }
}

// ============================================================================
// Monitor Loop - Background orchestration
// ============================================================================

/// The poll loop: every tick it feeds the [`BoardLink`] the facts — sessions
/// the runtime reported ended, then the ports present — and the link decides.
struct HardwareMonitorLoop {
    monitoring: Arc<AtomicBool>,
    link: BoardLink<DesktopLinkIo>,
    session_ended: Receiver<SessionId>,
    flash_answers: Receiver<FlashAnswer>,
}

impl HardwareMonitorLoop {
    fn run(&mut self) {
        log::info!("Hardware monitor loop started");

        while self.monitoring.load(Ordering::Relaxed) {
            self.tick();
            thread::sleep(Duration::from_millis(poll_interval_ms(self.link.is_connected())));
        }

        log::info!("Hardware monitor loop ended");
    }

    fn tick(&mut self) {
        self.link.drain_session_ends(&self.session_ended);
        self.link.drain_flash_answers(&self.flash_answers);
        match PortMonitor::get_ports() {
            Ok(ports) => self.link.scan(ports),
            Err(e) => log::debug!("Port scan failed: {e}"),
        }
    }
}

/// The wait between two port scans: short while there is no board, so a board
/// just plugged in is probed at once; longer while one is connected.
fn poll_interval_ms(connected: bool) -> u64 {
    if connected {
        HardwareService::POLL_INTERVAL_MS
    } else {
        HardwareService::DISCONNECTED_POLL_INTERVAL_MS
    }
}

/// The desktop implementation of the board link's [`LinkIo`] seam: real serial
/// probe, real flasher, the runtime actor, and Tauri events. Owns the I/O and
/// its timing only — no decisions.
struct DesktopLinkIo {
    events: EventEmitter,
    actor: ActorLink,
    /// The board the last flash wrote, for the probe that follows it.
    flashed: Option<BoardType>,
}

impl LinkIo for DesktopLinkIo {
    fn probe(&mut self, port: &str, after_flash: bool, session: SessionId) -> Option<BoardState> {
        let flashed = self.flashed.take();
        if after_flash {
            // The probe itself waits for the fresh sketch to announce itself.
            // Only a board that re-enumerates is waited for first.
            thread::sleep(Duration::from_millis(u64::from(post_flash_wait_ms(flashed))));
        }
        let detected = firmata::detect(port)?;
        // The actor seeds its codec from the pin table and (re)applies the
        // active flow against the fresh board.
        self.actor.connect_board(detected.port, detected.pins_json, session);
        log::info!("Board on {port} handed to runtime actor as session {session}");
        Some(detected.state)
    }

    fn flash(&mut self, port: &str, board: BoardType) -> Result<(), String> {
        // The failed probe closed its port on its way out, and the flasher's
        // open retries a port that is still busy: nothing to wait for here.
        let events = &self.events;
        let result = Flasher::flash_standard_firmata_reporting(port, board, &mut |progress| {
            events.board_flashing(port, board.as_str(), progress);
        })
        .map_err(|e| e.to_string())?;
        log::info!("Flash successful: {}", result.message);
        self.flashed = Some(board);
        Ok(())
    }

    fn close(&mut self) {
        self.actor.disconnect();
    }

    fn board_state(&mut self, state: &BoardState) {
        self.events.board_state(state);
    }

    fn port_connected(&mut self, port: &SerialPortInfo) {
        self.events.port_connected(port);
    }

    fn port_disconnected(&mut self, port: &SerialPortInfo) {
        self.events.port_disconnected(port);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn device_at(&mut self, port: &str) -> Option<SerialPortInfo> {
        PortMonitor::get_ports().ok()?.into_iter().find(|p| p.port_name == port)
    }
}

// ============================================================================
// Tauri Commands
// ============================================================================

/// Get available serial ports
#[tauri::command]
pub fn get_available_serial_ports() -> Result<Vec<SerialPortInfo>, String> {
    HardwareService::get_available_ports()
}

/// The user said yes to the `confirmFlash` board state: flash the offered board.
/// `port`/`vid`/`pid` name the offer answered; a stale answer is ignored.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn confirm_board_flash(
    state: tauri::State<'_, crate::AppState>,
    port: String,
    vid: u16,
    pid: u16,
) -> Result<(), String> {
    answer_board_flash(&state, FlashAnswer::Confirm(OfferId { port, vid, pid }))
}

/// The user said no to the `confirmFlash` board state: leave the device alone.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn decline_board_flash(
    state: tauri::State<'_, crate::AppState>,
    port: String,
    vid: u16,
    pid: u16,
) -> Result<(), String> {
    answer_board_flash(&state, FlashAnswer::Decline(OfferId { port, vid, pid }))
}

fn answer_board_flash(state: &crate::AppState, answer: FlashAnswer) -> Result<(), String> {
    state
        .hardware_service
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .answer_flash(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_polled_faster_while_no_board_is_connected() {
        assert!(poll_interval_ms(false) < poll_interval_ms(true));
        assert_eq!(poll_interval_ms(true), 250, "an unplug is noticed as fast as before");
    }
}
