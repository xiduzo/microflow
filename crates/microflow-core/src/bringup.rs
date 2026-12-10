//! Board bring-up policy — one sans-IO state machine shared by both Runtime
//! Hosts (browser `apps/web/src/board/board-controller-core.ts`, desktop
//! `apps/web/src-tauri/src/hardware/board_link.rs`).
//!
//! The policy — probe for Firmata → flash `StandardFirmata` if missing (or
//! offer to update an older build of it) → re-probe → connected, plus auto-reconnect on reset/unplug and the
//! disconnected→connecting→flashing→connected→error transitions — lives here
//! once, as a value. Mirrors the runtime's `Effects`/`EffectsSink` discipline
//! (ADR-0006/0008): the machine takes [`Event`]s and returns [`Action`]s; the
//! hosts own all I/O, timers, toasts, and stores.
//!
//! Bring-up is *pre-runtime* hardware setup: this module is independent of the
//! flow engine and ungated, so the lean `microflow-firmata-wasm` crate can ship
//! it to the browser.

use crate::flasher::FlashProgress;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// What happened in the host, fed into [`BringUp::handle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, rename = "BringUpEvent", tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Event {
    /// A candidate port is ready to bring up (user gesture, load scan, plug-in
    /// event, or the desktop poll finding a new port).
    ///
    /// `board` is the board id the USB vid/pid names or suggests, if any.
    /// `auto_flash` allows flashing `StandardFirmata` when the probe misses; a
    /// host sets it only for a *positively identified* board
    /// (`BoardConfig::detect_from_usb`), never for a bridge-chip guess.
    /// `explicit` means someone is watching this attempt: failures surface as
    /// `Error` (browser: a user gesture; desktop: any recognised board), and a
    /// guessed `board` without `auto_flash` is offered as `ConfirmFlash`.
    PortReady {
        board: Option<String>,
        auto_flash: bool,
        explicit: bool,
    },
    /// The Firmata probe/handshake succeeded (the host holds the connection).
    ProbeOk,
    /// The probe succeeded, but the board runs an older build of the bundled
    /// firmware (`flasher::firmware::is_outdated_bundled_firmware`); `firmware`
    /// is what it reported, e.g. `StandardFirmata.ino 2.5`. A watched attempt
    /// at a known board offers the update (`ConfirmFlash` with `outdated`);
    /// anything else connects as on `ProbeOk`.
    ProbeOutdated { firmware: String },
    /// The probe found no Firmata (the host tore its probe I/O down itself).
    ProbeFailed,
    /// Where the running flash is (the host's `ProgressReporter`, already
    /// throttled).
    FlashProgress { progress: FlashProgress },
    /// Flashing finished successfully.
    FlashOk,
    /// Flashing failed; `detail` is the driver's error text.
    FlashFailed { detail: String },
    /// The user said yes to `ConfirmFlash`: flash the offered board. Ignored
    /// unless an offer is open.
    FlashConfirmed,
    /// The user said no to `ConfirmFlash`. Ignored unless an offer is open, so
    /// a late answer can never tear down a live connection.
    FlashDeclined,
    /// The live connection dropped mid-session (board reset; port still there).
    ConnectionLost,
    /// The port physically disappeared (USB unplug).
    PortGone,
    /// The user asked to disconnect.
    DisconnectRequested,
}

/// UI-facing bring-up phase. Hosts map this onto their `BoardState` payload
/// (the desktop fills in port/pins/firmware from its probe result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, rename = "BringUpPhase", tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Phase {
    Disconnected,
    Connecting,
    Flashing { board: String },
    /// No Firmata answered, and the device is only *guessed* to be `board` (a
    /// generic USB-serial bridge chip, which other devices use too). Nothing is
    /// flashed until the user confirms: the host asks "flash as `board`?" and
    /// feeds `FlashConfirmed` on yes, `FlashDeclined` on no.
    ///
    /// With `outdated`, Firmata did answer: the board runs that older build of
    /// the bundled firmware, and the offer is an update. The connection was
    /// closed for the offer; a no probes again and connects with the old
    /// firmware.
    ConfirmFlash {
        board: String,
        #[serde(default)]
        #[ts(optional = nullable)]
        outdated: Option<String>,
    },
    Connected,
    /// `detail` must reach the user verbatim (commit `7c8f7e2` — board error
    /// details surfaced in the UI); hosts must not collapse it to a bare label.
    Error { detail: String },
}

/// What the host must do next, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, rename = "BringUpAction", tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Action {
    /// Run the Firmata probe/handshake on the attempt's port, then feed back
    /// `ProbeOk` / `ProbeFailed`. `after_flash: true` ⇒ the board just got
    /// flashed: wait for its reboot and tolerate USB re-enumeration.
    Probe { after_flash: bool },
    /// Flash `StandardFirmata` for `board` onto the attempt's port, then feed
    /// back `FlashOk` / `FlashFailed` (progress via `FlashProgress`).
    Flash { board: String },
    /// Tear down the live connection / close the port.
    ClosePort,
    /// Try to recover: rescan for the board and feed `PortReady` again.
    ScheduleRetry,
    /// Publish the new phase to the UI.
    Notify { phase: Phase },
    /// Update flash-progress UI (single toast / progress line).
    NotifyFlashProgress { progress: FlashProgress },
}

/// One bring-up attempt's facts, captured at `PortReady`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    board: Option<String>,
    auto_flash: bool,
    explicit: bool,
    /// The user declined updating outdated firmware in this attempt: connect
    /// with it.
    keep_firmware: bool,
}

/// What an open offer would flash over.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Offer {
    /// No Firmata answered.
    Install,
    /// An older build of the bundled firmware answered (and was disconnected).
    Update,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Idle,
    Probing(Attempt),
    /// Waiting for the user to confirm a flash: no Firmata on a guessed board,
    /// or outdated bundled firmware. The port is closed either way.
    AwaitingConfirm(Attempt, Offer),
    Flashing(Attempt),
    /// Post-flash probe: the board was just flashed and is rebooting.
    Reprobing(Attempt),
    Connected,
}

/// The bring-up state machine. No I/O, no timers, no clock — feed it
/// [`Event`]s, perform the returned [`Action`]s.
#[derive(Debug)]
pub struct BringUp {
    state: State,
}

impl Default for BringUp {
    fn default() -> Self {
        Self::new()
    }
}

impl BringUp {
    #[must_use]
    pub fn new() -> Self {
        Self { state: State::Idle }
    }

    /// True once a probe succeeded and nothing has torn the connection down.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.state == State::Connected
    }

    /// True while a "flash as <board>?" offer waits for the user's answer. The
    /// host must not start another attempt meanwhile (it would be ignored).
    #[must_use]
    pub fn is_offering(&self) -> bool {
        matches!(self.state, State::AwaitingConfirm(..))
    }

    /// Advance the machine. Returns the actions the host must perform, in
    /// order. Events that don't apply to the current state (stale probe
    /// results, a port appearing while already connected) return no actions.
    #[must_use]
    pub fn handle(&mut self, event: Event) -> Vec<Action> {
        // Teardown events share one shape regardless of state.
        match &event {
            Event::DisconnectRequested => {
                // An open offer holds no port (the probe closed it): declining
                // it has nothing to close.
                let holds_no_port =
                    matches!(self.state, State::Idle | State::AwaitingConfirm(..));
                self.state = State::Idle;
                return if holds_no_port {
                    vec![notify(Phase::Disconnected)]
                } else {
                    vec![Action::ClosePort, notify(Phase::Disconnected)]
                };
            }
            Event::PortGone => {
                return match core::mem::replace(&mut self.state, State::Idle) {
                    // Nothing in flight (e.g. the port of a failed attempt was
                    // unplugged) — keep whatever phase the UI shows (an error
                    // must not be overwritten by `disconnected`).
                    State::Idle => {
                        vec![]
                    }
                    State::Connected => vec![Action::ClosePort, notify(Phase::Disconnected)],
                    // Mid-attempt the probe/flash owns its own port teardown.
                    _ => vec![notify(Phase::Disconnected)],
                };
            }
            Event::ConnectionLost => {
                if self.state == State::Connected {
                    self.state = State::Idle;
                    // The port is still present after a reset — retry, mirroring
                    // the desktop poll re-detect and the browser granted rescan.
                    return vec![
                        Action::ClosePort,
                        notify(Phase::Disconnected),
                        Action::ScheduleRetry,
                    ];
                }
                return vec![];
            }
            _ => {}
        }

        match core::mem::replace(&mut self.state, State::Idle) {
            State::Idle => match event {
                Event::PortReady { board, auto_flash, explicit } => {
                    self.start(Attempt { board, auto_flash, explicit, keep_firmware: false })
                }
                _ => vec![],
            },
            State::Probing(attempt) => match event {
                Event::ProbeOk => {
                    self.state = State::Connected;
                    vec![notify(Phase::Connected)]
                }
                Event::ProbeOutdated { firmware } => match attempt.board.clone() {
                    // Someone is watching and the board is known: offer the
                    // update — never flash a working board unasked, even a
                    // positively identified one.
                    Some(board) if attempt.explicit && !attempt.keep_firmware => {
                        self.state = State::AwaitingConfirm(attempt, Offer::Update);
                        vec![
                            Action::ClosePort,
                            notify(Phase::ConfirmFlash { board, outdated: Some(firmware) }),
                        ]
                    }
                    // A reconnect, an unknown device, or the user said no.
                    _ => {
                        self.state = State::Connected;
                        vec![notify(Phase::Connected)]
                    }
                },
                Event::ProbeFailed => match attempt.board.clone() {
                    // Positively identified: flash without asking.
                    Some(board) if attempt.auto_flash => self.flash(attempt, board),
                    // Only a guess (bridge chip): never flash unasked.
                    Some(board) if attempt.explicit => {
                        self.state = State::AwaitingConfirm(attempt, Offer::Install);
                        vec![notify(Phase::ConfirmFlash { board, outdated: None })]
                    }
                    None if attempt.explicit => vec![notify(Phase::Error {
                        detail: NO_FIRMATA_UNIDENTIFIED.to_string(),
                    })],
                    // Background attempt (auto-reconnect / plug-in / unknown
                    // device): stay quietly disconnected, no error spam.
                    _ => vec![notify(Phase::Disconnected)],
                },
                other => stay(&mut self.state, State::Probing(attempt), &other),
            },
            State::AwaitingConfirm(attempt, offer) => match (event, attempt.board.clone()) {
                // Only an attempt with a board is ever awaiting confirmation.
                (Event::FlashConfirmed, Some(board)) => self.flash(attempt, board),
                // The port is closed already: nothing to close. Firmata that
                // works, if old, still connects.
                (Event::FlashDeclined, _) => match offer {
                    Offer::Install => vec![notify(Phase::Disconnected)],
                    Offer::Update => self.start(Attempt { keep_firmware: true, ..attempt }),
                },
                // An open offer is stable: another port must wait until it is
                // answered or withdrawn, or "yes" could flash a different
                // device than the one the user was asked about. Hosts hold new
                // candidates back while `is_offering()`.
                (other, _) => stay(&mut self.state, State::AwaitingConfirm(attempt, offer), &other),
            },
            State::Flashing(attempt) => match event {
                Event::FlashProgress { progress } => {
                    self.state = State::Flashing(attempt);
                    vec![Action::NotifyFlashProgress { progress }]
                }
                Event::FlashOk => {
                    self.state = State::Reprobing(attempt);
                    vec![notify(Phase::Connecting), Action::Probe { after_flash: true }]
                }
                Event::FlashFailed { detail } => vec![notify(Phase::Error {
                    detail: format!("Flash failed: {detail}"),
                })],
                other => stay(&mut self.state, State::Flashing(attempt), &other),
            },
            State::Reprobing(attempt) => match event {
                // Still the old build after a flash: connect rather than offer
                // the same flash again.
                Event::ProbeOk | Event::ProbeOutdated { .. } => {
                    self.state = State::Connected;
                    vec![notify(Phase::Connected)]
                }
                Event::ProbeFailed => {
                    let board = attempt.board.as_deref().unwrap_or("board");
                    vec![notify(Phase::Error {
                        detail: format!(
                            "Flashed {board}, but it did not come back up with Firmata."
                        ),
                    })]
                }
                other => stay(&mut self.state, State::Reprobing(attempt), &other),
            },
            State::Connected => {
                // Already connected: a new port appearing must not steal the
                // live connection; stale probe/flash results are ignored.
                self.state = State::Connected;
                vec![]
            }
        }
    }

    /// Begin an attempt: probe the port for Firmata.
    fn start(&mut self, attempt: Attempt) -> Vec<Action> {
        self.state = State::Probing(attempt);
        vec![notify(Phase::Connecting), Action::Probe { after_flash: false }]
    }

    /// Flash the attempt's board. Callers have checked the board is either
    /// positively identified or confirmed by the user.
    fn flash(&mut self, attempt: Attempt, board: String) -> Vec<Action> {
        self.state = State::Flashing(attempt);
        vec![notify(Phase::Flashing { board: board.clone() }), Action::Flash { board }]
    }
}

/// Restore `state` for an event that doesn't apply to it; no actions.
fn stay(slot: &mut State, state: State, _event: &Event) -> Vec<Action> {
    *slot = state;
    vec![]
}

fn notify(phase: Phase) -> Action {
    Action::Notify { phase }
}

const NO_FIRMATA_UNIDENTIFIED: &str =
    "No Firmata firmware responded and the board could not be identified.";

#[cfg(test)]
mod tests {
    use super::*;

    fn port_ready(board: Option<&str>, auto_flash: bool, explicit: bool) -> Event {
        Event::PortReady {
            board: board.map(str::to_string),
            auto_flash,
            explicit,
        }
    }

    #[test]
    fn missing_firmware_flashes_then_connects() {
        let mut m = BringUp::new();
        assert_eq!(
            m.handle(port_ready(Some("nano"), true, true)),
            vec![notify(Phase::Connecting), Action::Probe { after_flash: false }]
        );
        assert_eq!(
            m.handle(Event::ProbeFailed),
            vec![
                notify(Phase::Flashing { board: "nano".into() }),
                Action::Flash { board: "nano".into() }
            ]
        );
        assert_eq!(
            m.handle(Event::FlashOk),
            vec![notify(Phase::Connecting), Action::Probe { after_flash: true }]
        );
        assert_eq!(m.handle(Event::ProbeOk), vec![notify(Phase::Connected)]);
        assert!(m.is_connected());
    }

    #[test]
    fn flash_failure_surfaces_error_with_detail() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        assert_eq!(
            m.handle(Event::FlashFailed { detail: "sync failed after 3 attempts".into() }),
            vec![notify(Phase::Error { detail: "Flash failed: sync failed after 3 attempts".into() })]
        );
        assert!(!m.is_connected());
    }

    #[test]
    fn post_flash_probe_failure_names_the_board() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        let _ = m.handle(Event::FlashOk);
        assert_eq!(
            m.handle(Event::ProbeFailed),
            vec![notify(Phase::Error {
                detail: "Flashed nano, but it did not come back up with Firmata.".into()
            })]
        );
    }

    #[test]
    fn reset_mid_session_reconnects() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), false, false));
        let _ = m.handle(Event::ProbeOk);
        assert!(m.is_connected());
        // Board reset: connection dropped, port still present → retry.
        assert_eq!(
            m.handle(Event::ConnectionLost),
            vec![Action::ClosePort, notify(Phase::Disconnected), Action::ScheduleRetry]
        );
        // The retry finds the board again.
        assert_eq!(
            m.handle(port_ready(Some("uno"), false, false)),
            vec![notify(Phase::Connecting), Action::Probe { after_flash: false }]
        );
        assert_eq!(m.handle(Event::ProbeOk), vec![notify(Phase::Connected)]);
    }

    #[test]
    fn unplug_while_flashing_goes_disconnected() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        assert_eq!(m.handle(Event::PortGone), vec![notify(Phase::Disconnected)]);
        // The flash's eventual failure report is stale — ignored.
        assert_eq!(m.handle(Event::FlashFailed { detail: "port closed".into() }), vec![]);
    }

    #[test]
    fn user_disconnect_during_connect_ignores_stale_probe() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(None, false, true));
        assert_eq!(
            m.handle(Event::DisconnectRequested),
            vec![Action::ClosePort, notify(Phase::Disconnected)]
        );
        // A late probe success must not resurrect the connection.
        assert_eq!(m.handle(Event::ProbeOk), vec![]);
        assert!(!m.is_connected());
    }

    #[test]
    fn background_probe_failure_stays_quiet() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), false, false));
        assert_eq!(m.handle(Event::ProbeFailed), vec![notify(Phase::Disconnected)]);
    }

    #[test]
    fn explicit_probe_failure_details_the_error() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(None, true, true));
        assert_eq!(
            m.handle(Event::ProbeFailed),
            vec![notify(Phase::Error {
                detail: "No Firmata firmware responded and the board could not be identified."
                    .into()
            })]
        );

    }

    #[test]
    fn guessed_board_is_offered_never_flashed_unasked() {
        // A bridge-chip guess (explicit, no auto_flash): the probe miss becomes
        // an offer, with no Flash action.
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), false, true));
        assert_eq!(
            m.handle(Event::ProbeFailed),
            vec![notify(Phase::ConfirmFlash { board: "nano".into(), outdated: None })]
        );
        // Stale or unrelated events never start a flash on their own.
        assert_eq!(m.handle(Event::FlashOk), vec![]);
        assert_eq!(m.handle(Event::ProbeOk), vec![]);
        assert!(!m.is_connected());
        // Only the user's yes flashes.
        assert_eq!(
            m.handle(Event::FlashConfirmed),
            vec![
                notify(Phase::Flashing { board: "nano".into() }),
                Action::Flash { board: "nano".into() }
            ]
        );
        assert_eq!(
            m.handle(Event::FlashOk),
            vec![notify(Phase::Connecting), Action::Probe { after_flash: true }]
        );
        assert_eq!(m.handle(Event::ProbeOk), vec![notify(Phase::Connected)]);
    }

    #[test]
    fn declining_the_offer_closes_nothing_and_flashes_nothing() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), false, true));
        let _ = m.handle(Event::ProbeFailed);
        // The probe already closed the port: no ClosePort.
        assert_eq!(m.handle(Event::FlashDeclined), vec![notify(Phase::Disconnected)]);
        assert_eq!(m.handle(Event::FlashConfirmed), vec![]);

        // A disconnect while offering closes nothing either.
        let _ = m.handle(port_ready(Some("uno"), false, true));
        let _ = m.handle(Event::ProbeFailed);
        assert_eq!(m.handle(Event::DisconnectRequested), vec![notify(Phase::Disconnected)]);
    }

    fn outdated() -> Event {
        Event::ProbeOutdated { firmware: "StandardFirmata.ino 2.5".into() }
    }

    fn update_offer(board: &str) -> Action {
        notify(Phase::ConfirmFlash { board: board.into(), outdated: Some("StandardFirmata.ino 2.5".into()) })
    }

    #[test]
    fn outdated_firmware_is_offered_an_update_never_flashed_unasked() {
        // Even a positively identified board (auto_flash) is only offered it:
        // its firmware works.
        for auto_flash in [false, true] {
            let mut m = BringUp::new();
            let _ = m.handle(port_ready(Some("nano"), auto_flash, true));
            assert_eq!(m.handle(outdated()), vec![Action::ClosePort, update_offer("nano")]);
            assert!(m.is_offering());
            assert!(!m.is_connected());
            assert_eq!(
                m.handle(Event::FlashConfirmed),
                vec![notify(Phase::Flashing { board: "nano".into() }), Action::Flash { board: "nano".into() }]
            );
            let _ = m.handle(Event::FlashOk);
            assert_eq!(m.handle(Event::ProbeOk), vec![notify(Phase::Connected)]);
        }
    }

    #[test]
    fn declining_the_update_connects_with_the_old_firmware() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), false, true));
        let _ = m.handle(outdated());
        assert_eq!(
            m.handle(Event::FlashDeclined),
            vec![notify(Phase::Connecting), Action::Probe { after_flash: false }]
        );
        // The same firmware answers again: no second offer.
        assert_eq!(m.handle(outdated()), vec![notify(Phase::Connected)]);
        assert!(m.is_connected());
    }

    #[test]
    fn outdated_firmware_connects_when_nobody_is_asked() {
        // A reconnect / background attempt, or an unknown device.
        for (board, explicit) in [(Some("nano"), false), (None, true)] {
            let mut m = BringUp::new();
            let _ = m.handle(port_ready(board, false, explicit));
            assert_eq!(m.handle(outdated()), vec![notify(Phase::Connected)]);
        }
        // After a flash the old build answering again is not offered again.
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        let _ = m.handle(Event::FlashOk);
        assert_eq!(m.handle(outdated()), vec![notify(Phase::Connected)]);
    }

    #[test]
    fn late_answers_never_touch_a_live_connection() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), true, true));
        let _ = m.handle(Event::ProbeOk);
        assert_eq!(m.handle(Event::FlashDeclined), vec![]);
        assert_eq!(m.handle(Event::FlashConfirmed), vec![]);
        assert!(m.is_connected());
    }

    #[test]
    fn unplug_withdraws_the_offer() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), false, true));
        let _ = m.handle(Event::ProbeFailed);
        assert_eq!(m.handle(Event::PortGone), vec![notify(Phase::Disconnected)]);
        assert_eq!(m.handle(Event::FlashConfirmed), vec![]);
    }

    #[test]
    fn new_port_waits_for_the_open_offer() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), false, true));
        let _ = m.handle(Event::ProbeFailed);
        assert!(m.is_offering());
        // Another device must not replace the offer the user is reading.
        assert_eq!(m.handle(port_ready(Some("nano"), false, true)), vec![]);
        assert!(m.is_offering());
        assert_eq!(
            m.handle(Event::FlashConfirmed),
            vec![
                notify(Phase::Flashing { board: "nano".into() }),
                Action::Flash { board: "nano".into() }
            ]
        );
        assert!(!m.is_offering());
    }

    #[test]
    fn background_guess_stays_quiet() {
        // A bridge chip seen in the background is probed, never offered or flashed.
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("nano"), false, false));
        assert_eq!(m.handle(Event::ProbeFailed), vec![notify(Phase::Disconnected)]);
        assert_eq!(m.handle(Event::FlashConfirmed), vec![]);
    }

    #[test]
    fn second_port_while_connected_is_ignored() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), false, false));
        let _ = m.handle(Event::ProbeOk);
        assert_eq!(m.handle(port_ready(Some("nano"), true, true)), vec![]);
        assert!(m.is_connected());
    }

    #[test]
    fn unplug_after_failed_attempt_keeps_error_phase() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        let _ = m.handle(Event::FlashFailed { detail: "boom".into() });
        // Unplugging the failed board must not overwrite the error the user is
        // reading with `disconnected`.
        assert_eq!(m.handle(Event::PortGone), vec![]);
    }

    #[test]
    fn flash_progress_is_passed_to_the_ui_while_flashing() {
        use crate::flasher::FlashPhase;
        let mut m = BringUp::new();
        let progress = FlashProgress { phase: FlashPhase::Writing, percent: 33 };
        assert_eq!(m.handle(Event::FlashProgress { progress }), vec![], "not flashing yet");
        let _ = m.handle(port_ready(Some("uno"), true, true));
        let _ = m.handle(Event::ProbeFailed);
        assert_eq!(
            m.handle(Event::FlashProgress { progress }),
            vec![Action::NotifyFlashProgress { progress }]
        );
    }

    #[test]
    fn unexpected_disconnect_from_usb_gone_stops_retry() {
        let mut m = BringUp::new();
        let _ = m.handle(port_ready(Some("uno"), false, false));
        let _ = m.handle(Event::ProbeOk);
        // Physical unplug: no retry (a future plug-in feeds PortReady itself).
        assert_eq!(
            m.handle(Event::PortGone),
            vec![Action::ClosePort, notify(Phase::Disconnected)]
        );
    }

    #[test]
    fn wire_shapes_are_camel_case_tagged() {
        let event: Event =
            serde_json::from_str(r#"{"type":"portReady","board":"nano","autoFlash":true,"explicit":true}"#)
                .expect("event json");
        assert_eq!(event, port_ready(Some("nano"), true, true));
        let json = serde_json::to_string(&Action::Notify {
            phase: Phase::Flashing { board: "nano".into() },
        })
        .expect("action json");
        assert_eq!(json, r#"{"type":"notify","phase":{"kind":"flashing","board":"nano"}}"#);
        let event: Event = serde_json::from_str(r#"{"type":"flashConfirmed"}"#).expect("confirm json");
        assert_eq!(event, Event::FlashConfirmed);
        let json = serde_json::to_string(&Phase::ConfirmFlash { board: "nano".into(), outdated: None })
            .expect("phase json");
        assert_eq!(json, r#"{"kind":"confirmFlash","board":"nano","outdated":null}"#);
    }
}
