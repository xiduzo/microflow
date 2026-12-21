//! Desktop host for the shared `microflow_core::runtime::FlowRuntime`.
//!
//! `core::FlowRuntime` is `!Send` (single-threaded `Rc`/`RefCell`), so it cannot
//! sit in Tauri `State` (needs `Send + Sync`) or behind `Arc<TokioMutex>` the way
//! the desktop's own runtime does. The re-host confines it to a single **actor
//! thread** that also owns the serial port; everything else talks to it over a
//! `Send + Sync` `UnboundedSender<ActorMsg>` kept in `AppState`. The `!Send`
//! runtime is built *inside* the thread, so nothing unsendable ever crosses the
//! spawn boundary — only `Send` handles (services, the channel)
//! do.
//!
//! **Inbound serial.** A board session reads its port on a **reader thread**
//! of its own (a second handle on the port) that posts what arrives into the
//! actor's channel as [`ActorMsg::Bytes`]. The actor then only ever waits on
//! its channel: a message is taken up the moment it arrives, and the board's
//! bytes take their turn in arrival order with everything else, so neither a
//! quiet board nor a busy flow holds the other up. A port that cannot give a
//! second handle to read from — every port on Windows, see
//! [`SerialIo::reader`] — is read by the actor itself, between messages (see
//! `Actor::run`).
//!
//! Each message maps to one core entry point whose returned [`Effects`] the actor
//! applies: write `outbound_bytes` to the port, arm host timers for `wakeups`
//! (each posts an `ActorMsg::Wake` at its deadline, see
//! [`timers`](crate::runtime::timers)), cancel them on `cancellations`, and hand the
//! turn's component events to the [`EventBatch`], which sends the webview at
//! most one `component-events` message per frame interval (see
//! [`event_batch`](crate::runtime::event_batch)). On `Connect` the runtime is rebuilt fresh and the last flow
//! re-applied, so a (re)connected board gets clean pin-mode/reporting init — the
//! same model the browser reactor uses (a fresh runtime per connection).
//!
//! **Supervision.** Every turn — one message, or one serial read — runs under
//! `catch_unwind`. A panic throws the runtime away (its invariants died with
//! the turn), puts the board in a safe state, and respawns a fresh runtime
//! seeded from the live session's pin table with the last flow re-applied; the
//! webview hears `runtime-crashed`. After [`supervisor::CRASH_LIMIT`] panics in
//! [`supervisor::CRASH_WINDOW`] the actor halts instead and waits for
//! [`ActorMsg::Restart`]. The policy half lives in [`supervisor`].
//!
//! [`Effects`]: microflow_core::runtime::Effects

use crate::hardware::SessionId;
use crate::runtime::cloud_performer::{CloudPerformer, Reconciled};
use crate::runtime::event_batch::{EventBatch, Offer};
use crate::runtime::webview_events::WebviewEvents;
use crate::runtime::supervisor::{self, CrashGuard, Fault, RuntimeCrash, RuntimeStatus, Verdict};
use crate::runtime::timers::{TimerId, Timers};
use microflow_core::flow_sync::{FlowModel, FlowSync};
use microflow_core::runtime::{
    CloudRequest, CloudRequestKind, ComponentEvent, ComponentValue, Effects,
    EffectsSink, FlowRuntime, NodeDiagnostic, Wakeup, WakeupId,
};
use serde::Serialize;
use std::any::Any;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

/// The serial read timeout of a session's reader thread: how long one read of
/// a silent port waits, which is how soon the thread notices its session
/// ended.
const READ_TIMEOUT_MS: u64 = 10;

/// The serial read timeout of a port the actor reads itself (every port on
/// Windows): how long the idle read of a silent port keeps the actor from its
/// queue. A message that arrives during that read — a timer above all — waits
/// for it to end, so this is how late a timer can fire on a quiet board: at
/// 10 ms a 60 Hz oscillator ran at 46 ticks a second, each a median 7 ms late.
/// One millisecond is the shortest a serial port takes, and a thousand short
/// reads a second is the price of not spinning. Only the idle read waits it
/// out — between queued messages such a port is read only when it has bytes
/// (see `Actor::run`).
const POLLED_READ_TIMEOUT_MS: u64 = 1;

/// A message the actor thread processes; each carries only `Send` data and maps
/// to one `FlowRuntime` entry point.
pub enum ActorMsg {
    /// A board connected: seed the codec's pin table (`FirmataSession.pinsJson`
    /// shape) and take ownership of the open port for raw read/write, as the
    /// board link's `session`.
    Connect {
        port: Box<dyn serialport::SerialPort>,
        pins_json: String,
        session: SessionId,
    },
    /// The board link ended the connection: drop the port, keep the flow state.
    Disconnect,
    /// A flow update (`flow_update` command): a snapshot, or a delta on the
    /// held version (ADR-0005). Replies once the flow is applied to the
    /// runtime, with the [`Reconciled`] of its MQTT subscriptions: the command
    /// waits on it, so it returns with the flow's topics subscribed. A delta on
    /// another version is refused with a `RESYNC_PREFIX` error.
    FlowUpdate {
        sync: FlowSync,
        reply: oneshot::Sender<Result<Reconciled, String>>,
    },
    /// An external component call (`component_call` command).
    Call {
        id: String,
        method: String,
        value: ComponentValue,
    },
    /// A hotkey press/release (`key_event`). The runtime delivers it to the
    /// nodes listening on `accelerator` (`FlowRuntime::dispatch_key_event`).
    /// `pressed` distinguishes key-down (`true`) from key-up (`false`).
    Key { accelerator: String, pressed: bool },
    /// An inbound MQTT / Figma broker payload routed to a subscribe component.
    Deliver {
        id: String,
        topic: String,
        payload: Vec<u8>,
    },
    /// A raw MIDI message from the open `midir` input `port_name`. The runtime
    /// delivers it to the `Midi` in-nodes listening to that port
    /// (`FlowRuntime::dispatch_midi_message`).
    MidiMessage { port_name: String, bytes: Vec<u8> },
    /// Bytes the board sent, read by `session`'s reader thread. Bytes of a
    /// session that is no longer the live one are dropped.
    Bytes { session: SessionId, bytes: Vec<u8> },
    /// `session`'s reader thread hit a real I/O failure and stopped: the
    /// session is over, and the actor reports it as it reports a failed write.
    ReadFailed { session: SessionId, error: std::io::Error },
    /// An async cloud-node result re-entering the runtime (the `CloudEmitter`
    /// path) — folded in via `FlowRuntime::inject_event`.
    Inject {
        source: Arc<str>,
        handle: String,
        value: ComponentValue,
    },
    /// A host timer fired: deliver `method` to `node_id` via `FlowRuntime::wake`.
    /// `id` lets the actor drop the fired timer from its table; `epoch` names
    /// the runtime instance that armed it, so a timer from a runtime since
    /// thrown away (replug, respawn) is dropped instead of waking the new one.
    Wake {
        id: WakeupId,
        epoch: u64,
        node_id: String,
        method: String,
    },
    /// The flush timer of the held `component-events` batch fired. `batch`
    /// names the batch it was armed for: one that already went out (it filled
    /// up, or something flushed it) is not this timer's to send.
    FlushEvents { batch: u64 },
    /// Leave a crash-loop halt (`runtime_restart`): forget the recorded panics
    /// and respawn the runtime. A no-op beyond the reset when not halted.
    Restart,
    /// Whether the runtime is halted (`runtime_status`).
    Status { reply: oneshot::Sender<RuntimeStatus> },
    /// Tear the actor down (app exit).
    Shutdown,
}

impl ActorMsg {
    /// The turn's name in a crash fingerprint. Low-cardinality on purpose.
    #[must_use]
    pub fn op(&self) -> &'static str {
        match self {
            Self::Connect { .. } => "connect",
            Self::Disconnect => "disconnect",
            Self::FlowUpdate { .. } => "flowUpdate",
            Self::Call { .. } => "dispatch",
            Self::Key { .. } => "keyEvent",
            Self::Deliver { .. } => "deliverMessage",
            Self::MidiMessage { .. } => "midiMessage",
            Self::Bytes { .. } => "feedBytes",
            Self::ReadFailed { .. } => "serialRead",
            Self::Inject { .. } => "injectEvent",
            Self::Wake { .. } => "wake",
            Self::FlushEvents { .. } => "flushEvents",
            Self::Restart => "restart",
            Self::Status { .. } => "status",
            Self::Shutdown => "shutdown",
        }
    }

    /// A message that is a turn of the flow — dropped while the actor is
    /// halted, since there is no runtime it may trust to take it.
    fn drives_runtime(&self) -> bool {
        matches!(
            self,
            Self::Call { .. }
                | Self::Key { .. }
                | Self::Deliver { .. }
                | Self::MidiMessage { .. }
                | Self::Bytes { .. }
                | Self::Inject { .. }
                | Self::Wake { .. }
        )
    }

    /// A message after which the webview must be up to date: the held
    /// `component-events` go out as soon as it is handled, without waiting for
    /// their interval. These are the edges of a run of flow turns — the flow
    /// changed or stopped, the board came or went, the runtime restarts, the
    /// app is closing.
    fn ends_event_batch(&self) -> bool {
        matches!(
            self,
            Self::Connect { .. }
                | Self::Disconnect
                | Self::FlowUpdate { .. }
                | Self::ReadFailed { .. }
                | Self::Restart
                | Self::Shutdown
        )
    }
}

/// Where events to the webview go: the actor's through [`WebviewEvents`] (the
/// webview's channel), the brokers' through the Tauri `AppHandle`, a recorder
/// in the tests — the seam that keeps the actor (and its
/// supervision) testable without a Tauri app.
pub trait HostEvents {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S);
}

impl HostEvents for AppHandle {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
        let _ = Emitter::emit(self, event, payload);
    }
}

/// What a halted actor answers a `flow_update` with. The flow is kept for the
/// restart; it is not running.
pub const HALTED: &str = "the flow runtime is halted after crashing repeatedly; reload to restart it";

/// Spawn the actor thread. The caller owns the channel (so the `Send + Sync`
/// sender can live on `AppState` + the hardware [`ActorLink`]) and the
/// `session_ended` sender: the actor reports a serial I/O failure on it as a
/// fact, and the hardware board link — the one owner of connection state —
/// decides what it means. The `!Send` `FlowRuntime` is built inside the thread,
/// so nothing unsendable crosses the spawn boundary.
///
/// Returns the [`ActorStopped`] the app waits on at exit, after sending
/// [`ActorMsg::Shutdown`].
#[must_use]
pub fn run_actor(
    rx: UnboundedReceiver<ActorMsg>,
    self_tx: UnboundedSender<ActorMsg>,
    session_ended: Sender<SessionId>,
    events: WebviewEvents,
    cloud: Arc<CloudPerformer>,
) -> ActorStopped {
    supervisor::install_panic_hook();
    spawn_actor(rx, move || Actor::new(events, cloud, self_tx, session_ended, Box::new(FlowRuntime::new)))
}

/// Run the actor `build` makes on its own thread until `Shutdown` (or every
/// sender is gone). The actor is dropped *before* the thread reports itself
/// stopped, so a live board session has written its safe state by then.
fn spawn_actor<E: HostEvents + 'static>(
    rx: UnboundedReceiver<ActorMsg>,
    build: impl FnOnce() -> Actor<E> + Send + 'static,
) -> ActorStopped {
    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("microflow-runtime".into())
        .spawn(move || {
            // `run` consumes the actor; returning drops it, and with it the
            // board session (whose `Drop` writes the safe state).
            build().run(rx);
            log::info!("[actor] runtime thread stopped");
            let _ = stopped_tx.send(());
        })
        .expect("spawn microflow-runtime thread");
    ActorStopped(stopped_rx)
}

/// How long app exit waits for the actor to stop. The actor notices
/// `Shutdown` at once (within one serial read timeout when it reads the port
/// itself); the rest is the safe-state write.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// The actor thread's "I have stopped" signal. Tauri exits the process as soon
/// as its exit handler returns, which would kill the actor mid-read without
/// ever dropping its board session — so the board would keep driving whatever
/// the flow left on. The exit handler sends `Shutdown`, then waits here.
pub struct ActorStopped(std::sync::mpsc::Receiver<()>);

impl ActorStopped {
    /// Wait up to `grace` for the actor thread to stop. `true` once it has
    /// (or died: a thread that unwound past the supervisor dropped its session
    /// on the way out, too); `false` on timeout.
    #[must_use]
    pub fn wait(&self, grace: Duration) -> bool {
        !matches!(self.0.recv_timeout(grace), Err(std::sync::mpsc::RecvTimeoutError::Timeout))
    }
}

/// The hardware board link's seam to the runtime actor: hands it a detected
/// board's port and takes it back. Holds no connection state of its own — the
/// board link owns that; the actor only reports facts back, by [`SessionId`].
#[derive(Clone)]
pub struct ActorLink {
    actor: UnboundedSender<ActorMsg>,
}

impl ActorLink {
    #[must_use]
    pub fn new(actor: UnboundedSender<ActorMsg>) -> Self {
        Self { actor }
    }

    /// Hand the freshly-detected board (open port + `pins_json`) to the actor as
    /// `session`.
    pub fn connect_board(
        &self,
        port: Box<dyn serialport::SerialPort>,
        pins_json: String,
        session: SessionId,
    ) {
        let _ = self.actor.send(ActorMsg::Connect { port, pins_json, session });
    }

    /// Tell the actor to drop the board's port.
    pub fn disconnect(&self) {
        let _ = self.actor.send(ActorMsg::Disconnect);
    }
}

/// The serial byte stream the actor needs from a port. `Box<dyn SerialPort>`
/// is one; a test stands in a fake.
pub trait SerialIo: Read + Write + Send {
    /// How many inbound bytes a `read` would return without waiting.
    ///
    /// # Errors
    /// Whatever the port reports when it cannot tell (a gone device, usually).
    fn bytes_to_read(&mut self) -> std::io::Result<u32>;

    /// A second handle on the same port for the session's reader thread to
    /// read from, while this one stays with the actor for writing. Its reads
    /// must give up after [`READ_TIMEOUT_MS`]. `None` when the
    /// port cannot give one: the actor then reads this handle itself.
    fn reader(&mut self) -> Option<Box<dyn Read + Send>>;

    /// The baud the port is set to, when it can say.
    fn baud(&mut self) -> Option<u32> {
        None
    }
}

impl SerialIo for Box<dyn serialport::SerialPort> {
    fn baud(&mut self) -> Option<u32> {
        serialport::SerialPort::baud_rate(self.as_ref()).ok()
    }

    fn bytes_to_read(&mut self) -> std::io::Result<u32> {
        serialport::SerialPort::bytes_to_read(self.as_ref()).map_err(Into::into)
    }

    fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
        // Windows: `serialport` opens a COM port for synchronous I/O, and a
        // cloned handle is the same file object, on which the system runs one
        // operation at a time. A reader waiting in its read would hold every
        // write of the actor's back for up to the read timeout — so there the
        // actor reads the port itself, which never waits on a silent board
        // between messages.
        if cfg!(windows) {
            return None;
        }
        let mut clone = match self.try_clone() {
            Ok(clone) => clone,
            Err(e) => {
                log::warn!("[actor] the serial port gives no second handle ({e}); reading it from the actor");
                return None;
            }
        };
        // A reader that could wait forever would never see its session end.
        if let Err(e) = clone.set_timeout(Duration::from_millis(READ_TIMEOUT_MS)) {
            log::warn!("[actor] the serial port's second handle takes no timeout ({e}); reading it from the actor");
            return None;
        }
        Some(Box::new(clone))
    }
}

/// A board session's reader thread, as the session holds it. Dropping it asks
/// the thread to stop and waits for it to let go of its handle on the port —
/// which it does within one read timeout — so a dropped session has released
/// the port. The wait is bounded ([`READER_STOP_GRACE`]): a session ends
/// without depending on a read returning.
struct SerialReader {
    stop: Arc<AtomicBool>,
    /// Disconnects when the thread has dropped its handle on the port.
    released: std::sync::mpsc::Receiver<()>,
}

/// How long a dropped session waits for its reader thread to release the
/// port: a few read timeouts. A reader that has not stopped by then is left
/// to stop on its own.
const READER_STOP_GRACE: Duration = Duration::from_millis(READ_TIMEOUT_MS * 5);

impl SerialReader {
    /// Read `port` until the session ends, posting what arrives to `actor` as
    /// `session`'s bytes, in the order read. A real I/O failure is posted too,
    /// and ends the thread; a timeout is a silent board.
    fn spawn(
        session: SessionId,
        mut port: Box<dyn Read + Send>,
        actor: UnboundedSender<ActorMsg>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (releasing, released) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new().name("microflow-serial-reader".into()).spawn(move || {
            let mut buf = [0u8; 256];
            while !stopped.load(Ordering::Acquire) {
                let message = match port.read(&mut buf) {
                    // Nothing, without the wait a timeout is: do not spin on it.
                    Ok(0) => {
                        std::thread::sleep(Duration::from_millis(READ_TIMEOUT_MS));
                        continue;
                    }
                    Ok(n) => ActorMsg::Bytes { session, bytes: buf[..n].to_vec() },
                    Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => continue,
                    Err(error) => {
                        // A session that already ended does not fail again.
                        if !stopped.load(Ordering::Acquire) {
                            let _ = actor.send(ActorMsg::ReadFailed { session, error });
                        }
                        break;
                    }
                };
                if stopped.load(Ordering::Acquire) || actor.send(message).is_err() {
                    break;
                }
            }
            drop(port);
            drop(releasing);
            log::debug!("[actor] serial reader of session {session} stopped");
        })?;
        Ok(Self { stop, released })
    }
}

impl Drop for SerialReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Nothing is ever sent: this returns when the thread drops its end.
        if self.released.recv_timeout(READER_STOP_GRACE) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            log::warn!("[actor] a serial reader thread has not stopped; its session ended without it");
        }
    }
}

/// What a session at the fast baud holds to keep its board there.
///
/// Microflow's firmware keeps a confirmed baud across a reset
/// (`MicroflowFeatures::BAUD_RESUME`): the board boots at it, announces its
/// firmware there, and waits half a second for a host to confirm the baud
/// before it gives the baud up and goes to 57600. The session is that host:
/// it answers the announcement with the confirmation, ahead of anything the
/// runtime writes to re-apply the flow, so the reset costs the session a boot
/// and nothing else. When the session ends it sends the board back to the
/// first baud, where the next host looks for it.
struct KeptBaud {
    /// `MICROFLOW_BAUD` for the session's baud.
    confirm: Vec<u8>,
    /// `MICROFLOW_BAUD` for the first baud.
    release: Vec<u8>,
    /// The last byte read opened a sysex: a firmware report's two first bytes
    /// can arrive in two reads.
    sysex_opened: bool,
}

impl KeptBaud {
    /// Whether `bytes`, read after everything read before, hold the start of
    /// a firmware report: a board that booted.
    fn announced_in(&mut self, bytes: &[u8]) -> bool {
        use microflow_core::firmata::{REPORT_FIRMWARE, START_SYSEX};
        let mut announced = false;
        for &byte in bytes {
            announced |= self.sysex_opened && byte == REPORT_FIRMWARE;
            self.sysex_opened = byte == START_SYSEX;
        }
        announced
    }
}

/// A serial I/O failure ended the session (already reported).
#[derive(Debug)]
pub struct SessionEnded;

/// One live board connection as the actor holds it: the open port plus the
/// session id the board link minted for it. The first real I/O failure is
/// reported — once, by id — to the board link, which decides what it means;
/// the caller drops the session.
///
/// A session whose port gives a second handle reads it on a thread of its own
/// ([`BoardSession::with_reader`]), which posts the bytes — and a read failure
/// — to the actor; the session stays the one place a failure is reported from
/// ([`BoardSession::read_failed`]), and the one writer. The thread is told to
/// stop when the session is dropped, whatever ends it.
///
/// Dropping a healthy session writes the board's **safe state** first
/// ([`microflow_core::firmata::encode_safe_state`], the encoder the browser
/// link uses too), so nothing the flow drove stays driven. Drop is the one
/// place every end passes through: a deliberate disconnect (`ActorMsg::Disconnect`),
/// app exit (`Shutdown` ends the actor, and the exit waits for it — see
/// [`ActorStopped`]), a replacing `Connect`, and a panic
/// that escapes the actor's supervision and unwinds the thread. A panic the
/// supervisor catches keeps the session for the respawned runtime and writes
/// the safe state through [`BoardSession::write_safe_state`] instead. A
/// session that ended on an I/O failure skips it: the link that failed cannot
/// carry the reset.
pub struct BoardSession {
    id: SessionId,
    port: Box<dyn SerialIo>,
    ended: Sender<SessionId>,
    /// Written on drop while the link is healthy; empty = nothing to write.
    safe_state: Vec<u8>,
    /// An I/O failure was reported; the port is not written again.
    failed: bool,
    /// The thread reading the port, when the port gave it a handle of its
    /// own; `None` = the actor reads `port` itself. Stops with the session.
    reader: Option<SerialReader>,
    /// Set while the session runs at the fast baud.
    kept_baud: Option<KeptBaud>,
}

impl BoardSession {
    #[must_use]
    pub fn new(id: SessionId, port: Box<dyn SerialIo>, ended: Sender<SessionId>) -> Self {
        Self { id, port, ended, safe_state: Vec::new(), failed: false, reader: None, kept_baud: None }
    }

    /// The session runs at `baud`: at the fast baud — which only the probe's
    /// switch on Microflow's firmware reaches — it keeps the board there
    /// through a reset and sends it back when it ends (see [`KeptBaud`]).
    /// Any other baud, a third-party sketch's 115200 included, and `None` (a
    /// port that cannot say) change nothing: no such board is sent a
    /// `MICROFLOW_BAUD`.
    #[must_use]
    pub fn at_baud(mut self, baud: Option<u32>) -> Self {
        use microflow_core::firmata::probe::{FAST_BAUD, FIRST_BAUD};
        let codec = microflow_core::firmata::FirmataClient::new();
        self.kept_baud = baud.filter(|&baud| baud == FAST_BAUD).map(|baud| KeptBaud {
            confirm: codec.encode_baud_request(baud),
            release: codec.encode_baud_request(FIRST_BAUD),
            sysex_opened: false,
        });
        self
    }

    /// `bytes` came in from the board. If they announce its firmware — it
    /// booted — and the session keeps a baud, confirm the baud to it.
    ///
    /// # Errors
    /// [`SessionEnded`] on an I/O failure, after reporting it.
    pub fn confirm_baud_if_announced(&mut self, bytes: &[u8]) -> Result<(), SessionEnded> {
        let Some(kept) = self.kept_baud.as_mut() else { return Ok(()) };
        if !kept.announced_in(bytes) {
            return Ok(());
        }
        log::info!("[actor] the board of session {} booted at the session's baud; confirming it", self.id);
        let confirm = kept.confirm.clone();
        self.write(&confirm)
    }

    /// Start reading the port on a thread of the session's own, posting what
    /// arrives to `actor` as [`ActorMsg::Bytes`]. A port with no second handle
    /// to give (or a thread that will not start) leaves the session as it is,
    /// for the actor to read.
    #[must_use]
    pub fn with_reader(mut self, actor: &UnboundedSender<ActorMsg>) -> Self {
        if let Some(port) = self.port.reader() {
            match SerialReader::spawn(self.id, port, actor.clone()) {
                Ok(reader) => self.reader = Some(reader),
                Err(e) => log::warn!("[actor] no serial reader thread ({e}); reading the port from the actor"),
            }
        }
        self
    }

    /// Whether the session reads its port on its own thread.
    #[must_use]
    pub fn has_reader(&self) -> bool {
        self.reader.is_some()
    }

    /// The reader thread's read failed with `error`: report the session's end,
    /// as a failed [`Self::read`] does.
    pub fn read_failed(&mut self, error: &std::io::Error) {
        let _ = self.end("read", error);
    }

    /// Write `bytes` (the board's safe state) when this session is dropped
    /// while healthy.
    #[must_use]
    pub fn with_safe_state(mut self, bytes: Vec<u8>) -> Self {
        self.safe_state = bytes;
        self
    }

    /// Read whatever arrived; `Ok(0)` when nothing did within the port timeout.
    ///
    /// # Errors
    /// [`SessionEnded`] on a real I/O failure, after reporting it.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, SessionEnded> {
        match self.port.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => Ok(0),
            Err(e) => Err(self.end("read", &e)),
        }
    }

    /// Whether a [`Self::read`] is worth making right now without waiting out
    /// the port timeout: the port holds inbound bytes, or cannot say. A port
    /// that fails to answer counts as "yes" on purpose — the read that follows
    /// is what finds (and reports) a dead link.
    pub fn has_pending_input(&mut self) -> bool {
        !matches!(self.port.bytes_to_read(), Ok(0))
    }

    /// Write `bytes` in full. No `flush()`: on macOS it blocks (`tcdrain`) until
    /// the bytes finish transmitting, so flushing every outbound batch made a
    /// 60fps oscillator's write take longer than its tick period and starve the
    /// serial read (see `Actor::run`). `write_all` hands the bytes to the OS in
    /// order; the kernel transmits them — synchronous drain isn't needed.
    ///
    /// # Errors
    /// [`SessionEnded`] on an I/O failure, after reporting it.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), SessionEnded> {
        self.port.write_all(bytes).map_err(|e| self.end("write", &e))
    }

    fn end(&mut self, op: &str, error: &std::io::Error) -> SessionEnded {
        log::warn!("[actor] serial {op} error on session {}: {error}; dropping board", self.id);
        self.failed = true;
        let _ = self.ended.send(self.id);
        SessionEnded
    }
}

impl BoardSession {
    /// Write the safe state now and keep the session — the actor's answer to a
    /// panic, where the board stays connected for the respawned runtime. A
    /// no-op on a session without one.
    ///
    /// # Errors
    /// [`SessionEnded`] on an I/O failure, after reporting it.
    pub fn write_safe_state(&mut self) -> Result<(), SessionEnded> {
        if self.failed || self.safe_state.is_empty() {
            return Ok(());
        }
        let bytes = self.safe_state.clone();
        self.write(&bytes)
    }
}

impl Drop for BoardSession {
    /// Best effort: a failure here is not reported — the session is already
    /// over, and the board link learns about a gone port from the port scan.
    fn drop(&mut self) {
        if self.failed {
            return;
        }
        if !self.safe_state.is_empty() {
            match self.port.write_all(&self.safe_state) {
                Ok(()) => log::info!("[actor] wrote the safe state to session {}", self.id),
                Err(e) => log::debug!("[actor] safe state not written to session {}: {e}", self.id),
            }
        }
        // Last: everything before it was written at the session's baud.
        if let Some(kept) = &self.kept_baud {
            if let Err(e) = self.port.write_all(&kept.release) {
                log::debug!("[actor] session {}'s board not sent back to the first baud: {e}", self.id);
            }
        }
    }
}

/// The safe state for the board a `pins_json` describes: its pin profile, as
/// the browser uses its detection codec's.
fn safe_state_for(pins_json: &str) -> Vec<u8> {
    use microflow_core::firmata::{encode_safe_state, PinInfo, PinProfile};
    let infos = serde_json::from_str::<Vec<PinInfo>>(pins_json).unwrap_or_default();
    encode_safe_state(&PinProfile::from_pin_infos(&infos))
}

/// Builds a fresh runtime: `FlowRuntime::new` in the app; tests add a node.
type RuntimeFactory = Box<dyn Fn() -> FlowRuntime>;

/// Owns the `!Send` `FlowRuntime` + the serial port; lives entirely on one thread.
struct Actor<E: HostEvents> {
    rt: FlowRuntime,
    /// How a fresh runtime is built — on connect, and on respawn after a panic.
    make_runtime: RuntimeFactory,
    /// Bumped each time the runtime is rebuilt; a `Wake` armed by an older
    /// runtime is stale.
    epoch: u64,
    /// The board connection while one is live; `None` otherwise.
    session: Option<BoardSession>,
    /// The live session's pin table (`FirmataSession.pinsJson` shape), kept so
    /// a respawned runtime is seeded exactly as the connect seeded the last one.
    pins_json: Option<String>,
    /// The flow as the editor last synced it, kept apart from the runtime so a
    /// rebuilt one (on (re)connect, after a panic) starts on it as a snapshot
    /// at the same version — the editor's next delta still applies.
    flow: FlowModel,
    /// The crash-loop guard.
    guard: CrashGuard,
    /// The guard tripped: no runtime drives the board until `Restart`.
    halted: bool,
    /// The crash that tripped the guard, for `runtime_status`.
    halt_crash: Option<RuntimeCrash>,
    events: E,
    self_tx: UnboundedSender<ActorMsg>,
    /// Where a [`BoardSession`] reports its own end (to the board link).
    session_ended: Sender<SessionId>,
    /// Monotonic clock origin; `now_ms` is elapsed-since-start.
    start: Instant,
    /// When the turn being handled started: the runtime's `now`, and the
    /// moment the delays of the timers it arms count from.
    now: Instant,
    /// The thread that posts a fired timer to the actor's queue.
    host_timers: Timers,
    /// Live host timers keyed by wakeup id, so cancellations + fired timers
    /// can be dropped.
    timers: HashMap<WakeupId, TimerId>,
    /// Performs cloud `Effects` (ADR-0009) on the broker pool and owns the MQTT
    /// subscriptions. `EffectsSink::perform_cloud` delegates here.
    cloud: Arc<CloudPerformer>,
    /// Open `midir` connections; inputs reconciled per flow update, outputs
    /// opened lazily per `MidiSend`. Thread-confined like the runtime.
    midi: crate::runtime::midi::MidiManager,
    /// The component events held for the next `component-events` message.
    ui_events: EventBatch,
    /// Counts the batches sent, so a [`ActorMsg::FlushEvents`] can tell
    /// whether the batch it was armed for is still the one held.
    ui_batch: u64,
    /// The armed flush timer; `None` whenever `ui_events` is empty.
    flush_timer: Option<TimerId>,
}

impl<E: HostEvents> Actor<E> {
    fn new(
        events: E,
        cloud: Arc<CloudPerformer>,
        self_tx: UnboundedSender<ActorMsg>,
        session_ended: Sender<SessionId>,
        make_runtime: RuntimeFactory,
    ) -> Self {
        let start = Instant::now();
        // Cloud nodes are sans-IO and auto-registered by core (the `cloud`
        // feature); the actor only supplies the `CloudPerformer` that performs
        // their recorded requests.
        Self {
            rt: make_runtime(),
            make_runtime,
            epoch: 0,
            session: None,
            pins_json: None,
            flow: FlowModel::new(),
            guard: CrashGuard::default(),
            halted: false,
            halt_crash: None,
            events,
            host_timers: Timers::new(self_tx.clone()),
            self_tx,
            session_ended,
            start,
            now: start,
            timers: HashMap::new(),
            cloud,
            midi: crate::runtime::midi::MidiManager::new(),
            ui_events: EventBatch::default(),
            ui_batch: 0,
            flush_timer: None,
        }
    }

    /// Advance the runtime clock to now: the start of a turn.
    fn set_now(&mut self) {
        self.now = Instant::now();
        self.rt.set_now(self.now.duration_since(self.start).as_secs_f64() * 1000.0);
    }

    fn run(mut self, mut rx: UnboundedReceiver<ActorMsg>) {
        self.run_until_stopped(&mut rx);
        // Whatever ended the loop, nothing held is left behind.
        self.flush_events();
    }

    fn run_until_stopped(&mut self, rx: &mut UnboundedReceiver<ActorMsg>) {
        loop {
            // Drain queued messages — but read the serial port after EACH one so a
            // relentless outbound wake loop can never starve inbound reads. A 60fps
            // oscillator arms a `_tick` every ~16ms; if we drained the WHOLE queue
            // before reading (as this once did) and processing a wake takes longer
            // than that period, the queue never empties, `pump_port` never runs,
            // and every input (buttons, I2C, NFC) goes silent while outbound floods.
            //
            // The read between messages happens only when the port holds bytes:
            // a read on a silent port waits out its timeout, which put that
            // wait behind every queued message (a 60fps timer could not keep its
            // period on a quiet board). Bytes that are there are still read after
            // every message; the wait for bytes that are not belongs to the idle
            // read below.
            //
            // All of that is for a session the actor reads itself. A session with
            // a reader thread has its bytes in this queue already, as
            // `ActorMsg::Bytes` in arrival order between the wakes — the queue's
            // order is what keeps them from being starved — and the actor never
            // touches its port to read.
            //
            // Held `component-events` are sent by their flush timer, which
            // posts to this queue like any other timer. Under a backlog that
            // message waits its turn, so the deadline is also checked after
            // each message: a busy queue cannot hold the webview's events
            // back, and the check is one clock read.
            loop {
                match rx.try_recv() {
                    Ok(msg) => {
                        if !self.step(msg) {
                            return;
                        }
                        if self.polled_session().is_some_and(BoardSession::has_pending_input) {
                            self.supervised_pump();
                        }
                        self.flush_events_if_due();
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }

            // Idle: keep reading a port the actor reads itself; otherwise block
            // for the next message — from a command, a timer, or the session's
            // reader thread (no polling, no busy spin).
            if self.polled_session().is_some() {
                self.supervised_pump();
                self.flush_events_if_due();
            } else {
                match rx.blocking_recv() {
                    Some(msg) => {
                        if !self.step(msg) {
                            return;
                        }
                    }
                    None => return,
                }
            }
        }
    }

    /// One message as a supervised turn. Returns `false` on shutdown.
    fn step(&mut self, msg: ActorMsg) -> bool {
        let op = msg.op();
        self.supervised(op, |actor| actor.handle(msg))
    }

    /// The live session, when the actor is the one reading its port.
    fn polled_session(&mut self) -> Option<&mut BoardSession> {
        self.session.as_mut().filter(|session| !session.has_reader())
    }

    /// One serial read as a supervised turn.
    fn supervised_pump(&mut self) {
        self.supervised("feedBytes", |actor| {
            actor.pump_port();
            true
        });
    }

    /// Run `turn`; a panic inside it is caught here and answered by
    /// [`Self::recover`] instead of killing the thread (and the port with it).
    fn supervised(&mut self, op: &'static str, turn: impl FnOnce(&mut Self) -> bool) -> bool {
        match catch_unwind(AssertUnwindSafe(|| turn(self))) {
            Ok(keep_running) => keep_running,
            Err(payload) => {
                self.recover(op, &*payload);
                true
            }
        }
    }

    /// A turn panicked. Report it, throw the runtime away, put the board in a
    /// safe state, and — unless the crash guard trips — respawn. A respawn
    /// that panics too (the re-applied flow is what panics) is one more crash,
    /// so a deterministic fault halts after [`supervisor::CRASH_LIMIT`] tries.
    fn recover(&mut self, op: &'static str, payload: &(dyn Any + Send)) {
        let mut fault = Fault::capture(op);
        let mut message = supervisor::panic_message(payload).to_string();
        loop {
            let verdict = self.guard.record(Instant::now());
            log::error!(
                "[actor] runtime panicked in {} at {} (#{}): {message}",
                fault.op,
                fault.location,
                fault.fingerprint
            );
            let crash = fault.event(verdict == Verdict::Respawn, self.guard.recent());
            self.emit_in_order("runtime-crashed", crash.clone());
            // The panicked runtime's state is indeterminate (ADR-0017 D3): it
            // never drives the board again, and neither do its timers.
            self.rebuild_runtime(false);
            self.safe_state();
            if verdict == Verdict::Halt {
                log::error!("[actor] {} panics within the crash window; runtime halted", self.guard.recent());
                self.halted = true;
                self.halt_crash = Some(crash);
                // No runtime serves the flow's subscribers until the restart:
                // its MQTT subscriptions go, and the design-tool plugins hear
                // that Studio left. Nothing is asked of the runtime that
                // panicked; the restart reconciles the flow's wirings again.
                let _ = self.cloud.reconcile(Vec::new());
                return;
            }
            match catch_unwind(AssertUnwindSafe(|| self.respawn())) {
                Ok(()) => return,
                Err(payload) => {
                    fault = Fault::capture("respawn");
                    message = supervisor::panic_message(&*payload).to_string();
                }
            }
        }
    }

    /// A fresh runtime with the live session's pins and the last flow: the
    /// state a replug would reach, without the replug.
    fn respawn(&mut self) {
        self.halted = false;
        self.halt_crash = None;
        self.rebuild_runtime(true);
        self.apply_last_flow();
        // MQTT subscriptions. The `CloudPerformer` holds what the last flow
        // update that got through wired; the update that panicked (or one kept
        // while halted) never got that far, so the respawned runtime may wire
        // subscribers differently. Reconcile every time: it is a diff, so an
        // unchanged set touches nothing. Nobody waits on this one.
        let _ = self.cloud.reconcile(self.rt.collect_subscriber_wirings());
        // MIDI inputs live on the actor: reconcile the open ports against the
        // respawned runtime.
        self.midi.reconcile(&self.rt, &self.self_tx);
        log::info!("[actor] runtime respawned (epoch {})", self.epoch);
    }

    /// Replace the runtime with a fresh one and abort the old one's timers — the
    /// rebuild mints fresh wakeup ids, so stale timers would double-fire (e.g.
    /// an interval ticking twice as fast after a replug). `seed`: seed the pin
    /// table from the live session, if there is one.
    fn rebuild_runtime(&mut self, seed: bool) {
        for (_, timer) in self.timers.drain() {
            self.host_timers.cancel(timer);
        }
        self.epoch += 1;
        self.rt = (self.make_runtime)();
        if !seed || self.session.is_none() {
            return;
        }
        if let Some(pins_json) = &self.pins_json {
            if let Err(e) = self.rt.seed_pins(pins_json) {
                log::warn!("[actor] seed_pins failed: {e}");
            }
        }
    }

    /// Re-apply the last flow to the current runtime: clean pin-mode/reporting
    /// init on the board.
    fn apply_last_flow(&mut self) {
        if let Some(snapshot) = self.flow.to_snapshot() {
            self.set_now();
            match self.rt.sync_flow(snapshot) {
                Ok(effects) => self.apply(effects),
                Err(e) => log::error!("[actor] a snapshot was refused: {e}"),
            }
        }
    }

    /// Put the board in its safe state before a new runtime (or none) drives
    /// it: whatever the panicked flow drove — a motor, a relay — goes low,
    /// and the respawn's re-applied flow starts from a reset board. The
    /// session stays open; a write failure ends it like any other.
    fn safe_state(&mut self) {
        if let Some(session) = self.session.as_mut() {
            if session.write_safe_state().is_err() {
                self.session = None;
            }
        }
    }

    /// A board connected: hold its port, and — unless halted — build a fresh
    /// runtime seeded from its pin table and re-apply the flow.
    fn connect(&mut self, mut port: Box<dyn SerialIo>, pins_json: String, session: SessionId) {
        // Diagnostic (Bug B): the seeded table decides which pins the
        // runtime will accept analog reporting for (a pin needs
        // `analogChannel >= 0`). Logging the raw JSON distinguishes
        // "analog mapping never parsed" (no pin analog) from "A0 is not
        // pin 14 on this board" (some other pin carries the analog flag).
        log::info!("[actor] seeded pins_json: {pins_json}");
        // Replacing a live session drops it, which writes its safe state.
        // The old session's reader is stopping by the time the new one's starts.
        self.session = None;
        let baud = port.baud();
        let board = BoardSession::new(session, port, self.session_ended.clone())
            .with_safe_state(safe_state_for(&pins_json))
            .at_baud(baud)
            .with_reader(&self.self_tx);
        let reading = if board.has_reader() { "read on its own thread" } else { "read by the actor" };
        self.session = Some(board);
        self.pins_json = Some(pins_json);
        log::info!("[actor] board connected (session {session}, {reading})");
        if self.halted {
            return;
        }
        // Fresh runtime → clean pin-mode/reporting init on the new board.
        self.rebuild_runtime(true);
        self.apply_last_flow();
    }

    /// Process one message. Returns `false` on shutdown.
    fn handle(&mut self, msg: ActorMsg) -> bool {
        // Whatever state the runtime is in, a board that booted keeps its baud.
        if let ActorMsg::Bytes { session, bytes } = &msg {
            self.keep_baud(*session, bytes);
        }
        if self.halted && msg.drives_runtime() {
            return true;
        }
        // Every message is a turn on the clock as it stands: a flow update
        // arms its timers from now, like a wake does.
        self.set_now();
        let ends_event_batch = msg.ends_event_batch();
        let had_session = self.session.is_some();
        let keep_running = self.handle_message(msg);
        // A session a failed write ended mid-turn counts like a disconnect.
        if ends_event_batch || (had_session && self.session.is_none()) {
            self.flush_events();
        }
        keep_running
    }

    fn handle_message(&mut self, msg: ActorMsg) -> bool {
        match msg {
            ActorMsg::Connect { port, pins_json, session } => {
                // The actor's own handle is read only when the port gives the
                // session no second one; the reader thread's has its own timeout.
                let mut port = port;
                let _ = port.set_timeout(Duration::from_millis(POLLED_READ_TIMEOUT_MS));
                self.connect(Box::new(port), pins_json, session);
            }
            ActorMsg::Disconnect => {
                // Dropping the session writes the safe state (see `BoardSession`).
                self.session = None;
                log::info!("[actor] board disconnected");
            }
            ActorMsg::FlowUpdate { sync, reply } if self.halted => {
                // Kept for the restart (which reconciles the subscriptions),
                // but not running: say so rather than ack it.
                let kept = self.flow.apply(sync).map_err(|e| e.to_string());
                let _ = reply.send(Err(kept.err().unwrap_or_else(|| HALTED.to_string())));
            }
            ActorMsg::FlowUpdate { sync, reply } => {
                // The actor's copy decides: a delta it cannot take is the
                // editor's to answer with a snapshot, and the runtime never
                // sees it.
                if let Err(e) = self.flow.apply(sync.clone()) {
                    let _ = reply.send(Err(e.to_string()));
                    return true;
                }
                let effects = match self.rt.sync_flow(sync) {
                    Ok(effects) => effects,
                    // The runtime is on another version than the actor's copy
                    // (it cannot be: each rebuild starts it on the copy). Put
                    // it on the copy.
                    Err(e) => {
                        log::warn!("[actor] runtime refused a flow update the actor took ({e}); resyncing it");
                        self.flow.to_snapshot().and_then(|s| self.rt.sync_flow(s).ok()).unwrap_or_default()
                    }
                };
                self.apply(effects);
                // The webview has every event up to and including this update's
                // on its way before the command resolves.
                self.flush_events();
                // The reply carries the reconcile it is answered for: what the
                // command waits on cannot be anything older.
                let reconciled = self.cloud.reconcile(self.rt.collect_subscriber_wirings());
                let _ = reply.send(Ok(reconciled));
                // The flow changed, and with it the MIDI inputs it wants open.
                self.midi.reconcile(&self.rt, &self.self_tx);
            }
            ActorMsg::Call { id, method, value } => {
                let effects = self.rt.dispatch(&id, &method, value);
                self.apply(effects);
            }
            ActorMsg::Key { accelerator, pressed } => {
                let effects = self.rt.dispatch_key_event(&accelerator, pressed);
                self.apply(effects);
            }
            ActorMsg::Deliver { id, topic, payload } => {
                let effects = self.rt.deliver_message(&id, &topic, &payload);
                self.apply(effects);
            }
            ActorMsg::MidiMessage { port_name, bytes } => {
                let effects = self.rt.dispatch_midi_message(&port_name, &bytes);
                self.apply(effects);
            }
            ActorMsg::Bytes { session, bytes } => {
                // A reader outlives its session by up to one read: what it
                // posts after that belongs to no board the runtime knows.
                if self.session.as_ref().is_some_and(|live| live.id == session) {
                    let effects = self.rt.feed_bytes(&bytes);
                    self.apply(effects);
                }
            }
            ActorMsg::ReadFailed { session, error } => {
                if let Some(live) = self.session.as_mut().filter(|live| live.id == session) {
                    live.read_failed(&error);
                    self.session = None;
                }
            }
            ActorMsg::Inject { source, handle, value } => {
                let effects = self.rt.inject_event(&source, &handle, value);
                self.apply(effects);
            }
            ActorMsg::Wake { epoch, .. } if epoch != self.epoch => {
                // Armed by a runtime since thrown away (replug, respawn).
            }
            ActorMsg::Wake { id, node_id, method, .. } => {
                self.timers.remove(&id);
                let effects = self.rt.wake(&node_id, &method);
                self.apply(effects);
            }
            ActorMsg::FlushEvents { batch } => {
                if batch == self.ui_batch {
                    self.flush_events();
                }
            }
            ActorMsg::Status { reply } => {
                let _ = reply.send(RuntimeStatus { halted: self.halted, crash: self.halt_crash.clone() });
            }
            ActorMsg::Restart => {
                self.guard.reset();
                if self.halted {
                    log::info!("[actor] restart requested; leaving the crash-loop halt");
                    self.respawn();
                }
            }
            ActorMsg::Shutdown => return false,
        }
        true
    }

    /// `bytes` came in on `session`: confirm its baud to a board that booted
    /// (see [`KeptBaud`]), before the runtime writes anything in answer.
    fn keep_baud(&mut self, session: SessionId, bytes: &[u8]) {
        let Some(live) = self.session.as_mut().filter(|live| live.id == session) else { return };
        if live.confirm_baud_if_announced(bytes).is_err() {
            self.session = None;
            self.flush_events();
        }
    }

    /// Read available serial bytes into the codec and apply the resulting turn
    /// — for a session the actor reads itself; one with a reader thread is
    /// never read here. Halted, the bytes are read (so a dead port is still
    /// noticed) and dropped.
    fn pump_port(&mut self) {
        let mut buf = [0u8; 256];
        let Some(session) = self.polled_session() else { return };
        let id = session.id;
        match session.read(&mut buf) {
            Ok(0) => {}
            Ok(n) if self.halted => self.keep_baud(id, &buf[..n]),
            Ok(n) => {
                self.keep_baud(id, &buf[..n]);
                self.set_now();
                let effects = self.rt.feed_bytes(&buf[..n]);
                self.apply(effects);
            }
            Err(SessionEnded) => {
                self.session = None;
                self.flush_events();
            }
        }
    }

    /// Apply one turn's [`Effects`] in the canonical order (ADR-0008). The order
    /// lives in core (`Effects::apply`); this actor is the `EffectsSink` that
    /// supplies the four desktop platform primitives.
    fn apply(&mut self, effects: Effects) {
        effects.apply(self);
    }

    /// Send the held component events now, as one `component-events` message,
    /// and drop their flush timer. Nothing held: nothing sent.
    fn flush_events(&mut self) {
        let events = &self.events;
        if !self.ui_events.flush(Instant::now(), |held| events.emit("component-events", held)) {
            return;
        }
        self.ui_batch += 1;
        if let Some(timer) = self.flush_timer.take() {
            self.host_timers.cancel(timer);
        }
    }

    /// [`Self::flush_events`] once the held events' interval is over.
    fn flush_events_if_due(&mut self) {
        if self.ui_events.is_due(Instant::now()) {
            self.flush_events();
        }
    }

    /// Arm the flush timer for the batch now held: after `due_in` it posts
    /// [`ActorMsg::FlushEvents`] to the actor's own queue, which wakes an idle
    /// actor out of its blocking receive. One timer per batch, armed when the
    /// batch gets its first events — an empty batch has none.
    fn arm_flush_timer(&mut self, due_in: Duration) {
        let message = ActorMsg::FlushEvents { batch: self.ui_batch };
        let timer = self.host_timers.arm(Instant::now() + due_in, message);
        if let Some(stale) = self.flush_timer.replace(timer) {
            self.host_timers.cancel(stale);
        }
    }

    /// Emit `event` to the webview in its place among the component events:
    /// the ones held were emitted by the runtime before it, so they leave
    /// first. Every webview event of the actor's other than `component-events`
    /// goes through here, which keeps the order the webview sees the order
    /// the turns produced (ADR-0008) whatever was held at the time.
    fn emit_in_order<S: Serialize + Clone>(&mut self, event: &str, payload: S) {
        self.flush_events();
        self.events.emit(event, payload);
    }
}

/// The desktop platform primitives behind the ADR-0008 [`EffectsSink`] hooks:
/// serial write, host timer arm/cancel, cloud calls, and Tauri `emit` — at
/// once for everything but the component events, which leave batched. The canonical
/// *order* these fire in is owned by `Effects::apply`, not here.
impl<E: HostEvents> EffectsSink for Actor<E> {
    fn write_bytes(&mut self, bytes: &[u8]) {
        if let Some(session) = self.session.as_mut() {
            if session.write(bytes).is_err() {
                self.session = None;
            }
        }
    }

    fn cancel_wakeup(&mut self, id: WakeupId) {
        if let Some(timer) = self.timers.remove(&id) {
            self.host_timers.cancel(timer);
        }
    }

    /// Arm a host timer that posts `ActorMsg::Wake` at the moment the wakeup
    /// is due on the engine clock — the clock [`Self::set_now`] gives the
    /// runtime, counted from `start` — to the fraction of a millisecond. The
    /// time the turn itself took is not added to it, and neither is the
    /// rounding of `delay_ms`.
    fn arm_wakeup(&mut self, wakeup: &Wakeup) {
        let message = ActorMsg::Wake {
            id: wakeup.id,
            epoch: self.epoch,
            node_id: wakeup.node_id.clone(),
            method: wakeup.method.clone(),
        };
        // A due time no clock can hold (never from core) falls back on the delay.
        let deadline = Duration::try_from_secs_f64(wakeup.due_ms / 1000.0)
            .ok()
            .and_then(|since_start| self.start.checked_add(since_start))
            .unwrap_or_else(|| self.now + Duration::from_millis(wakeup.delay_ms));
        self.timers.insert(wakeup.id, self.host_timers.arm(deadline, message));
    }

    /// Perform a cloud node's outbound call (ADR-0009) by delegating to the
    /// [`CloudPerformer`], which holds the broker pool. The ordering (cloud
    /// before UI events) is fixed by `Effects::apply`; this just supplies the
    /// primitive.
    fn perform_cloud(&mut self, request: &CloudRequest) {
        // MIDI is host-peripheral I/O on the actor's own `midir` connections,
        // not an async network call — handled here, not by the `CloudPerformer`.
        if let CloudRequestKind::MidiSend { device_name, bytes } = &request.kind {
            self.midi.send(device_name, bytes);
            return;
        }
        // Audio plays in the webview: the desktop app already *is* a browser, so
        // forwarding the request lets both hosts share one `AudioPerformer`
        // instead of linking an audio backend here. The webview resolves the
        // node's `src` (see `desktop-runtime-host.ts`).
        if matches!(request.kind, CloudRequestKind::AudioPlay { .. } | CloudRequestKind::AudioStop) {
            self.emit_in_order("audio-request", request);
            return;
        }
        // LLM generation runs in the webview too, for the same reason and with
        // more to gain (ADR-0021): one TanStack AI transport serves both hosts,
        // so streaming, tool calls and provider quirks are implemented once
        // instead of twice-and-parity-tested. The webview resolves the provider
        // from its own store and injects the result back through the
        // `llm_result` command (see `ai/llm-performer.ts`).
        //
        // Reaching a laptop-local endpoint from the webview would normally die
        // on CORS; the frontend performs it over `@tauri-apps/plugin-http`,
        // which requests from Rust exactly as this host used to.
        if matches!(request.kind, CloudRequestKind::LlmGenerate { .. }) {
            self.emit_in_order("llm-request", request);
            return;
        }
        self.cloud.perform(request);
    }

    fn dispatch_event(&mut self, event: &ComponentEvent) {
        self.dispatch_events(std::slice::from_ref(event));
    }

    /// The turn's events, for the webview's `component-events` listener: a
    /// `ComponentEvent[]` in emission order. They go through the
    /// [`EventBatch`] — sent now when the last message is a frame interval
    /// old, otherwise held with the turns before them and sent as one message
    /// when the interval is over (or the batch is full). Display only: nothing
    /// the runtime does next depends on when they leave.
    fn dispatch_events(&mut self, events: &[ComponentEvent]) {
        match self.ui_events.offer(events, Instant::now()) {
            Offer::Send => self.events.emit("component-events", events),
            Offer::Held { due_in: Some(due_in) } => self.arm_flush_timer(due_in),
            Offer::Held { due_in: None } => {}
            Offer::Full => self.flush_events(),
        }
    }

    fn report_diagnostic(&mut self, diagnostic: &NodeDiagnostic) {
        self.emit_in_order("node-diagnostic", diagnostic);
    }
}

#[cfg(test)]
#[path = "hardware_smoke.rs"]
mod hardware_smoke;

#[cfg(test)]
mod tests {
    use super::*;
    use microflow_core::flow::FlowUpdate;

    /// A whole flow as the `flow_update` command carries it.
    fn snapshot(flow: FlowUpdate) -> FlowSync {
        FlowSync::Snapshot { version: 0, flow }
    }
    use crate::runtime::services::RecordingMqttBrokers;
    use microflow_core::flow::{FlowEdge, FlowNode, Position};

    fn node(id: &str, instance: &str, data: serde_json::Value) -> FlowNode {
        FlowNode {
            id: id.to_string(),
            node_type: Some(instance.to_string()),
            data,
            position: Position { x: 0.0, y: 0.0 },
        }
    }

    /// A port whose reads replay a script and whose writes succeed or fail.
    struct ScriptedPort {
        reads: std::collections::VecDeque<std::io::Result<Vec<u8>>>,
        write_error: Option<ErrorKind>,
        /// Every successful write, shared so a test can read it after the drop.
        written: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl ScriptedPort {
        fn new(reads: Vec<std::io::Result<Vec<u8>>>, write_error: Option<ErrorKind>) -> Self {
            Self { reads: reads.into(), write_error, written: Arc::default() }
        }
    }

    impl Read for ScriptedPort {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.reads.pop_front() {
                Some(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Some(Err(e)) => Err(e),
                None => Err(ErrorKind::TimedOut.into()),
            }
        }
    }

    impl SerialIo for ScriptedPort {
        /// The next scripted read's size; an error is "cannot tell".
        fn bytes_to_read(&mut self) -> std::io::Result<u32> {
            match self.reads.front() {
                Some(Ok(bytes)) => Ok(u32::try_from(bytes.len()).unwrap()),
                Some(Err(e)) => Err(e.kind().into()),
                None => Ok(0),
            }
        }
        fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
    }

    impl Write for ScriptedPort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(kind) = self.write_error {
                return Err(kind.into());
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session(port: ScriptedPort) -> (BoardSession, std::sync::mpsc::Receiver<SessionId>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (BoardSession::new(7, Box::new(port), tx), rx)
    }

    #[test]
    fn session_read_timeout_is_no_data_not_an_end() {
        let (mut s, ended) =
            session(ScriptedPort::new(vec![Err(ErrorKind::TimedOut.into()), Ok(vec![0xF9, 2, 5])], None));
        let mut buf = [0u8; 8];
        assert_eq!(s.read(&mut buf).unwrap(), 0);
        assert_eq!(s.read(&mut buf).unwrap(), 3);
        assert!(s.write(&[0x90, 0, 0]).is_ok());
        assert!(ended.try_recv().is_err(), "nothing ended");
    }

    #[test]
    fn session_read_error_reports_its_id() {
        let (mut s, ended) = session(ScriptedPort::new(vec![Err(ErrorKind::BrokenPipe.into())], None));
        assert!(s.read(&mut [0u8; 8]).is_err());
        assert_eq!(ended.try_iter().collect::<Vec<_>>(), vec![7]);
    }

    #[test]
    fn session_write_error_reports_its_id() {
        // A write failure mid-session used to clear a shared flag the monitor
        // only noticed if the port was tagged `has_firmata`; now it is a fact
        // the board link receives by session id.
        let (mut s, ended) = session(ScriptedPort::new(vec![], Some(ErrorKind::BrokenPipe)));
        assert!(s.write(&[0x90, 0, 0]).is_err());
        assert_eq!(ended.try_iter().collect::<Vec<_>>(), vec![7]);
    }

    /// The pins JSON both hosts seed from: `[{ pin, supportedModes, analogChannel }]`.
    fn pins_json(count: usize) -> String {
        let pins: Vec<_> = (0..count)
            .map(|pin| serde_json::json!({ "pin": pin, "supportedModes": [0, 1], "analogChannel": -1 }))
            .collect();
        serde_json::Value::Array(pins).to_string()
    }

    #[test]
    fn dropping_a_healthy_session_writes_the_safe_state() {
        // Disconnect, app exit, a replacing connect and an unwinding actor all
        // end a session by dropping it.
        let port = ScriptedPort::new(vec![], None);
        let written = Arc::clone(&port.written);
        let (s, _ended) = session(port);
        drop(s.with_safe_state(safe_state_for(&pins_json(20))));
        let twenty = microflow_core::firmata::PinProfile::new(vec![microflow_core::firmata::PinCaps::default(); 20]);
        assert_eq!(*written.lock().unwrap(), microflow_core::firmata::encode_safe_state(&twenty));
    }

    /// A firmware report as a board sends it at boot, after its protocol version.
    fn boot_announcement() -> Vec<u8> {
        vec![0xF9, 2, 5, 0xF0, 0x79, 2, 7, b'S', 0, b'F', 0, 0xF7]
    }

    #[test]
    fn a_session_at_the_fast_baud_confirms_it_to_a_board_that_booted() {
        use microflow_core::firmata::probe::FAST_BAUD;
        let confirm = microflow_core::firmata::FirmataClient::new().encode_baud_request(FAST_BAUD);
        let port = ScriptedPort::new(vec![], None);
        let written = Arc::clone(&port.written);
        let (s, _ended) = session(port);
        let mut s = s.at_baud(Some(FAST_BAUD));

        s.confirm_baud_if_announced(&[0x90, 0x04, 0x00, 0xE0, 0x10, 0x02]).unwrap();
        assert!(written.lock().unwrap().is_empty(), "reports are not an announcement");

        s.confirm_baud_if_announced(&boot_announcement()).unwrap();
        assert_eq!(*written.lock().unwrap(), confirm);

        // The report's first two bytes in two reads: still one announcement.
        written.lock().unwrap().clear();
        let announcement = boot_announcement();
        s.confirm_baud_if_announced(&announcement[..4]).unwrap();
        assert!(written.lock().unwrap().is_empty());
        s.confirm_baud_if_announced(&announcement[4..]).unwrap();
        assert_eq!(*written.lock().unwrap(), confirm);

        // Another sysex is not one.
        written.lock().unwrap().clear();
        s.confirm_baud_if_announced(&[0xF0, 0x77, 0x24, 0, 0, 0, 1, 0, 0xF7, 0x79]).unwrap();
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn a_session_at_any_other_baud_confirms_nothing_and_sends_no_baud_on_drop() {
        use microflow_core::firmata::probe::FIRST_BAUD;
        for baud in [Some(FIRST_BAUD), Some(115_200), None] {
            let port = ScriptedPort::new(vec![], None);
            let written = Arc::clone(&port.written);
            let (s, _ended) = session(port);
            let mut s = s.at_baud(baud);
            s.confirm_baud_if_announced(&boot_announcement()).unwrap();
            drop(s);
            assert!(written.lock().unwrap().is_empty(), "{baud:?}");
        }
    }

    #[test]
    fn a_session_at_the_fast_baud_sends_its_board_back_after_the_safe_state() {
        use microflow_core::firmata::probe::{FAST_BAUD, FIRST_BAUD};
        let port = ScriptedPort::new(vec![], None);
        let written = Arc::clone(&port.written);
        let (s, _ended) = session(port);
        let safe_state = safe_state_for(&pins_json(20));
        drop(s.with_safe_state(safe_state.clone()).at_baud(Some(FAST_BAUD)));
        let release = microflow_core::firmata::FirmataClient::new().encode_baud_request(FIRST_BAUD);
        assert_eq!(*written.lock().unwrap(), [safe_state, release].concat());
    }

    #[test]
    fn a_session_that_failed_is_not_written_on_drop() {
        let port = ScriptedPort::new(vec![Err(ErrorKind::BrokenPipe.into())], None);
        let written = Arc::clone(&port.written);
        let (s, _ended) = session(port);
        let mut s = s.with_safe_state(safe_state_for(&pins_json(20)));
        assert!(s.read(&mut [0u8; 8]).is_err());
        drop(s);
        assert!(written.lock().unwrap().is_empty(), "a lost link cannot carry the reset");
    }

    /// The safe state, applied by a simulated board, leaves every output low —
    /// what the desktop now sends where it used to send nothing.
    #[test]
    fn the_desktop_safe_state_lowers_a_flow_driven_output_on_the_sim_board() {
        use microflow_core::firmata::sim::{BoardLayout, SimBoard};
        use microflow_core::firmata::{FirmataClient, MODE_OUTPUT};
        let mut board = SimBoard::new(BoardLayout::uno());
        let mut codec = FirmataClient::new();
        board.receive(&codec.encode_set_pin_mode(13, MODE_OUTPUT));
        board.receive(&codec.encode_digital_write(13, true));
        assert!(board.pin(13).is_high());
        board.receive(&safe_state_for(&pins_json(20)));
        assert!(!board.pin(13).is_high());
    }

    #[test]
    fn registered_figma_node_emits_cloud_request_on_dispatch() {
        // End-to-end of the registration + sans-IO seam: core auto-registers the
        // cloud nodes → update_flow builds the node from JSON → dispatch returns
        // the `CloudRequest` in the turn's `Effects` (no broker, no Tokio).
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate {
            nodes: vec![node(
                "fig",
                "Figma",
                serde_json::json!({
                    "brokerId": "broker-1",
                    "uniqueId": "uid-1",
                    "variableId": "VariableID:1:2",
                    "resolvedType": "BOOLEAN",
                }),
            )],
            edges: vec![],
        });

        let effects = rt.dispatch("fig", "true", ComponentValue::Bool(true));
        assert_eq!(effects.cloud_requests.len(), 1);
        match effects.cloud_requests.into_iter().next().unwrap().kind {
            CloudRequestKind::MqttPublish { topic, payload, .. } => {
                assert_eq!(topic, "microflow/uid-1/app/variable/1-2/set");
                assert_eq!(payload, b"true");
            }
            other @ (CloudRequestKind::LlmGenerate { .. }
            | CloudRequestKind::MidiSend { .. }
            | CloudRequestKind::AudioPlay { .. }
            | CloudRequestKind::AudioStop) => {
                panic!("expected MqttPublish, got {other:?}")
            }
        }
    }

    #[test]
    fn registers_mqtt_and_llm_without_error() {
        // Smoke: both build from JSON via core's auto-registration (no ComponentNotFound).
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate {
            nodes: vec![
                node(
                    "m",
                    "Mqtt",
                    serde_json::json!({ "direction": "publish", "brokerId": "b", "topic": "t" }),
                ),
                node(
                    "l",
                    "Llm",
                    serde_json::json!({ "providerId": "p", "model": "m", "prompt": "hi" }),
                ),
            ],
            edges: Vec::<FlowEdge>::new(),
        });
    }

    // --- Supervision: a panicking turn respawns the runtime -----------------

    use microflow_core::runtime::{Component, ComponentBase, RuntimeContext, RuntimeError};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Mutex;

    /// The actor's webview events, recorded as JSON.
    #[derive(Clone, Default)]
    struct RecordingEvents(Rc<RefCell<Vec<(String, serde_json::Value)>>>);

    impl HostEvents for RecordingEvents {
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
            self.0.borrow_mut().push((event.to_string(), serde_json::to_value(payload).unwrap()));
        }
    }

    impl RecordingEvents {
        fn named(&self, name: &str) -> Vec<serde_json::Value> {
            self.0.borrow().iter().filter(|(e, _)| e == name).map(|(_, p)| p.clone()).collect()
        }

        fn crashes(&self) -> Vec<serde_json::Value> {
            self.named("runtime-crashed")
        }

        /// Every component event sent so far, in order, whatever message
        /// carried it.
        fn component_events(&self) -> Vec<serde_json::Value> {
            self.named("component-events").iter().flat_map(|batch| batch.as_array().unwrap().clone()).collect()
        }

        /// How many of the component events sent so far came from `source`.
        fn events_from(&self, source: &str) -> usize {
            self.component_events().iter().filter(|event| event["source"] == source).count()
        }
    }

    /// A port that never has input and records every byte written to it.
    struct RecordingPort(Arc<Mutex<Vec<u8>>>);

    impl Read for RecordingPort {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(ErrorKind::TimedOut.into())
        }
    }

    impl SerialIo for RecordingPort {
        fn bytes_to_read(&mut self) -> std::io::Result<u32> {
            Ok(0)
        }
        fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
    }

    impl Write for RecordingPort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A node that panics: in dispatch on `boom`, on a `_boom` wakeup (core
    /// strips the `_`), on start when `data.panicOnStart`, and on the first
    /// start of any `data.panicOnce` node (a shared fuse). Counts its starts —
    /// one per flow apply.
    struct Panicker {
        base: ComponentBase,
        panic_on_start: bool,
        panic_once: bool,
        fuse: Rc<Cell<bool>>,
        starts: Rc<Cell<u32>>,
    }

    impl Component for Panicker {
        fn base(&self) -> &ComponentBase {
            &self.base
        }
        fn base_mut(&mut self) -> &mut ComponentBase {
            &mut self.base
        }
        fn component_type(&self) -> &'static str {
            "Panicker"
        }
        fn dispatch(&mut self, method: &str, _a: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            assert!(method != "boom", "node panicked in dispatch");
            Ok(())
        }
        fn dispatch_internal(&mut self, method: &str, _v: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            assert!(method != "boom", "node panicked in a wakeup");
            Ok(())
        }
        fn on_start(&mut self, _ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
            self.starts.set(self.starts.get() + 1);
            assert!(!self.panic_on_start, "node panicked on start");
            let first = self.panic_once && !self.fuse.replace(true);
            assert!(!first, "node panicked on its first start");
            Ok(())
        }
    }

    struct Rig {
        actor: Actor<RecordingEvents>,
        events: RecordingEvents,
        written: Arc<Mutex<Vec<u8>>>,
        starts: Rc<Cell<u32>>,
        /// The actor's real `CloudPerformer`, on a recording broker pool with
        /// broker `b` connected.
        cloud: Arc<CloudPerformer>,
        brokers: Arc<RecordingMqttBrokers>,
        /// Never running on its own: [`Rig::subscriptions`] drives it.
        tokio: tokio::runtime::Runtime,
        /// The actor's own channel: what its timers and a session's reader
        /// thread post to it. A test takes a message and steps it.
        inbox: UnboundedReceiver<ActorMsg>,
        /// The sessions that reported their own end.
        ended: std::sync::mpsc::Receiver<SessionId>,
    }

    impl Rig {
        /// An actor whose runtimes know `Panicker`, connected as session 7 to a
        /// 20-pin board whose pins 14–19 are analog (A0 = pin 14).
        fn connected() -> Self {
            Self::connected_to(Arc::new(Mutex::new(Vec::new())))
        }

        /// As [`Rig::connected`], with the port writing into `written`.
        fn connected_to(written: Arc<Mutex<Vec<u8>>>) -> Self {
            supervisor::install_panic_hook();
            let tokio = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let starts = Rc::new(Cell::new(0));
            let factory_starts = Rc::clone(&starts);
            let fuse = Rc::new(Cell::new(false));
            let make_runtime: RuntimeFactory = Box::new(move || {
                let mut rt = FlowRuntime::new();
                let starts = Rc::clone(&factory_starts);
                let fuse = Rc::clone(&fuse);
                rt.register_test_factory(
                    "Panicker",
                    Box::new(move |id, data| {
                        let flag = |key: &str| data.get(key).and_then(serde_json::Value::as_bool).unwrap_or(false);
                        Ok(Box::new(Panicker {
                            base: ComponentBase::new(id, ComponentValue::default()),
                            panic_on_start: flag("panicOnStart"),
                            panic_once: flag("panicOnce"),
                            fuse: Rc::clone(&fuse),
                            starts: Rc::clone(&starts),
                        }))
                    }),
                );
                rt
            });
            let events = RecordingEvents::default();
            let (self_tx, inbox) = tokio::sync::mpsc::unbounded_channel();
            let (ended_tx, ended) = std::sync::mpsc::channel();
            let (cloud, brokers) = CloudPerformer::on_recording_pool(self_tx.clone(), tokio.handle().clone());
            let mut actor = Actor::new(
                events.clone(),
                Arc::clone(&cloud),
                self_tx,
                ended_tx,
                make_runtime,
            );
            actor.connect(Box::new(RecordingPort(Arc::clone(&written))), analog_pins_json(), 7);
            Self { actor, events, written, starts, cloud, brokers, tokio, inbox, ended }
        }

        fn flow(&mut self, panic_on_start: bool) -> Result<FlowReply, oneshot::error::TryRecvError> {
            let p = node("p", "Panicker", serde_json::json!({ "panicOnStart": panic_on_start }));
            self.send_flow(vec![p, sensor_a0()])
        }

        fn send_flow(&mut self, nodes: Vec<FlowNode>) -> Result<FlowReply, oneshot::error::TryRecvError> {
            let (reply, mut rx) = oneshot::channel();
            assert!(self.actor.step(ActorMsg::FlowUpdate { sync: snapshot(FlowUpdate { nodes, edges: vec![] }), reply }));
            rx.try_recv().map(|reply| reply.map(|_reconciled| ()))
        }

        /// The topics broker `b` holds for the flow, once the performer has
        /// applied everything the actor handed it.
        fn subscriptions(&self) -> Vec<String> {
            self.tokio.block_on(self.cloud.settled());
            self.brokers.subscriptions("b")
        }

        fn status(&mut self) -> RuntimeStatus {
            let (reply, mut rx) = oneshot::channel();
            assert!(self.actor.step(ActorMsg::Status { reply }));
            rx.try_recv().unwrap()
        }

        fn call(&mut self, method: &str) {
            let msg = ActorMsg::Call { id: "p".into(), method: method.into(), value: ComponentValue::default() };
            assert!(self.actor.step(msg), "a panic never stops the actor");
        }

        fn take_written(&self) -> Vec<u8> {
            std::mem::take(&mut *self.written.lock().unwrap())
        }
    }

    /// A flow update's reply, without the reconcile it carries.
    type FlowReply = Result<(), String>;

    fn sensor_a0() -> FlowNode {
        node(
            "pot",
            "Sensor",
            serde_json::json!({ "instance": "Sensor", "pin": "A0", "type": "analog", "threshold": 1 }),
        )
    }

    /// 20 pins; 14–19 are analog channels 0–5.
    fn analog_pins_json() -> String {
        let pins: Vec<serde_json::Value> = (0..20)
            .map(|p| {
                let channel = if p >= 14 { p - 14 } else { -1 };
                serde_json::json!({ "pin": p, "supportedModes": [], "analogChannel": channel })
            })
            .collect();
        serde_json::to_string(&pins).unwrap()
    }

    /// `REPORT_ANALOG` on channel 0: only a runtime whose pin table says pin 14
    /// is analog sends it for the Sensor on A0.
    const REPORT_A0: [u8; 2] = [0xC0, 1];

    /// The component events one analog report makes the Sensor on A0 emit.
    const EVENTS_PER_REPORT: usize = 1;

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn report_a0_needs_the_seeded_pin_table() {
        // The control for the re-seed assertions below: an unseeded runtime
        // does not enable analog reporting for A0.
        let mut rt = FlowRuntime::new();
        let effects = rt.update_flow(FlowUpdate { nodes: vec![sensor_a0()], edges: vec![] });
        assert!(!contains(&effects.outbound_bytes, &REPORT_A0), "{:02X?}", effects.outbound_bytes);
    }

    #[test]
    fn a_panicking_turn_respawns_a_seeded_runtime_and_reapplies_the_flow() {
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");
        assert_eq!(rig.starts.get(), 1);
        assert!(contains(&rig.take_written(), &REPORT_A0), "the connect seeded the pins");
        let epoch = rig.actor.epoch;

        rig.call("boom");

        // Reported, once, without the panic message.
        let crashes = rig.events.crashes();
        assert_eq!(crashes.len(), 1);
        let crash = &crashes[0];
        assert_eq!(crash["op"], "dispatch");
        assert_eq!(crash["recovered"], true);
        assert_eq!(crash["crashes"], 1);
        assert_eq!(crash["fingerprint"].as_str().unwrap().len(), 8);
        assert!(crash["location"].as_str().unwrap().starts_with("src-tauri/src/runtime/host.rs:"), "{crash}");
        assert!(!crash.to_string().contains("panicked in dispatch"), "the message stays local: {crash}");

        // A fresh runtime, seeded from the live session, running the flow again.
        assert!(!rig.actor.halted);
        assert!(rig.actor.epoch > epoch, "the runtime was rebuilt");
        assert_eq!(rig.starts.get(), 2, "the flow was re-applied");
        assert!(rig.actor.session.is_some(), "the board session survives");
        let written = rig.take_written();
        let safe = safe_state_for(&analog_pins_json());
        assert!(written.starts_with(&safe), "the safe state goes out first: {written:02X?}");
        assert!(contains(&written[safe.len()..], &REPORT_A0), "then the re-seeded pins are re-inited");

        // And it keeps working.
        rig.call("fine");
        assert_eq!(rig.events.crashes().len(), 1);
    }

    #[test]
    fn a_crash_loop_halts_until_restart() {
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");

        rig.call("boom");
        rig.call("boom");
        assert!(!rig.actor.halted, "two panics in the window still respawn");
        rig.call("boom");

        let recovered: Vec<_> = rig.events.crashes().iter().map(|c| c["recovered"].clone()).collect();
        assert_eq!(recovered, vec![true, true, false]);
        assert!(rig.actor.halted, "the third panic in the window halts");
        let starts = rig.starts.get();
        assert_eq!(starts, 3, "halting does not re-apply the flow");
        let written = rig.take_written();
        let safe = safe_state_for(&analog_pins_json());
        assert!(written.ends_with(&safe), "a halt leaves the board in its safe state: {written:02X?}");

        // Observable: a reloaded webview asks, and learns which crash halted it.
        let status = rig.status();
        assert!(status.halted);
        let crash = status.crash.expect("the halting crash");
        assert!(!crash.recovered);
        assert_eq!(crash.crashes, 3);

        // Halted: flow turns are dropped, and a flow update is kept for the
        // restart but answered as what it is — not running.
        rig.call("boom");
        assert_eq!(rig.events.crashes().len(), 3, "nothing ran, nothing panicked");
        assert_eq!(rig.flow(false), Ok(Err(HALTED.to_string())), "a halted actor does not ack a flow");
        assert_eq!(rig.starts.get(), starts);
        assert!(rig.take_written().is_empty(), "a halted runtime drives nothing");

        // The user restarts: fresh runtime, seeded, flow re-applied.
        assert!(rig.actor.step(ActorMsg::Restart));
        assert!(!rig.actor.halted);
        assert_eq!(rig.status(), RuntimeStatus { halted: false, crash: None });
        assert_eq!(rig.starts.get(), starts + 1);
        assert!(contains(&rig.take_written(), &REPORT_A0));
        rig.call("boom");
        assert_eq!(rig.events.crashes().last().unwrap()["recovered"], true, "the restart reset the guard");
    }

    #[test]
    fn a_respawned_runtime_takes_the_next_delta_and_a_stale_one_asks_for_the_flow() {
        use microflow_core::flow_sync::{FlowDelta, RESYNC_PREFIX};
        let mut rig = Rig::connected();
        let led = |pin: u32| node("led", "Led", serde_json::json!({ "instance": "Led", "pin": pin }));
        let send = |rig: &mut Rig, sync: FlowSync| {
            let (reply, mut rx) = oneshot::channel();
            assert!(rig.actor.step(ActorMsg::FlowUpdate { sync, reply }));
            rx.try_recv().expect("answered at once").map(|_reconciled| ())
        };
        let flow = FlowUpdate { nodes: vec![node("p", "Panicker", serde_json::json!({})), led(13)], edges: vec![] };
        assert_eq!(send(&mut rig, FlowSync::Snapshot { version: 4, flow }), Ok(()));

        // The panic rebuilds the runtime from the actor's copy, at version 4.
        rig.call("boom");
        assert_eq!(rig.actor.rt.flow().version(), Some(4));

        let delta = |base: u64, pin: u32| FlowSync::Delta(FlowDelta { base, version: base + 1, nodes: vec![led(pin)], ..FlowDelta::default() });
        let refused = send(&mut rig, delta(3, 12)).expect_err("a delta on version 3");
        assert!(refused.starts_with(RESYNC_PREFIX), "{refused}");
        assert_eq!(rig.actor.rt.flow().node("led").unwrap().data["pin"], 13, "a refused delta changes nothing");

        assert_eq!(send(&mut rig, delta(4, 12)), Ok(()));
        assert_eq!(rig.actor.rt.flow().version(), Some(5));
        assert_eq!(rig.actor.rt.flow().node("led").unwrap().data["pin"], 12);
    }

    #[test]
    fn a_panic_lowers_what_the_flow_drove_on_the_sim_board() {
        use microflow_core::firmata::sim::{BoardLayout, SimBoard};
        let mut rig = Rig::connected();
        let (reply, _rx) = oneshot::channel();
        let flow = FlowUpdate {
            nodes: vec![
                node("p", "Panicker", serde_json::json!({})),
                node("led", "Led", serde_json::json!({ "instance": "Led", "pin": 13 })),
            ],
            edges: vec![],
        };
        assert!(rig.actor.step(ActorMsg::FlowUpdate { sync: snapshot(flow), reply }));
        rig.actor.step(ActorMsg::Call { id: "led".into(), method: "true".into(), value: ComponentValue::Bool(true) });

        let mut board = SimBoard::new(BoardLayout::uno());
        board.receive(&rig.take_written());
        assert!(board.pin(13).is_high(), "the flow drove the LED");

        rig.call("boom");
        // The safe state goes out before anything the respawned runtime writes,
        // and on its own it lowers the LED. (The re-applied flow's init writes
        // the LED pin LOW too, so the whole stream would not prove this.)
        let written = rig.take_written();
        let safe = safe_state_for(&analog_pins_json());
        assert!(written.starts_with(&safe), "the safe state goes out first: {written:02X?}");
        board.receive(&safe);
        assert!(!board.pin(13).is_high(), "the safe state left the LED off");
        board.receive(&written[safe.len()..]);
        assert!(!board.pin(13).is_high(), "and the respawned flow does not drive it again");
    }

    #[test]
    fn app_exit_waits_for_the_actor_to_leave_the_board_safe() {
        // The exit handler sends `Shutdown`, then waits on `ActorStopped`:
        // by the time the wait returns, the session has dropped and written the
        // safe state — so an LED the flow left on is off on the sim board.
        use microflow_core::firmata::sim::{BoardLayout, SimBoard};
        let written = Arc::new(Mutex::new(Vec::new()));
        let port = Arc::clone(&written);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let stopped = spawn_actor(rx, move || {
            let mut rig = Rig::connected_to(port);
            let (reply, _rx) = oneshot::channel();
            let flow = FlowUpdate {
                nodes: vec![node("led", "Led", serde_json::json!({ "instance": "Led", "pin": 13 }))],
                edges: vec![],
            };
            rig.actor.step(ActorMsg::FlowUpdate { sync: snapshot(flow), reply });
            rig.actor.step(ActorMsg::Call { id: "led".into(), method: "true".into(), value: ComponentValue::Bool(true) });
            rig.actor
        });

        tx.send(ActorMsg::Shutdown).unwrap();
        assert!(stopped.wait(SHUTDOWN_GRACE), "the actor stopped within the grace period");

        let written = written.lock().unwrap().clone();
        assert!(written.ends_with(&safe_state_for(&analog_pins_json())), "{written:02X?}");
        let mut board = SimBoard::new(BoardLayout::uno());
        board.receive(&written);
        assert!(!board.pin(13).is_high(), "the LED the flow drove is off after exit");
    }

    #[test]
    fn a_respawn_reconciles_subscriptions_the_panicked_update_never_reached() {
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");
        assert_eq!(rig.subscriptions(), Vec::<String>::new(), "no subscriber yet");

        // The update adds an MQTT subscriber and panics part-way: the runtime
        // it was building is thrown away before its wirings reach the
        // `CloudPerformer`.
        let nodes = vec![
            node("p", "Panicker", serde_json::json!({ "panicOnce": true })),
            node("m", "Mqtt", serde_json::json!({ "direction": "subscribe", "brokerId": "b", "topic": "t" })),
        ];
        assert!(rig.send_flow(nodes).is_err(), "the panicked update dropped its reply");

        // The respawn built the whole flow fine, and its subscriber is
        // subscribed on the broker.
        assert_eq!(rig.events.crashes().len(), 1);
        assert!(!rig.actor.halted);
        assert_eq!(rig.subscriptions(), vec!["t".to_string()]);
    }

    #[test]
    fn a_halt_lets_go_of_the_flows_subscriptions_and_says_studio_left() {
        // Nothing runs the flow while the actor is halted: whoever waits on
        // its topics — the design-tool plugins, told Studio is there — is told
        // it is not, without asking the runtime that panicked for anything.
        let mut rig = Rig::connected();
        let design = node("fig", "Figma", serde_json::json!({ "brokerId": "b", "uniqueId": "uid_1" }));
        rig.send_flow(vec![node("p", "Panicker", serde_json::json!({})), design]).expect("replied").expect("applied");
        assert!(!rig.subscriptions().is_empty(), "the design node's topics are subscribed");
        let status = |rig: &Rig| {
            let published = rig.brokers.published();
            let last = published.iter().rev().find(|publish| publish.topic == "microflow/uid_1/app/status");
            last.map(|publish| String::from_utf8_lossy(&publish.payload).to_string())
        };
        assert_eq!(status(&rig).as_deref(), Some("connected"));

        // A respawn runs the flow again: Studio never left.
        rig.call("boom");
        rig.subscriptions();
        assert_eq!(status(&rig).as_deref(), Some("connected"));
        assert!(!rig.brokers.published().iter().any(|publish| publish.payload == b"disconnected"));

        rig.call("boom");
        rig.call("boom");
        assert!(rig.actor.halted);
        assert_eq!(rig.subscriptions(), Vec::<String>::new(), "a halted runtime holds no topic");
        assert_eq!(status(&rig).as_deref(), Some("disconnected"));

        // The restart runs the flow again, and Studio is back.
        assert!(rig.actor.step(ActorMsg::Restart));
        assert_ne!(rig.subscriptions(), [] as [String; 0], "the restarted flow subscribes again");
        assert_eq!(status(&rig).as_deref(), Some("connected"));
    }

    #[test]
    fn a_flow_update_resolves_with_its_subscriptions_in_place() {
        // The whole path `flow_update` takes: the command's `apply_flow`, the
        // actor on its own thread, the `CloudPerformer`'s task on the Tokio
        // runtime — and a recording broker pool at the end of it, where every
        // subscribe takes a round trip.
        let tokio = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_time().build().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (cloud, brokers) = CloudPerformer::on_recording_pool(tx.clone(), tokio.handle().clone());
        let self_tx = tx.clone();
        let stopped = spawn_actor(rx, move || {
            let (ended_tx, _ended_rx) = std::sync::mpsc::channel();
            Actor::new(RecordingEvents::default(), cloud, self_tx, ended_tx, Box::new(FlowRuntime::new))
        });

        let subscriber =
            node("m", "Mqtt", serde_json::json!({ "direction": "subscribe", "brokerId": "b", "topic": "t" }));
        let flow = FlowUpdate { nodes: vec![subscriber], edges: vec![] };

        // The broker sits on the subscribe. The actor has applied the flow
        // and replied by the time the subscribe is on the wire — and the
        // update is still not through, however long it is given.
        brokers.hold_subscribes();
        let actor = tx.clone();
        let mut update =
            tokio.spawn(async move { crate::runtime::commands::apply_flow(&actor, flow).await });
        let resolved_early = tokio.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while brokers.subscribes_held() == 0 {
                assert!(tokio::time::Instant::now() < deadline, "the subscribe never reached the broker");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::timeout(Duration::from_millis(200), &mut update).await.is_ok()
        });
        assert!(!resolved_early, "the update resolved while its subscribe was still on the wire");

        // Released, it resolves — with the subscription in place, nothing
        // more to wait for.
        brokers.release_subscribes();
        tokio.block_on(update).expect("the update ran").expect("the flow applied");
        assert_eq!(brokers.subscriptions("b"), vec!["t".to_string()]);

        tx.send(ActorMsg::Shutdown).unwrap();
        assert!(stopped.wait(SHUTDOWN_GRACE), "the actor stopped within the grace period");
    }

    #[test]
    fn a_flow_that_panics_on_apply_halts_instead_of_looping() {
        // The respawn re-applies the very flow that panicked: each re-apply is
        // one more crash, so the guard ends it rather than spinning forever.
        let mut rig = Rig::connected();
        assert!(rig.flow(true).is_err(), "the panicked turn dropped its reply");

        let crashes = rig.events.crashes();
        let ops: Vec<&str> = crashes.iter().map(|c| c["op"].as_str().unwrap()).collect();
        assert_eq!(ops, vec!["flowUpdate", "respawn", "respawn"]);
        assert_eq!(crashes.last().unwrap()["recovered"], false);
        assert!(rig.actor.halted);
    }

    #[test]
    fn a_timer_from_a_thrown_away_runtime_does_not_wake_the_new_one() {
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");
        let wake = |epoch| ActorMsg::Wake { id: 1, epoch, node_id: "p".into(), method: "_boom".into() };

        rig.actor.step(wake(rig.actor.epoch - 1));
        assert!(rig.events.crashes().is_empty(), "a stale wakeup is dropped");

        rig.actor.step(wake(rig.actor.epoch));
        assert_eq!(rig.events.crashes().len(), 1, "a current one is delivered");
    }

    // --- The serial read between queued messages ----------------------------

    use std::sync::atomic::AtomicUsize;

    /// A silent port as the OS presents one: it holds no bytes, and a read
    /// waits out the port timeout before saying so. Counts its reads.
    struct SilentPort(Arc<AtomicUsize>);

    impl Read for SilentPort {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(READ_TIMEOUT_MS));
            Err(ErrorKind::TimedOut.into())
        }
    }

    impl SerialIo for SilentPort {
        fn bytes_to_read(&mut self) -> std::io::Result<u32> {
            Ok(0)
        }
        fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
    }

    impl Write for SilentPort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A board that keeps talking: `0` holds how many analog reports for A0 it
    /// still has to send, each a read of its own with a different value.
    struct ChattyPort(Arc<AtomicUsize>);

    impl Read for ChattyPort {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let left = self.0.load(Ordering::SeqCst);
            if left == 0 {
                return Err(ErrorKind::TimedOut.into());
            }
            self.0.store(left - 1, Ordering::SeqCst);
            // ANALOG_MESSAGE on channel 0, a 14-bit value in two 7-bit bytes.
            let value = u8::try_from(left).unwrap() * 4;
            buf[..3].copy_from_slice(&[0xE0, value & 0x7F, value >> 7]);
            Ok(3)
        }
    }

    impl SerialIo for ChattyPort {
        fn bytes_to_read(&mut self) -> std::io::Result<u32> {
            Ok(if self.0.load(Ordering::SeqCst) == 0 { 0 } else { 3 })
        }
        fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
    }

    impl Write for ChattyPort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `count` wakeups for the rig's current runtime, then `Shutdown`, queued
    /// before the actor runs: the actor never goes idle, so every serial read
    /// it makes is one made between two queued messages.
    fn queued_wakes(rig: &Rig, count: u64) -> UnboundedReceiver<ActorMsg> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for id in 0..count {
            let wake = ActorMsg::Wake { id, epoch: rig.actor.epoch, node_id: "p".into(), method: "_fine".into() };
            tx.send(wake).unwrap();
        }
        tx.send(ActorMsg::Shutdown).unwrap();
        rx
    }

    #[test]
    fn queued_wakes_do_not_wait_on_a_silent_port() {
        // Each read of a silent port costs `READ_TIMEOUT_MS`. Made after every
        // message, that wait sat behind every queued wakeup: 50 of them took
        // half a second, and a 60fps timer could not keep its period.
        const WAKES: u64 = 50;
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");
        let reads = Arc::new(AtomicUsize::new(0));
        rig.actor.connect(Box::new(SilentPort(Arc::clone(&reads))), analog_pins_json(), 8);
        let rx = queued_wakes(&rig, WAKES);

        let started = Instant::now();
        rig.actor.run(rx);
        let elapsed = started.elapsed();

        assert_eq!(reads.load(Ordering::SeqCst), 0, "a port with no bytes is not read between messages");
        // Well under one read timeout per wakeup; the old loop took all of them.
        let budget = Duration::from_millis(WAKES * READ_TIMEOUT_MS / 5);
        assert!(elapsed < budget, "{WAKES} queued wakeups took {elapsed:?} (budget {budget:?})");
    }

    #[test]
    fn inbound_bytes_are_read_under_a_continuous_stream_of_wakes() {
        // The starvation guard (see `Actor::run`): with the queue never empty,
        // the board's bytes are still read — one read after each message —
        // and reach the flow. The actor shuts down without ever going idle.
        const REPORTS: usize = 20;
        let mut rig = Rig::connected();
        rig.flow(false).expect("replied").expect("the flow applied");
        let left = Arc::new(AtomicUsize::new(REPORTS));
        rig.actor.connect(Box::new(ChattyPort(Arc::clone(&left))), analog_pins_json(), 8);
        let before = rig.events.events_from("pot");
        let events = rig.events.clone();
        let rx = queued_wakes(&rig, REPORTS as u64);

        rig.actor.run(rx);

        assert_eq!(left.load(Ordering::SeqCst), 0, "every report was read while wakeups were still queued");
        let from_sensor = events.events_from("pot") - before;
        assert_eq!(from_sensor, REPORTS * EVENTS_PER_REPORT, "each report was a turn of the flow, and reached the webview");
    }

    #[test]
    fn a_port_that_cannot_count_its_bytes_is_read_so_its_end_is_noticed() {
        // An unplugged board fails the byte count before it fails a read; the
        // read is what reports the session's end, so the count failing must
        // not skip it.
        let (mut s, ended) = session(ScriptedPort::new(vec![Err(ErrorKind::BrokenPipe.into())], None));
        assert!(s.has_pending_input());
        assert!(s.read(&mut [0u8; 8]).is_err());
        assert_eq!(ended.try_iter().collect::<Vec<_>>(), vec![7]);

        let (mut silent, _ended) = session(ScriptedPort::new(vec![], None));
        assert!(!silent.has_pending_input(), "no bytes, nothing to read");
    }

    // --- A session read on its own thread ------------------------------------

    /// What a test hands a [`PipePort`]'s reader: bytes the board sent, or the
    /// error its next read ends in.
    type Inbound = std::sync::mpsc::Sender<std::io::Result<Vec<u8>>>;

    /// A port with a second handle to give, as a real serial port has: the
    /// reader thread's reads come from a pipe the test feeds. The actor's own
    /// handle counts the reads made on it — there should be none.
    struct PipePort {
        reader: Option<PipeReader>,
        actor_reads: Arc<AtomicUsize>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    /// The reader thread's handle. Says when it is dropped, which is when the
    /// thread has stopped.
    struct PipeReader {
        inbound: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
        dropped: Arc<AtomicBool>,
    }

    /// What a test keeps of a [`PipePort`] it handed to the actor.
    struct Pipe {
        inbound: Inbound,
        actor_reads: Arc<AtomicUsize>,
        written: Arc<Mutex<Vec<u8>>>,
        reader_dropped: Arc<AtomicBool>,
    }

    impl PipePort {
        fn new() -> (Self, Pipe) {
            let (inbound, rx) = std::sync::mpsc::channel();
            let pipe = Pipe {
                inbound,
                actor_reads: Arc::default(),
                written: Arc::default(),
                reader_dropped: Arc::default(),
            };
            let port = Self {
                reader: Some(PipeReader { inbound: rx, dropped: Arc::clone(&pipe.reader_dropped) }),
                actor_reads: Arc::clone(&pipe.actor_reads),
                written: Arc::clone(&pipe.written),
            };
            (port, pipe)
        }
    }

    impl Pipe {
        fn reader_stopped(&self) -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.reader_dropped.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.reader_dropped.load(Ordering::SeqCst)
        }
    }

    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::sync::mpsc::RecvTimeoutError;
            match self.inbound.recv_timeout(Duration::from_millis(READ_TIMEOUT_MS)) {
                Ok(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Ok(Err(e)) => Err(e),
                Err(RecvTimeoutError::Timeout) => Err(ErrorKind::TimedOut.into()),
                // The test let go of its end: a board that stays silent.
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(READ_TIMEOUT_MS));
                    Err(ErrorKind::TimedOut.into())
                }
            }
        }
    }

    impl Drop for PipeReader {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Read for PipePort {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            self.actor_reads.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(READ_TIMEOUT_MS));
            Err(ErrorKind::TimedOut.into())
        }
    }

    impl SerialIo for PipePort {
        fn bytes_to_read(&mut self) -> std::io::Result<u32> {
            self.actor_reads.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
        fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
            self.reader.take().map(|reader| Box::new(reader) as Box<dyn Read + Send>)
        }
    }

    impl Write for PipePort {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An analog report for A0 carrying `value` (under 128).
    fn a0_report(value: u8) -> Vec<u8> {
        vec![0xE0, value & 0x7F, 0]
    }

    impl Rig {
        /// The rig with its flow applied, on a board read by its own thread
        /// (session 8).
        fn streaming() -> (Self, Pipe) {
            let mut rig = Self::connected();
            rig.flow(false).expect("replied").expect("the flow applied");
            let (port, pipe) = PipePort::new();
            rig.actor.connect(Box::new(port), analog_pins_json(), 8);
            assert!(rig.actor.session.as_ref().is_some_and(BoardSession::has_reader));
            (rig, pipe)
        }

        /// The next message posted to the actor's own channel.
        fn next_message(&mut self) -> ActorMsg {
            self.inbox.blocking_recv().expect("the actor's channel is open")
        }

        /// How many events of the Sensor's reached the webview, once whatever
        /// the actor holds for it is sent.
        fn sensor_events(&mut self) -> usize {
            self.actor.flush_events();
            self.events.events_from("pot")
        }
    }

    #[test]
    fn a_sessions_reader_posts_the_boards_bytes_and_the_actor_feeds_them() {
        let (mut rig, pipe) = Rig::streaming();
        let before = rig.sensor_events();

        pipe.inbound.send(Ok(a0_report(40))).unwrap();
        let message = rig.next_message();
        assert!(
            matches!(&message, ActorMsg::Bytes { session: 8, bytes } if *bytes == a0_report(40)),
            "the reader posts what it read, as its session's"
        );
        assert_eq!(message.op(), "feedBytes");
        assert!(rig.actor.step(message));

        assert_eq!(rig.sensor_events(), before + EVENTS_PER_REPORT, "the bytes were a turn of the flow");
        assert_eq!(pipe.actor_reads.load(Ordering::SeqCst), 0, "the actor does not read a port its session reads");
    }

    #[test]
    fn bytes_of_a_session_that_is_gone_are_dropped() {
        let (mut rig, _pipe) = Rig::streaming();
        let before = rig.sensor_events();
        assert!(rig.actor.step(ActorMsg::Bytes { session: 7, bytes: a0_report(40) }));
        assert_eq!(rig.sensor_events(), before, "session 7 was replaced by session 8");
    }

    #[test]
    fn a_readers_io_failure_ends_the_session_and_reports_its_id() {
        let (mut rig, pipe) = Rig::streaming();
        pipe.written.lock().unwrap().clear();

        pipe.inbound.send(Err(ErrorKind::BrokenPipe.into())).unwrap();
        let message = rig.next_message();
        assert!(matches!(&message, ActorMsg::ReadFailed { session: 8, .. }));
        assert!(rig.actor.step(message));

        assert!(rig.actor.session.is_none(), "the session is dropped");
        assert_eq!(rig.ended.try_iter().collect::<Vec<_>>(), vec![8], "and reported once, by id");
        assert!(pipe.written.lock().unwrap().is_empty(), "a lost link cannot carry the safe state");
        assert!(pipe.reader_stopped(), "the reader stopped on the failure");
    }

    #[test]
    fn a_read_failure_of_a_session_that_is_gone_ends_nothing() {
        let (mut rig, _pipe) = Rig::streaming();
        assert!(rig.actor.step(ActorMsg::ReadFailed { session: 7, error: ErrorKind::BrokenPipe.into() }));
        assert!(rig.actor.session.is_some());
        assert!(rig.ended.try_iter().next().is_none());
    }

    #[test]
    fn a_disconnect_stops_the_reader_and_leaves_the_board_safe() {
        let (mut rig, pipe) = Rig::streaming();
        pipe.written.lock().unwrap().clear();

        assert!(rig.actor.step(ActorMsg::Disconnect));

        assert!(pipe.reader_dropped.load(Ordering::SeqCst), "the port is released by the time the session is gone");
        assert_eq!(*pipe.written.lock().unwrap(), safe_state_for(&analog_pins_json()));
        assert!(rig.ended.try_iter().next().is_none(), "a deliberate disconnect is not a failure");
        // Whatever the reader read on its way out belongs to no session.
        pipe.inbound.send(Ok(a0_report(40))).ok();
        assert!(rig.inbox.try_recv().is_err(), "a stopped reader posts nothing");
    }

    #[test]
    fn a_replaced_sessions_reader_stops() {
        let (mut rig, first) = Rig::streaming();
        let (port, second) = PipePort::new();
        rig.actor.connect(Box::new(port), analog_pins_json(), 9);
        assert!(first.reader_dropped.load(Ordering::SeqCst), "the first port is released before the second is read");
        assert!(!second.reader_dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn a_halted_actor_drops_the_boards_bytes() {
        let (mut rig, _pipe) = Rig::streaming();
        rig.call("boom");
        rig.call("boom");
        rig.call("boom");
        assert!(rig.actor.halted);
        let before = rig.sensor_events();
        assert!(rig.actor.step(ActorMsg::Bytes { session: 8, bytes: a0_report(40) }));
        assert_eq!(rig.sensor_events(), before);
    }

    #[test]
    fn the_boards_bytes_take_their_turn_between_queued_wakes() {
        // The starvation guard for a session with a reader: its bytes are in
        // the actor's queue in arrival order, so a stream of wakes cannot keep
        // them out — and the actor never waits on the port to get them.
        const REPORTS: u8 = 20;
        let (mut rig, pipe) = Rig::streaming();
        let before = rig.sensor_events();
        let events = rig.events.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for report in 0..REPORTS {
            let wake = |id| ActorMsg::Wake { id, epoch: rig.actor.epoch, node_id: "p".into(), method: "_fine".into() };
            tx.send(wake(u64::from(report) * 2)).unwrap();
            tx.send(ActorMsg::Bytes { session: 8, bytes: a0_report(4 + report * 4) }).unwrap();
            tx.send(wake(u64::from(report) * 2 + 1)).unwrap();
        }
        tx.send(ActorMsg::Shutdown).unwrap();

        let started = Instant::now();
        rig.actor.run(rx);
        let elapsed = started.elapsed();

        let from_sensor = events.events_from("pot") - before;
        assert_eq!(
            from_sensor,
            usize::from(REPORTS) * EVENTS_PER_REPORT,
            "every report was a turn, and its events left before the actor stopped"
        );
        assert_eq!(pipe.actor_reads.load(Ordering::SeqCst), 0, "the actor never polled the port");
        let budget = Duration::from_millis(u64::from(REPORTS) * READ_TIMEOUT_MS);
        assert!(elapsed < budget, "{} queued messages took {elapsed:?} (budget {budget:?})", REPORTS * 3);
    }

    #[test]
    fn an_idle_actor_with_a_reader_waits_on_its_channel_not_on_the_port() {
        // On its own thread, as in the app: a message sent to an idle actor is
        // taken up at once, where an actor reading a silent port would be up
        // to a read timeout into its read.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (pipe_tx, pipe_rx) = std::sync::mpsc::channel();
        let stopped = spawn_actor(rx, move || {
            let (rig, pipe) = Rig::streaming();
            pipe_tx.send((Arc::clone(&pipe.actor_reads), pipe.inbound)).unwrap();
            rig.actor
        });
        let (actor_reads, _inbound) = pipe_rx.recv().unwrap();

        let mut answers = Vec::new();
        for _ in 0..21 {
            std::thread::sleep(Duration::from_millis(3));
            let (reply, answer) = oneshot::channel();
            let asked = Instant::now();
            tx.send(ActorMsg::Status { reply }).unwrap();
            answer.blocking_recv().unwrap();
            answers.push(asked.elapsed());
        }
        tx.send(ActorMsg::Shutdown).unwrap();
        assert!(stopped.wait(SHUTDOWN_GRACE));

        assert_eq!(actor_reads.load(Ordering::SeqCst), 0, "the actor never read the port");
        // The median, so a busy machine's one slow wake-up is not the verdict:
        // an actor in a read of a silent port answers after half a timeout.
        answers.sort_unstable();
        let median = answers[answers.len() / 2];
        assert!(
            median < Duration::from_millis(READ_TIMEOUT_MS / 4),
            "an idle actor took {median:?} (median) to answer; it is waiting on something other than its channel"
        );
    }

    // --- Host input: the actor hands it over, core picks the nodes ----------

    #[test]
    fn a_key_is_one_turn_however_many_nodes_listen_on_it() {
        let mut rig = Rig::connected();
        let hotkey = |id: &str| node(id, "Hotkey", serde_json::json!({ "accelerator": "x" }));
        rig.send_flow(vec![hotkey("hk-b"), hotkey("hk-a")]).expect("replied").expect("the flow applied");
        rig.message_per_turn();
        let before = rig.events.named("component-events").len();

        assert!(rig.actor.step(ActorMsg::Key { accelerator: "X".into(), pressed: true }));

        let batches = rig.events.named("component-events");
        assert_eq!(batches.len(), before + 1, "the whole key is one turn");
        let sources: Vec<&str> = batches[before]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["source"].as_str().unwrap())
            .collect();
        assert_eq!(sources, ["hk-a", "hk-a", "hk-a", "hk-b", "hk-b", "hk-b"]);
    }

    #[test]
    fn a_midi_message_is_one_turn_however_many_nodes_listen_to_its_port() {
        let mut rig = Rig::connected();
        let midi_in = |id: &str, device: &str| {
            node(id, "Midi", serde_json::json!({ "direction": "in", "deviceName": device }))
        };
        // Applied to the runtime directly, not as an `ActorMsg::FlowUpdate`:
        // that reconciles the `MidiManager`, which would probe this machine's
        // MIDI devices. The message handler under test needs only the runtime.
        rig.actor.rt.update_flow(FlowUpdate {
            nodes: vec![midi_in("m-pad", "launchpad"), midi_in("m-all", ""), midi_in("m-keys", "keystation")],
            edges: vec![],
        });
        rig.message_per_turn();
        let before = rig.events.named("component-events").len();

        let message = ActorMsg::MidiMessage { port_name: "Launchpad Mini".into(), bytes: vec![0x90, 60, 100] };
        assert!(rig.actor.step(message));

        let batches = rig.events.named("component-events");
        assert_eq!(batches.len(), before + 1, "the whole message is one turn");
        let sources: Vec<&str> = batches[before]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["source"].as_str().unwrap())
            .collect();
        assert_eq!(sources, ["m-all", "m-all", "m-all", "m-pad", "m-pad", "m-pad"]);

        // A port no node listens to is a turn with nothing to send.
        rig.actor.rt.update_flow(FlowUpdate { nodes: vec![midi_in("m-keys", "keystation")], edges: vec![] });
        let message = ActorMsg::MidiMessage { port_name: "Launchpad Mini".into(), bytes: vec![0x90, 60, 100] };
        assert!(rig.actor.step(message));
        assert_eq!(rig.events.named("component-events").len(), before + 1);
    }

    // --- The webview's events leave batched ----------------------------------

    use crate::runtime::event_batch::{FLUSH_INTERVAL, MAX_BUFFERED_EVENTS};

    /// Longer than any test runs: a batch with this interval is only ever
    /// sent by what the test does.
    const NEVER: Duration = Duration::from_secs(3600);

    impl Rig {
        /// Send every turn's events as a message of their own, so a test can
        /// count turns: with no interval nothing is ever held.
        fn message_per_turn(&mut self) {
            self.batching(Duration::ZERO, MAX_BUFFERED_EVENTS);
        }

        /// Start a fresh batch (what was held is sent first) with `interval`
        /// and `max_events`. Fresh: its first turn is sent at once.
        fn batching(&mut self, interval: Duration, max_events: usize) {
            self.actor.flush_events();
            self.actor.ui_events = EventBatch::new(interval, max_events);
        }

        /// A rig whose flow is two Hotkey nodes on `x`: a key is a turn of six
        /// events.
        fn with_hotkeys() -> Self {
            let mut rig = Self::connected();
            let hotkey = |id: &str| node(id, "Hotkey", serde_json::json!({ "accelerator": "x" }));
            rig.send_flow(vec![node("p", "Panicker", serde_json::json!({})), hotkey("hk-a"), hotkey("hk-b")])
                .expect("replied")
                .expect("the flow applied");
            rig
        }

        fn key(&mut self, pressed: bool) {
            assert!(self.actor.step(ActorMsg::Key { accelerator: "x".into(), pressed }));
        }

        fn messages(&self) -> Vec<serde_json::Value> {
            self.events.named("component-events")
        }
    }

    const EVENTS_PER_KEY: usize = 6;

    #[test]
    fn turns_inside_one_interval_leave_as_one_message_in_order() {
        const TURNS: usize = 9;
        // What the webview got with a message per turn is the reference.
        let mut reference = Rig::with_hotkeys();
        reference.message_per_turn();
        let mut rig = Rig::with_hotkeys();
        rig.batching(NEVER, MAX_BUFFERED_EVENTS);
        let (sent_before, reference_before) = (rig.messages().len(), reference.messages().len());

        for turn in 0..=TURNS {
            reference.key(turn % 2 == 0);
            rig.key(turn % 2 == 0);
        }
        assert_eq!(reference.messages().len(), reference_before + TURNS + 1, "the reference: a message per turn");

        // The first turn found nothing ahead of it and left at once; the nine
        // that followed inside the interval are held behind one timer.
        assert_eq!(rig.messages().len(), sent_before + 1);
        assert_eq!(rig.actor.ui_events.turns(), TURNS);
        assert!(rig.actor.flush_timer.is_some());

        let batch = rig.actor.ui_batch;
        assert!(rig.actor.step(ActorMsg::FlushEvents { batch }));

        let messages = rig.messages();
        assert_eq!(messages.len(), sent_before + 2, "nine turns, one message");
        assert_eq!(messages.last().unwrap().as_array().unwrap().len(), TURNS * EVENTS_PER_KEY);
        assert_eq!(
            rig.events.component_events(),
            reference.events.component_events(),
            "every event, once, in the order a message per turn delivers them"
        );
        assert!(rig.actor.flush_timer.is_none() && rig.actor.ui_events.is_empty());
    }

    #[test]
    fn the_flush_timer_posts_to_the_actors_queue_and_an_idle_actor_arms_none() {
        let mut rig = Rig::with_hotkeys();
        rig.batching(Duration::from_millis(40), MAX_BUFFERED_EVENTS);
        let drive = |rig: &Rig, ms| rig.tokio.block_on(async { tokio::time::sleep(Duration::from_millis(ms)).await });

        // A turn on a quiet actor leaves at once: nothing held, no timer.
        rig.key(true);
        assert!(rig.actor.flush_timer.is_none(), "nothing is held, so nothing is timed");
        drive(&rig, 80);
        assert!(rig.inbox.try_recv().is_err(), "an idle actor's queue stays empty");

        // That was over an interval ago, so this one leaves at once too.
        let sent = rig.messages().len();
        rig.key(false);
        assert_eq!(rig.messages().len(), sent + 1);
        assert!(rig.actor.flush_timer.is_none());

        // Two more inside the interval: held, behind one timer.
        rig.key(true);
        rig.key(false);
        assert_eq!(rig.messages().len(), sent + 1);
        assert!(rig.actor.flush_timer.is_some());
        drive(&rig, 80);
        let message = rig.inbox.try_recv().expect("the timer posted its flush");
        assert!(matches!(message, ActorMsg::FlushEvents { batch } if batch == rig.actor.ui_batch));
        assert!(rig.inbox.try_recv().is_err(), "one timer for the batch, not one per turn");
        assert!(rig.actor.step(message));
        assert_eq!(rig.messages().len(), sent + 2);
        assert_eq!(rig.messages().last().unwrap().as_array().unwrap().len(), 2 * EVENTS_PER_KEY);

        // Sent, and idle again: no timer is left running.
        assert!(rig.actor.flush_timer.is_none());
        drive(&rig, 80);
        assert!(rig.inbox.try_recv().is_err());
    }

    #[test]
    fn a_timer_of_a_batch_already_sent_sends_nothing() {
        let mut rig = Rig::with_hotkeys();
        rig.batching(NEVER, MAX_BUFFERED_EVENTS);
        rig.key(true);
        rig.key(false);
        let stale = rig.actor.ui_batch;
        rig.actor.flush_events();
        rig.key(true);
        let sent = rig.messages().len();

        assert!(rig.actor.step(ActorMsg::FlushEvents { batch: stale }));
        assert_eq!(rig.messages().len(), sent, "the batch now held has its own timer");
        assert_eq!(rig.actor.ui_events.turns(), 1);
    }

    #[test]
    fn a_full_batch_is_sent_before_its_interval_is_over() {
        let mut rig = Rig::with_hotkeys();
        rig.batching(NEVER, 3 * EVENTS_PER_KEY);
        rig.key(true);
        let sent = rig.messages().len();

        rig.key(false);
        rig.key(true);
        assert_eq!(rig.messages().len(), sent, "two turns fit");
        rig.key(false);
        assert_eq!(rig.messages().len(), sent + 1, "the third fills the batch, and it goes");
        assert_eq!(rig.messages().last().unwrap().as_array().unwrap().len(), 3 * EVENTS_PER_KEY);
        assert!(rig.actor.flush_timer.is_none() && rig.actor.ui_events.is_empty());

        // However long the flow keeps at it, the actor never holds more.
        for turn in 0..30 {
            rig.key(turn % 2 == 0);
            assert!(rig.actor.ui_events.len() < 3 * EVENTS_PER_KEY);
        }
    }

    /// A rig holding two turns' events that only the test can make it send.
    fn holding_two_turns() -> (Rig, usize) {
        let mut rig = Rig::with_hotkeys();
        rig.batching(NEVER, MAX_BUFFERED_EVENTS);
        rig.key(true);
        rig.key(false);
        rig.key(true);
        assert_eq!(rig.actor.ui_events.turns(), 2);
        let sent = rig.messages().len();
        (rig, sent)
    }

    fn assert_flushed(rig: &Rig, sent: usize, why: &str) {
        assert_eq!(rig.messages().len(), sent + 1, "{why}");
        assert!(rig.actor.ui_events.is_empty(), "{why}");
        assert!(rig.actor.flush_timer.is_none(), "{why}");
    }

    #[test]
    fn what_is_held_leaves_when_the_board_goes() {
        let (mut rig, sent) = holding_two_turns();
        assert!(rig.actor.step(ActorMsg::Disconnect));
        assert_flushed(&rig, sent, "a disconnect");

        let (mut rig, sent) = Rig::streaming_and_holding();
        assert!(rig.actor.step(ActorMsg::ReadFailed { session: 8, error: ErrorKind::BrokenPipe.into() }));
        assert!(rig.actor.session.is_none());
        assert_flushed(&rig, sent, "a session that ended on a read failure");
    }

    impl Rig {
        /// [`Rig::streaming`], holding one turn of the Sensor's.
        fn streaming_and_holding() -> (Self, usize) {
            let (mut rig, _pipe) = Self::streaming();
            rig.batching(NEVER, MAX_BUFFERED_EVENTS);
            assert!(rig.actor.step(ActorMsg::Bytes { session: 8, bytes: a0_report(40) }));
            assert!(rig.actor.step(ActorMsg::Bytes { session: 8, bytes: a0_report(80) }));
            assert_eq!(rig.actor.ui_events.turns(), 1);
            let sent = rig.messages().len();
            (rig, sent)
        }
    }

    #[test]
    fn what_is_held_leaves_when_the_flow_changes_or_stops() {
        let (mut rig, sent) = holding_two_turns();
        rig.send_flow(vec![]).expect("replied").expect("the empty flow applied");
        assert_flushed(&rig, sent, "a flow update");
    }

    #[test]
    fn what_is_held_leaves_when_the_actor_stops() {
        // `Shutdown`, as the app's exit handler sends it.
        let (rig, sent) = holding_two_turns();
        let events = rig.events.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(ActorMsg::Shutdown).unwrap();
        rig.actor.run(rx);
        assert_eq!(events.named("component-events").len(), sent + 1);

        // Every sender gone, with no `Shutdown` at all.
        let (rig, sent) = holding_two_turns();
        let events = rig.events.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(tx);
        rig.actor.run(rx);
        assert_eq!(events.named("component-events").len(), sent + 1);
    }

    #[test]
    fn the_webviews_other_events_keep_their_place_among_the_component_events() {
        // The turns before a crash emitted before it: their events reach the
        // webview first, though their interval was not over.
        let (mut rig, sent) = holding_two_turns();
        rig.call("boom");
        assert_flushed(&rig, sent, "a crash");
        let order: Vec<String> = rig.events.0.borrow().iter().map(|(name, _)| name.clone()).collect();
        let crash = order.iter().position(|name| name == "runtime-crashed").expect("the crash was reported");
        let last_events = order.iter().rposition(|name| name == "component-events").unwrap();
        assert!(last_events < crash, "{order:?}");
    }

    #[test]
    fn the_run_loop_sends_what_is_due_without_waiting_for_its_timer() {
        // The rig's timers never fire (nothing drives its Tokio runtime), so
        // the only thing that can send a held batch mid-run is the deadline
        // check the loop makes after each message — what keeps a backlog from
        // holding the webview's events behind a flush message at its far end.
        let mut rig = Rig::with_hotkeys();
        rig.batching(Duration::from_millis(5), MAX_BUFFERED_EVENTS);
        let events = rig.events.clone();
        let before = events.named("component-events").len();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let key = |pressed| ActorMsg::Key { accelerator: "x".into(), pressed };
        tx.send(key(true)).unwrap(); // sent at once
        tx.send(key(false)).unwrap(); // held
        let feeder = std::thread::spawn(move || {
            // Past the interval, a message that is no turn at all …
            std::thread::sleep(Duration::from_millis(50));
            tx.send(ActorMsg::Wake { id: 1, epoch: u64::MAX, node_id: "p".into(), method: "_fine".into() }).unwrap();
            // … then a turn, held behind the message that just went.
            tx.send(key(true)).unwrap();
            tx.send(ActorMsg::Shutdown).unwrap();
        });
        rig.actor.run(rx);
        feeder.join().unwrap();

        let sizes: Vec<usize> =
            events.named("component-events")[before..].iter().map(|batch| batch.as_array().unwrap().len()).collect();
        assert_eq!(sizes, [EVENTS_PER_KEY; 3], "the held turn left after the stale wake, not with the shutdown");
    }

    /// The actor's webview events, shared with the test thread.
    #[derive(Clone, Default)]
    struct SentEvents(Arc<Mutex<Vec<(Instant, String, serde_json::Value)>>>);

    impl HostEvents for SentEvents {
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
            let payload = serde_json::to_value(payload).unwrap();
            self.0.lock().unwrap().push((Instant::now(), event.to_string(), payload));
        }
    }

    impl SentEvents {
        /// The size of each `component-events` message so far.
        fn message_sizes(&self) -> Vec<usize> {
            let sent = self.0.lock().unwrap();
            sent.iter().filter(|(_, name, _)| name == "component-events").map(|(_, _, p)| p.as_array().unwrap().len()).collect()
        }
    }

    /// The app's shape: the actor on its own thread, blocked on its channel,
    /// with its timer thread firing its timers. Returns the messages'
    /// sizes after `keys` key turns sent `gap` apart, once every event is in.
    fn key_turns_through_a_running_actor(keys: usize, gap: Duration, interval: Duration) -> Vec<usize> {
        let tokio = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_time().build().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (cloud, _brokers) = CloudPerformer::on_recording_pool(tx.clone(), tokio.handle().clone());
        let events = SentEvents::default();
        let (self_tx, actor_events) = (tx.clone(), events.clone());
        let stopped = spawn_actor(rx, move || {
            let (ended_tx, _ended_rx) = std::sync::mpsc::channel();
            let mut actor = Actor::new(actor_events, cloud, self_tx, ended_tx, Box::new(FlowRuntime::new));
            // Applied to the runtime directly: a `FlowUpdate` message would
            // probe this machine's MIDI devices.
            let hotkey = |id: &str| node(id, "Hotkey", serde_json::json!({ "accelerator": "x" }));
            actor.rt.update_flow(FlowUpdate { nodes: vec![hotkey("hk-a"), hotkey("hk-b")], edges: vec![] });
            actor.ui_events = EventBatch::new(interval, MAX_BUFFERED_EVENTS);
            actor
        });

        let started = Instant::now();
        for turn in 0..keys {
            // Paced against the clock, so a late wake-up does not stretch the load.
            let at = started + gap * u32::try_from(turn).unwrap();
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            tx.send(ActorMsg::Key { accelerator: "x".into(), pressed: turn % 2 == 0 }).unwrap();
        }
        // Nothing more is sent: only the flush timer can bring the rest out.
        let deadline = Instant::now() + Duration::from_secs(10);
        while events.message_sizes().iter().sum::<usize>() < keys * EVENTS_PER_KEY {
            assert!(Instant::now() < deadline, "held events never left: {:?}", events.message_sizes());
            std::thread::sleep(Duration::from_millis(1));
        }
        let sizes = events.message_sizes();
        tx.send(ActorMsg::Shutdown).unwrap();
        assert!(stopped.wait(SHUTDOWN_GRACE));
        assert_eq!(events.message_sizes(), sizes, "nothing was left for the shutdown to send");
        sizes
    }

    #[test]
    fn the_flush_timer_wakes_an_idle_actor_out_of_its_blocking_receive() {
        // Five turns at once, then silence. The first leaves at once; the
        // other four are held, and the actor is blocked on its channel when
        // their interval ends.
        let sizes = key_turns_through_a_running_actor(5, Duration::ZERO, Duration::from_millis(100));
        assert_eq!(sizes, vec![EVENTS_PER_KEY, 4 * EVENTS_PER_KEY]);
    }

    /// The measurement in `docs/perf/06-desktop-ipc-batch.md`, through the
    /// real actor, channel and timers: one second of 300 turns a second.
    /// `cargo test --lib ipc_messages_per_second -- --ignored --nocapture`
    #[test]
    #[ignore = "a one-second wall-clock measurement; run it by name"]
    fn ipc_messages_per_second_under_a_300_turn_per_second_load() {
        const TURNS: usize = 300;
        let gap = Duration::from_secs(1) / u32::try_from(TURNS).unwrap();
        let unbatched = key_turns_through_a_running_actor(TURNS, gap, Duration::ZERO);
        let batched = key_turns_through_a_running_actor(TURNS, gap, FLUSH_INTERVAL);
        println!("{TURNS} turns/s: {} messages with one per turn, {} batched", unbatched.len(), batched.len());
        assert_eq!(unbatched.len(), TURNS);
        assert!(batched.len() <= 70, "{} messages", batched.len());
    }
}
