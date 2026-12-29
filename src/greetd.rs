//! `greetd` IPC worker thread, auth state machine, and `--preview` mock backend.

use std::env;
use std::io::Write as _;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{self, Receiver, SendError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use greetd_ipc::codec::SyncCodec;
use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use swayward_ui::secret::SecretBuf;
use zeroize::Zeroizing;

/// Pre-sized capacity for a serialized `PostAuthMessageResponse` secret frame.
/// `SecretBuf` holds at most 1024 bytes; worst-case JSON escaping (`\u00XX`) is 6x = 6144 bytes,
/// plus ~54 bytes for the 4-byte length prefix and JSON envelope. 8192 bytes guarantees the
/// `Zeroizing<Vec<u8>>` never reallocates.
const SECRET_FRAME_CAPACITY: usize = 8192;

/// Optional wakeup callback invoked whenever the worker emits a [`GreetdEvent`].
///
/// Designed to wrap `calloop::ping::Ping::ping` so the main Wayland loop wakes immediately.
pub type WakeCallback = Box<dyn Fn() + Send + 'static>;

/// Reconnection backoff parameters when `$GREETD_SOCK` disconnects or an in-flight
/// request is cancelled via socket shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub max_attempts: usize,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_secs(1),
        }
    }
}

/// Configuration for the in-process mock `greetd` backend used by `--preview`.
#[derive(Debug, Clone)]
pub struct MockGreetdConfig {
    /// Simulated PAM verification delay.
    pub delay: Duration,
    /// Password that triggers [`GreetdEvent::AuthFailed`].
    pub fail_password: String,
}

impl Default for MockGreetdConfig {
    fn default() -> Self {
        Self {
            delay: Duration::from_millis(150),
            fail_password: "wrong".to_owned(),
        }
    }
}

/// User reply to an interactive [`GreetdEvent::Prompt`].
#[derive(Debug)]
pub enum AuthResponse {
    /// Masked secret input (password, PIN, etc.), held in locked/zeroized memory.
    Secret(SecretBuf),
    /// Unmasked visible input (OTP, security question, etc.).
    Visible(String),
}

/// Commands sent from the main thread to the `greetd` worker thread.
#[derive(Debug)]
pub enum GreetdCommand {
    /// Lazy-mode submission: opens a `greetd` session for `username`, holds `secret` as
    /// `pending_secret` for the first `Secret` prompt, and starts `(session_cmd, session_env)` on
    /// auth success.
    Submit {
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Eager-mode session start: sends `CreateSession { username }` immediately with no
    /// `pending_secret` so fingerprint/smartcard/prompt-first PAM stacks begin right away.
    StartEager {
        username: String,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Eager-mode pre-submit: if an eager session for `username` is already waiting on a `Secret`
    /// prompt, answers that prompt directly instead of tearing down and re-creating the session;
    /// if the prompt was `Visible`, drops the secret without leaking it; if idle, falls back to a
    /// fresh `CreateSession` with `secret` as `pending_secret`.
    PrefillSecret {
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Answer an active [`GreetdEvent::Prompt`] and supply the currently selected session.
    Answer {
        response: AuthResponse,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Cancel any active session (between requests via `CancelSession`, or in-flight via socket
    /// shutdown + reconnect).
    Cancel,
    /// Stop the worker thread cleanly.
    Shutdown,
}

/// Internal command wrapper tagged with the `cancel_gen` active when the command was enqueued.
struct EnvelopedCommand {
    gen: u64,
    cmd: GreetdCommand,
}

/// Events emitted by the `greetd` worker thread to the main thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GreetdEvent {
    /// PAM requested interactive input from the user.
    Prompt { secret: bool, message: String },
    /// Informational PAM message (already acknowledged with `response: None`).
    Info(String),
    /// Non-fatal PAM error banner (already acknowledged with `response: None`).
    ErrorBanner(String),
    /// The secret from [`GreetdCommand::PrefillSecret`] is gone: it answered a `Secret` prompt, or
    /// was dropped after a PAM error. Any later prompt needs fresh user input.
    PrefillConsumed,
    /// Authentication succeeded; UI should persist `last-user`/`last-session` best-effort.
    /// `StartSession` is sent immediately after emitting this event.
    AuthSucceeded { username: String },
    /// `StartSession` succeeded; UI should exit 0 immediately.
    SessionStarted,
    /// Authentication failed (`ErrorType::AuthError`); worker has reset to `Idle`.
    AuthFailed(String),
    /// Generic `greetd` error (`ErrorType::Error`, `StartSession` failure, or transient socket
    /// disconnect); worker has reset to `Idle`.
    Error(String),
    /// Active session was cancelled (between requests or in-flight) and worker is `Idle`.
    Cancelled,
    /// Socket could not be reconnected after bounded backoff; worker thread has stopped.
    Fatal(String),
}

struct SharedControl {
    state: Mutex<ControlState>,
    cv: Condvar,
}

struct ControlState {
    in_flight: bool,
    /// Monotonically incremented by every [`GreetdClient::cancel`] call. Sticky across
    /// command queuing and multi-step PAM round trips so a cancel can never be raced past.
    cancel_gen: u64,
    shutdown: bool,
    active_stream: Option<Arc<UnixStream>>,
    /// Latest selected session, read by the worker right before `StartSession` so a selection
    /// made while a request is blocked in PAM still wins.
    session_cmd: Vec<String>,
    session_env: Vec<String>,
}

impl SharedControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(ControlState {
                in_flight: false,
                cancel_gen: 0,
                shutdown: false,
                active_stream: None,
                session_cmd: Vec::new(),
                session_env: Vec::new(),
            }),
            cv: Condvar::new(),
        }
    }

    fn is_shutdown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
    }

    fn cancel_gen(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_gen
    }

    fn session(&self) -> (Vec<String>, Vec<String>) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.session_cmd.clone(), guard.session_env.clone())
    }

    /// Sleep for `duration`, returning `true` early if shutdown was requested.
    fn sleep_interruptible(&self, duration: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return true;
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, duration, |s| !s.shutdown)
            .unwrap_or_else(|e| e.into_inner());
        guard.shutdown
    }
}

/// Handle to the `greetd` IPC worker thread (or `--preview` mock worker).
pub struct GreetdClient {
    cmd_tx: Sender<EnvelopedCommand>,
    event_rx: Receiver<GreetdEvent>,
    control: Arc<SharedControl>,
    worker: Option<JoinHandle<()>>,
}

impl GreetdClient {
    /// Connect to the socket path in `$GREETD_SOCK`.
    pub fn connect_env(wake: Option<WakeCallback>) -> Result<Self> {
        let sock =
            env::var_os("GREETD_SOCK").context("GREETD_SOCK is not set in the environment")?;
        Ok(Self::connect(PathBuf::from(sock), wake))
    }

    /// Connect to a `greetd` Unix socket with the default [`ReconnectPolicy`].
    pub fn connect(socket_path: PathBuf, wake: Option<WakeCallback>) -> Self {
        Self::connect_with_policy(socket_path, ReconnectPolicy::default(), wake)
    }

    /// Connect to a `greetd` Unix socket with an explicit [`ReconnectPolicy`].
    pub fn connect_with_policy(
        socket_path: PathBuf,
        policy: ReconnectPolicy,
        wake: Option<WakeCallback>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let control = Arc::new(SharedControl::new());
        let worker_control = Arc::clone(&control);

        let handle = thread::Builder::new()
            .name("greetd-ipc".to_owned())
            .spawn(move || {
                let mut worker =
                    IpcWorker::new(socket_path, policy, cmd_rx, event_tx, wake, worker_control);
                worker.run();
            })
            .expect("failed to spawn greetd-ipc worker thread");

        Self {
            cmd_tx,
            event_rx,
            control,
            worker: Some(handle),
        }
    }

    /// Spawn an in-process mock `greetd` worker for `--preview` mode.
    pub fn mock(wake: Option<WakeCallback>) -> Self {
        Self::mock_with_config(MockGreetdConfig::default(), wake)
    }

    /// Spawn an in-process mock `greetd` worker with custom configuration.
    pub fn mock_with_config(config: MockGreetdConfig, wake: Option<WakeCallback>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let control = Arc::new(SharedControl::new());
        let worker_control = Arc::clone(&control);

        let handle = thread::Builder::new()
            .name("greetd-mock".to_owned())
            .spawn(move || {
                let mut worker = MockWorker::new(config, cmd_rx, event_tx, wake, worker_control);
                worker.run();
            })
            .expect("failed to spawn greetd-mock worker thread");

        Self {
            cmd_tx,
            event_rx,
            control,
            worker: Some(handle),
        }
    }

    /// Send a command to the worker. [`GreetdCommand::Cancel`] is routed through [`Self::cancel`]
    /// so in-flight requests are unblocked immediately and sticky cancellation is recorded.
    /// The session carried by any other command becomes the latest selected session.
    pub fn send(&self, cmd: GreetdCommand) -> Result<(), SendError<GreetdCommand>> {
        if matches!(cmd, GreetdCommand::Cancel) {
            self.cancel();
            return Ok(());
        }
        let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        if let GreetdCommand::Submit {
            session_cmd,
            session_env,
            ..
        }
        | GreetdCommand::StartEager {
            session_cmd,
            session_env,
            ..
        }
        | GreetdCommand::PrefillSecret {
            session_cmd,
            session_env,
            ..
        }
        | GreetdCommand::Answer {
            session_cmd,
            session_env,
            ..
        } = &cmd
        {
            guard.session_cmd.clone_from(session_cmd);
            guard.session_env.clone_from(session_env);
        }
        let gen = guard.cancel_gen;
        let res = self.cmd_tx.send(EnvelopedCommand { gen, cmd });
        drop(guard);
        res.map_err(|SendError(env)| SendError(env.cmd))
    }

    /// Lazy-mode submit helper.
    pub fn submit(
        &self,
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.send(GreetdCommand::Submit {
            username,
            secret,
            session_cmd,
            session_env,
        })
    }

    /// Eager-mode start helper.
    pub fn start_eager(
        &self,
        username: String,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.send(GreetdCommand::StartEager {
            username,
            session_cmd,
            session_env,
        })
    }

    /// Eager-mode pre-submit helper: answers an already-open eager `Secret` prompt without
    /// cancelling the session, or starts a fresh session if the worker is idle.
    pub fn prefill_secret(
        &self,
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.send(GreetdCommand::PrefillSecret {
            username,
            secret,
            session_cmd,
            session_env,
        })
    }

    /// Answer an interactive prompt helper.
    pub fn answer(
        &self,
        response: AuthResponse,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.send(GreetdCommand::Answer {
            response,
            session_cmd,
            session_env,
        })
    }

    /// Update the selected session. Takes effect even while the worker is blocked in PAM.
    pub fn set_session(&self, session_cmd: Vec<String>, session_env: Vec<String>) {
        let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.session_cmd = session_cmd;
        guard.session_env = session_env;
    }

    /// Cancel any pending, active, or in-flight authentication request.
    ///
    /// Unconditionally bumps the sticky `cancel_gen` under the control lock, shuts down any
    /// active in-flight socket, wakes any condvar wait, and enqueues a `Cancel` command so the
    /// worker observes the cancellation whether idle, waiting for a prompt, between PAM steps,
    /// or blocked in `read()`.
    pub fn cancel(&self) {
        let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancel_gen += 1;
        let gen = guard.cancel_gen;
        if guard.in_flight {
            if let Some(ref stream) = guard.active_stream {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        let _ = self.cmd_tx.send(EnvelopedCommand {
            gen,
            cmd: GreetdCommand::Cancel,
        });
        drop(guard);
        self.control.cv.notify_all();
    }

    /// Non-blocking poll for the next [`GreetdEvent`].
    pub fn try_recv(&self) -> Result<GreetdEvent, TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Blocking receive with timeout (tests only).
    #[cfg(test)]
    pub fn recv_timeout(&self, timeout: Duration) -> Result<GreetdEvent, RecvTimeoutError> {
        self.event_rx.recv_timeout(timeout)
    }

    /// Wait until the worker marks an operation as `in_flight` (tests only).
    #[cfg(test)]
    fn wait_in_flight(&self, timeout: Duration) -> bool {
        let guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .control
            .cv
            .wait_timeout_while(guard, timeout, |s| !s.in_flight && !s.shutdown)
            .unwrap_or_else(|e| e.into_inner());
        guard.in_flight
    }
}

impl Drop for GreetdClient {
    fn drop(&mut self) {
        {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            if let Some(ref stream) = guard.active_stream {
                let _ = stream.shutdown(Shutdown::Both);
            }
            let gen = guard.cancel_gen;
            let _ = self.cmd_tx.send(EnvelopedCommand {
                gen,
                cmd: GreetdCommand::Shutdown,
            });
        }
        self.control.cv.notify_all();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Serialize `Request::PostAuthMessageResponse { response: Some(secret) }` directly into a
/// pre-sized `Zeroizing<Vec<u8>>` wire frame (`[u32 native-endian len][JSON]`) without creating
/// any un-zeroized intermediate `String` or `serde_json::to_vec` heap allocation.
fn encode_secret_response_frame(secret: &SecretBuf) -> Zeroizing<Vec<u8>> {
    let mut frame = Zeroizing::new(Vec::with_capacity(SECRET_FRAME_CAPACITY));
    // Placeholder for the 4-byte native-endian length prefix.
    frame.extend_from_slice(&[0u8; 4]);
    frame.extend_from_slice(br#"{"type":"post_auth_message_response","response":""#);

    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in secret.as_str().as_bytes() {
        match b {
            b'"' => frame.extend_from_slice(br#"\""#),
            b'\\' => frame.extend_from_slice(br#"\\"#),
            0x08 => frame.extend_from_slice(br"\b"),
            0x0c => frame.extend_from_slice(br"\f"),
            b'\n' => frame.extend_from_slice(br"\n"),
            b'\r' => frame.extend_from_slice(br"\r"),
            b'\t' => frame.extend_from_slice(br"\t"),
            0x00..=0x1f => {
                frame.extend_from_slice(br"\u00");
                frame.push(HEX[(b >> 4) as usize]);
                frame.push(HEX[(b & 0x0f) as usize]);
            }
            _ => frame.push(b),
        }
    }

    frame.extend_from_slice(br#""}"#);
    let body_len = u32::try_from(frame.len() - 4).expect("secret frame exceeds u32::MAX");
    frame[..4].copy_from_slice(&body_len.to_ne_bytes());
    frame
}

/// Active session metadata while the worker is waiting for user input after an `AuthMessage`.
struct SessionContext {
    username: String,
    /// Whether the pending secret came from [`GreetdCommand::PrefillSecret`], so the UI must be
    /// told once it is used or dropped.
    prefilled: bool,
    /// Whether the prompt currently awaiting a reply is a `Secret` prompt (as opposed to
    /// `Visible`).
    prompt_secret: bool,
}

enum WorkerState {
    Idle,
    WaitingForPrompt(SessionContext),
}

enum RoundTrip {
    Response(Response),
    /// Cancelled at generation `u64` (or worker shutdown).
    Cancelled(u64),
    IoError(String),
    Fatal,
}

fn clear_secret(slot: &mut Option<SecretBuf>) {
    if let Some(mut buf) = slot.take() {
        buf.clear();
    }
}

fn zeroize_command(cmd: GreetdCommand) {
    match cmd {
        GreetdCommand::Submit { mut secret, .. }
        | GreetdCommand::PrefillSecret { mut secret, .. } => secret.clear(),
        GreetdCommand::Answer {
            response: AuthResponse::Secret(mut secret),
            ..
        } => secret.clear(),
        _ => {}
    }
}

/// Bounded read/write timeout for best-effort cleanup `CancelSession` round trips so a slow
/// or wedged PAM stack can never freeze the IPC worker after cancel or error.
const CLEANUP_CANCEL_TIMEOUT: Duration = Duration::from_millis(200);

struct IpcWorker {
    socket_path: PathBuf,
    policy: ReconnectPolicy,
    cmd_rx: Receiver<EnvelopedCommand>,
    event_tx: Sender<GreetdEvent>,
    wake: Option<WakeCallback>,
    control: Arc<SharedControl>,
    stream: Option<Arc<UnixStream>>,
    state: WorkerState,
    /// Highest cancel generation already turned into a single `Cancelled` event; a queued
    /// `Cancel` command with `gen <= handled_cancel_gen` was already reported in-flight or
    /// between PAM steps and is skipped.
    handled_cancel_gen: u64,
    /// True while greetd may still hold a daemon-global configuring session that has not yet
    /// been cleared by `CancelSession` or consumed by `StartSession`.
    session_dirty: bool,
    stopped: bool,
}

impl IpcWorker {
    fn new(
        socket_path: PathBuf,
        policy: ReconnectPolicy,
        cmd_rx: Receiver<EnvelopedCommand>,
        event_tx: Sender<GreetdEvent>,
        wake: Option<WakeCallback>,
        control: Arc<SharedControl>,
    ) -> Self {
        Self {
            socket_path,
            policy,
            cmd_rx,
            event_tx,
            wake,
            control,
            stream: None,
            state: WorkerState::Idle,
            handled_cancel_gen: 0,
            session_dirty: false,
            stopped: false,
        }
    }

    fn emit(&self, event: GreetdEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ref wake) = self.wake {
            wake();
        }
    }

    fn cancel_since(&self, cmd_gen: u64) -> Option<u64> {
        let current = self.control.cancel_gen();
        (current > cmd_gen).then_some(current)
    }

    fn run(&mut self) {
        if !self.reconnect() {
            return;
        }

        while !self.stopped {
            let Ok(EnvelopedCommand { gen, cmd }) = self.cmd_rx.recv() else {
                break;
            };
            if self.control.is_shutdown() {
                zeroize_command(cmd);
                break;
            }
            if matches!(cmd, GreetdCommand::Shutdown) {
                break;
            }

            // Handle explicit Cancel command, deduplicating against cancels already observed
            // in-flight or between PAM steps.
            if matches!(cmd, GreetdCommand::Cancel) {
                if gen <= self.handled_cancel_gen {
                    continue;
                }
                let latest = self.control.cancel_gen().max(gen);
                self.handled_cancel_gen = latest;
                if matches!(self.state, WorkerState::WaitingForPrompt(_)) {
                    self.cancel_between_requests(latest, true);
                } else {
                    if self.session_dirty {
                        self.cancel_session_quietly(latest);
                    }
                    if !self.stopped {
                        self.emit(GreetdEvent::Cancelled);
                    }
                }
                continue;
            }

            // Drop any non-cancel command superseded by a newer `cancel()` before we even
            // start executing it. The queued `Cancel` command will emit the single `Cancelled`.
            if self.control.cancel_gen() > gen {
                zeroize_command(cmd);
                continue;
            }

            match cmd {
                GreetdCommand::Shutdown | GreetdCommand::Cancel => unreachable!(),
                GreetdCommand::Submit {
                    username,
                    mut secret,
                    ..
                } => {
                    if matches!(self.state, WorkerState::WaitingForPrompt(_))
                        && !self.cancel_between_requests(gen, false)
                    {
                        secret.clear();
                        break;
                    }
                    if let Some(cgen) = self.cancel_since(gen) {
                        secret.clear();
                        self.handle_cancel(cgen);
                        continue;
                    }
                    let ctx = SessionContext {
                        username,
                        prefilled: false,
                        prompt_secret: false,
                    };
                    self.start_session_flow(gen, ctx, Some(secret));
                }
                GreetdCommand::StartEager { username, .. } => {
                    if matches!(self.state, WorkerState::WaitingForPrompt(_))
                        && !self.cancel_between_requests(gen, false)
                    {
                        break;
                    }
                    if let Some(cgen) = self.cancel_since(gen) {
                        self.handle_cancel(cgen);
                        continue;
                    }
                    let ctx = SessionContext {
                        username,
                        prefilled: false,
                        prompt_secret: false,
                    };
                    self.start_session_flow(gen, ctx, None);
                }
                GreetdCommand::PrefillSecret {
                    username,
                    mut secret,
                    ..
                } => {
                    let prev = std::mem::replace(&mut self.state, WorkerState::Idle);
                    match prev {
                        WorkerState::WaitingForPrompt(ctx) if ctx.username == username => {
                            if ctx.prompt_secret {
                                self.emit(GreetdEvent::PrefillConsumed);
                                self.handle_answer(gen, ctx, AuthResponse::Secret(secret));
                            } else {
                                // Never leak a pre-submitted secret into a Visible prompt; keep
                                // waiting for the user's explicit visible answer.
                                secret.clear();
                                self.state = WorkerState::WaitingForPrompt(ctx);
                            }
                        }
                        WorkerState::WaitingForPrompt(other_ctx) => {
                            self.state = WorkerState::WaitingForPrompt(other_ctx);
                            if !self.cancel_between_requests(gen, false) {
                                secret.clear();
                                break;
                            }
                            if let Some(cgen) = self.cancel_since(gen) {
                                secret.clear();
                                self.handle_cancel(cgen);
                                continue;
                            }
                            let ctx = SessionContext {
                                username,
                                prefilled: true,
                                prompt_secret: false,
                            };
                            self.start_session_flow(gen, ctx, Some(secret));
                        }
                        WorkerState::Idle => {
                            if let Some(cgen) = self.cancel_since(gen) {
                                secret.clear();
                                self.handle_cancel(cgen);
                                continue;
                            }
                            let ctx = SessionContext {
                                username,
                                prefilled: true,
                                prompt_secret: false,
                            };
                            self.start_session_flow(gen, ctx, Some(secret));
                        }
                    }
                }
                GreetdCommand::Answer { response, .. } => {
                    let prev = std::mem::replace(&mut self.state, WorkerState::Idle);
                    match prev {
                        WorkerState::WaitingForPrompt(ctx) => {
                            self.handle_answer(gen, ctx, response);
                        }
                        WorkerState::Idle => {
                            if let AuthResponse::Secret(mut buf) = response {
                                buf.clear();
                            }
                            tracing::debug!("ignoring Answer while greetd worker is Idle");
                        }
                    }
                }
            }
        }
    }

    fn start_session_flow(
        &mut self,
        cmd_gen: u64,
        ctx: SessionContext,
        mut pending_secret: Option<SecretBuf>,
    ) {
        let mut retried_stale = false;
        loop {
            let req = Request::CreateSession {
                username: ctx.username.clone(),
            };
            self.session_dirty = true;
            tracing::debug!(user = %ctx.username, "greetd: CreateSession");
            match self.round_trip_plain(cmd_gen, req) {
                RoundTrip::Response(Response::Error {
                    error_type: ErrorType::Error,
                    ref description,
                }) if description.contains("already being configured") => {
                    if !retried_stale {
                        retried_stale = true;
                        tracing::warn!(
                            %description,
                            "greetd: stale session open; cancelling and retrying CreateSession"
                        );
                        self.cancel_session_quietly(cmd_gen);
                        if self.stopped {
                            break;
                        }
                        if let Some(cgen) = self.cancel_since(cmd_gen) {
                            clear_secret(&mut pending_secret);
                            self.handle_cancel(cgen);
                            return;
                        }
                        continue;
                    }
                    tracing::warn!(
                        %description,
                        "greetd: session still busy after CancelSession retry"
                    );
                    clear_secret(&mut pending_secret);
                    self.state = WorkerState::Idle;
                    self.stream = None;
                    self.emit(GreetdEvent::Error(
                        "greetd session busy; please try again".to_owned(),
                    ));
                    break;
                }
                RoundTrip::Response(resp) => {
                    self.drive_pam_loop(cmd_gen, ctx, &mut pending_secret, resp);
                    break;
                }
                RoundTrip::Cancelled(cgen) => {
                    clear_secret(&mut pending_secret);
                    self.handle_cancel(cgen);
                    break;
                }
                RoundTrip::IoError(err) => {
                    clear_secret(&mut pending_secret);
                    self.handle_io_error(err);
                    break;
                }
                RoundTrip::Fatal => {
                    clear_secret(&mut pending_secret);
                    break;
                }
            }
        }
        clear_secret(&mut pending_secret);
    }

    fn handle_answer(&mut self, cmd_gen: u64, ctx: SessionContext, response: AuthResponse) {
        let rt = match response {
            AuthResponse::Secret(secret) => {
                tracing::debug!("greetd: PostAuthMessageResponse (secret)");
                self.round_trip_secret(cmd_gen, secret)
            }
            AuthResponse::Visible(text) => {
                tracing::debug!("greetd: PostAuthMessageResponse (visible)");
                self.round_trip_plain(
                    cmd_gen,
                    Request::PostAuthMessageResponse {
                        response: Some(text),
                    },
                )
            }
        };

        let mut no_pending: Option<SecretBuf> = None;
        match rt {
            RoundTrip::Response(resp) => self.drive_pam_loop(cmd_gen, ctx, &mut no_pending, resp),
            RoundTrip::Cancelled(cgen) => self.handle_cancel(cgen),
            RoundTrip::IoError(err) => self.handle_io_error(err),
            RoundTrip::Fatal => {}
        }
    }

    fn drive_pam_loop(
        &mut self,
        cmd_gen: u64,
        ctx: SessionContext,
        pending_secret: &mut Option<SecretBuf>,
        mut response: Response,
    ) {
        loop {
            if let Some(cgen) = self.cancel_since(cmd_gen) {
                clear_secret(pending_secret);
                self.handle_cancel(cgen);
                return;
            }

            match response {
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message,
                } => {
                    if let Some(secret) = pending_secret.take() {
                        tracing::debug!("greetd: auto-answering Secret prompt");
                        if ctx.prefilled {
                            self.emit(GreetdEvent::PrefillConsumed);
                        }
                        match self.round_trip_secret(cmd_gen, secret) {
                            RoundTrip::Response(next) => response = next,
                            RoundTrip::Cancelled(cgen) => {
                                self.handle_cancel(cgen);
                                return;
                            }
                            RoundTrip::IoError(err) => {
                                self.handle_io_error(err);
                                return;
                            }
                            RoundTrip::Fatal => return,
                        }
                    } else {
                        let mut ctx = ctx;
                        ctx.prompt_secret = true;
                        self.state = WorkerState::WaitingForPrompt(ctx);
                        self.emit(GreetdEvent::Prompt {
                            secret: true,
                            message: auth_message,
                        });
                        return;
                    }
                }
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Visible,
                    auth_message,
                } => {
                    // Never leak a pre-typed password into a visible prompt.
                    clear_secret(pending_secret);
                    let mut ctx = ctx;
                    ctx.prompt_secret = false;
                    self.state = WorkerState::WaitingForPrompt(ctx);
                    self.emit(GreetdEvent::Prompt {
                        secret: false,
                        message: auth_message,
                    });
                    return;
                }
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Info,
                    auth_message,
                } => {
                    self.emit(GreetdEvent::Info(auth_message));
                    tracing::debug!("greetd: acking Info AuthMessage");
                    match self.round_trip_plain(
                        cmd_gen,
                        Request::PostAuthMessageResponse { response: None },
                    ) {
                        RoundTrip::Response(next) => response = next,
                        RoundTrip::Cancelled(cgen) => {
                            clear_secret(pending_secret);
                            self.handle_cancel(cgen);
                            return;
                        }
                        RoundTrip::IoError(err) => {
                            clear_secret(pending_secret);
                            self.handle_io_error(err);
                            return;
                        }
                        RoundTrip::Fatal => {
                            clear_secret(pending_secret);
                            return;
                        }
                    }
                }
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Error,
                    auth_message,
                } => {
                    if ctx.prefilled && pending_secret.is_some() {
                        self.emit(GreetdEvent::PrefillConsumed);
                    }
                    clear_secret(pending_secret);
                    self.emit(GreetdEvent::ErrorBanner(auth_message));
                    tracing::debug!("greetd: acking Error AuthMessage");
                    match self.round_trip_plain(
                        cmd_gen,
                        Request::PostAuthMessageResponse { response: None },
                    ) {
                        RoundTrip::Response(next) => response = next,
                        RoundTrip::Cancelled(cgen) => {
                            self.handle_cancel(cgen);
                            return;
                        }
                        RoundTrip::IoError(err) => {
                            self.handle_io_error(err);
                            return;
                        }
                        RoundTrip::Fatal => return,
                    }
                }
                Response::Success => {
                    clear_secret(pending_secret);
                    if let Some(cgen) = self.cancel_since(cmd_gen) {
                        self.handle_cancel(cgen);
                        return;
                    }
                    self.emit(GreetdEvent::AuthSucceeded {
                        username: ctx.username,
                    });
                    tracing::debug!("greetd: StartSession");
                    let (cmd, env) = self.control.session();
                    let start_req = Request::StartSession { cmd, env };
                    match self.round_trip_start_session(cmd_gen, start_req) {
                        RoundTrip::Response(Response::Success) => {
                            self.session_dirty = false;
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::SessionStarted);
                        }
                        RoundTrip::Response(Response::Error { description, .. }) => {
                            // In greetd 0.10.3 (context.rs), StartSession takes the configuring
                            // slot before any fallible operation, so no CancelSession is needed.
                            self.session_dirty = false;
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::Error(description));
                        }
                        RoundTrip::Response(Response::AuthMessage { .. }) => {
                            // Protocol violation: reconnect and send a bounded CancelSession to
                            // clear greetd's daemon-global session state.
                            self.stream = None;
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::Error(
                                "unexpected auth message in StartSession reply".to_owned(),
                            ));
                            if self.reconnect() {
                                self.cancel_session_quietly(cmd_gen);
                            }
                        }
                        RoundTrip::Cancelled(cgen) => self.handle_cancel(cgen),
                        RoundTrip::IoError(err) => self.handle_io_error(err),
                        RoundTrip::Fatal => {}
                    }
                    return;
                }
                Response::Error {
                    error_type: ErrorType::AuthError,
                    description,
                } => {
                    // greetd does not clear the configuring session on AuthError; CancelSession
                    // must be sent before the next CreateSession or greetd replies
                    // "a session is already being configured".
                    clear_secret(pending_secret);
                    self.state = WorkerState::Idle;
                    self.emit(GreetdEvent::AuthFailed(description));
                    self.cancel_session_quietly(cmd_gen);
                    return;
                }
                Response::Error {
                    error_type: ErrorType::Error,
                    description,
                } => {
                    // Generic Error can leave the stream untrusted while greetd's configuring
                    // session remains open daemon-wide: drop the stream first, then reconnect
                    // and send a bounded CancelSession on the fresh connection.
                    clear_secret(pending_secret);
                    self.state = WorkerState::Idle;
                    self.stream = None;
                    self.emit(GreetdEvent::Error(description));
                    if self.reconnect() {
                        self.cancel_session_quietly(cmd_gen);
                    }
                    return;
                }
            }
        }
    }

    /// Cancel an open session between requests by sending `CancelSession`.
    /// Returns `false` if the worker encountered a fatal reconnect failure and must stop.
    fn cancel_between_requests(&mut self, cmd_gen: u64, emit_event: bool) -> bool {
        self.state = WorkerState::Idle;
        tracing::debug!("greetd: CancelSession");
        match self.round_trip_plain(cmd_gen, Request::CancelSession) {
            RoundTrip::Response(Response::Success) => {
                self.session_dirty = false;
                if emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                true
            }
            RoundTrip::Response(Response::Error { description, .. }) => {
                self.session_dirty = false;
                tracing::debug!(%description, "greetd: CancelSession returned error");
                if emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                true
            }
            RoundTrip::Response(Response::AuthMessage { .. }) => {
                // Protocol violation on CancelSession: reconnect and retry a bounded
                // CancelSession to clear greetd's daemon-global session state.
                self.stream = None;
                let ok = self.reconnect();
                if ok {
                    if emit_event {
                        self.emit(GreetdEvent::Cancelled);
                    }
                    self.cancel_session_quietly(cmd_gen);
                }
                ok
            }
            RoundTrip::Cancelled(cgen) => {
                let latest = self.control.cancel_gen().max(cgen);
                self.handled_cancel_gen = self.handled_cancel_gen.max(latest);
                self.stream = None;
                let ok = self.reconnect();
                if ok {
                    if emit_event {
                        self.emit(GreetdEvent::Cancelled);
                    }
                    self.cancel_session_quietly(latest);
                }
                ok
            }
            RoundTrip::IoError(err) => {
                tracing::debug!(%err, "greetd: CancelSession I/O error; reconnecting");
                let ok = self.reconnect();
                if ok {
                    if emit_event {
                        self.emit(GreetdEvent::Cancelled);
                    }
                    self.cancel_session_quietly(cmd_gen);
                }
                ok
            }
            RoundTrip::Fatal => false,
        }
    }

    /// Best-effort bounded `CancelSession` to clear greetd's daemon-global session state after
    /// an error or in-flight cancel. Uses a short socket timeout so a slow/wedged PAM stack
    /// cannot freeze the IPC worker; if cleanup times out or is interrupted, `session_dirty`
    /// stays set and `start_session_flow`'s stale-session retry recovers on the next login.
    fn cancel_session_quietly(&mut self, cmd_gen: u64) {
        if self.stream.is_none() && !self.reconnect() {
            return;
        }
        if let Some(ref stream) = self.stream {
            let _ = stream.set_read_timeout(Some(CLEANUP_CANCEL_TIMEOUT));
            let _ = stream.set_write_timeout(Some(CLEANUP_CANCEL_TIMEOUT));
        }
        tracing::debug!("greetd: CancelSession (cleanup)");
        let rt = self.round_trip_plain(cmd_gen, Request::CancelSession);
        if let Some(ref stream) = self.stream {
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_write_timeout(None);
        }
        match rt {
            RoundTrip::Response(Response::Success) => {
                self.session_dirty = false;
            }
            RoundTrip::Response(Response::Error { description, .. }) => {
                self.session_dirty = false;
                tracing::debug!(%description, "greetd: cleanup CancelSession returned error");
            }
            RoundTrip::Response(Response::AuthMessage { .. }) => {
                self.stream = None;
            }
            RoundTrip::Cancelled(_) => {
                self.stream = None;
            }
            RoundTrip::IoError(err) => {
                tracing::debug!(%err, "greetd: cleanup CancelSession I/O error");
                self.stream = None;
            }
            RoundTrip::Fatal => {}
        }
    }

    fn handle_cancel(&mut self, cancel_gen: u64) {
        self.state = WorkerState::Idle;
        self.stream = None;
        if self.control.is_shutdown() {
            self.stopped = true;
            return;
        }
        let latest = self.control.cancel_gen().max(cancel_gen);
        self.handled_cancel_gen = self.handled_cancel_gen.max(latest);
        if self.reconnect() {
            self.emit(GreetdEvent::Cancelled);
            // Dropping the socket unblocks read_from, but greetd's session state is
            // daemon-global; send CancelSession on the new connection to clear it.
            self.cancel_session_quietly(latest);
        }
    }

    fn handle_io_error(&mut self, err: String) {
        self.state = WorkerState::Idle;
        self.stream = None;
        if self.control.is_shutdown() {
            self.stopped = true;
            return;
        }
        self.emit(GreetdEvent::Error(format!("greetd IPC error: {err}")));
        let _ = self.reconnect();
    }

    fn round_trip_plain(&mut self, cmd_gen: u64, req: Request) -> RoundTrip {
        if self.stream.is_none() && !self.reconnect() {
            return RoundTrip::Fatal;
        }
        self.do_round_trip(cmd_gen, false, |stream| req.write_to(stream))
    }

    /// `StartSession` round trip: if `greetd` has already replied `Response::Success`, the
    /// session is `scheduled` and cannot be cancelled, so preserve `Success` even if a cancel
    /// raced the reply.
    fn round_trip_start_session(&mut self, cmd_gen: u64, req: Request) -> RoundTrip {
        if self.stream.is_none() && !self.reconnect() {
            return RoundTrip::Fatal;
        }
        self.do_round_trip(cmd_gen, true, |stream| req.write_to(stream))
    }

    fn round_trip_secret(&mut self, cmd_gen: u64, mut secret: SecretBuf) -> RoundTrip {
        if self.stream.is_none() && !self.reconnect() {
            secret.clear();
            return RoundTrip::Fatal;
        }
        let res = self.do_round_trip(cmd_gen, false, |stream| {
            let frame = encode_secret_response_frame(&secret);
            secret.clear();
            let write_res = stream
                .write_all(&frame)
                .map_err(greetd_ipc::codec::Error::from);
            // Explicitly drop (zeroizing the entire buffer) before blocking in read_from.
            drop(frame);
            write_res
        });
        secret.clear();
        res
    }

    fn do_round_trip<F>(&mut self, cmd_gen: u64, commit_on_success: bool, write_fn: F) -> RoundTrip
    where
        F: FnOnce(&mut &UnixStream) -> Result<(), greetd_ipc::codec::Error>,
    {
        let Some(ref stream) = self.stream else {
            return RoundTrip::IoError("not connected".to_owned());
        };

        {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                self.stopped = true;
                return RoundTrip::Cancelled(guard.cancel_gen);
            }
            if guard.cancel_gen > cmd_gen {
                return RoundTrip::Cancelled(guard.cancel_gen);
            }
            guard.in_flight = true;
            guard.active_stream = Some(Arc::clone(stream));
        }

        let mut stream_ref: &UnixStream = stream;
        let io_res = write_fn(&mut stream_ref).and_then(|()| Response::read_from(&mut stream_ref));

        let (cancel_gen, shutdown) = {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight = false;
            guard.active_stream = None;
            (guard.cancel_gen, guard.shutdown)
        };

        if shutdown {
            self.stream = None;
            self.stopped = true;
            return RoundTrip::Cancelled(cancel_gen);
        }
        if commit_on_success && matches!(io_res, Ok(Response::Success)) {
            return RoundTrip::Response(Response::Success);
        }
        if cancel_gen > cmd_gen {
            self.stream = None;
            return RoundTrip::Cancelled(cancel_gen);
        }

        match io_res {
            Ok(resp) => RoundTrip::Response(resp),
            Err(err) => {
                self.stream = None;
                RoundTrip::IoError(err.to_string())
            }
        }
    }

    /// Connect (or reconnect) to `self.socket_path` with bounded exponential backoff.
    /// Emits [`GreetdEvent::Fatal`] and marks `self.stopped = true` if all attempts fail.
    fn reconnect(&mut self) -> bool {
        self.stream = None;
        let max_attempts = self.policy.max_attempts.max(1);
        let mut backoff = self.policy.initial_backoff;
        let mut last_err = None;

        for attempt in 1..=max_attempts {
            if self.control.is_shutdown() {
                self.stopped = true;
                return false;
            }
            match UnixStream::connect(&self.socket_path) {
                Ok(stream) => {
                    tracing::debug!(
                        path = %self.socket_path.display(),
                        attempt,
                        "greetd: connected"
                    );
                    self.stream = Some(Arc::new(stream));
                    return true;
                }
                Err(err) => {
                    tracing::warn!(
                        path = %self.socket_path.display(),
                        attempt,
                        max_attempts,
                        %err,
                        "greetd: connect failed"
                    );
                    last_err = Some(err);
                    if attempt < max_attempts {
                        if self.control.sleep_interruptible(backoff) {
                            self.stopped = true;
                            return false;
                        }
                        backoff = backoff.saturating_mul(2).min(self.policy.max_backoff);
                    }
                }
            }
        }

        let msg = format!(
            "failed to connect to greetd socket {} after {} attempt(s): {}",
            self.socket_path.display(),
            max_attempts,
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_owned())
        );
        self.stopped = true;
        self.emit(GreetdEvent::Fatal(msg));
        false
    }
}

struct MockWorker {
    config: MockGreetdConfig,
    cmd_rx: Receiver<EnvelopedCommand>,
    event_tx: Sender<GreetdEvent>,
    wake: Option<WakeCallback>,
    control: Arc<SharedControl>,
    eager_user: Option<String>,
    handled_cancel_gen: u64,
}

impl MockWorker {
    fn new(
        config: MockGreetdConfig,
        cmd_rx: Receiver<EnvelopedCommand>,
        event_tx: Sender<GreetdEvent>,
        wake: Option<WakeCallback>,
        control: Arc<SharedControl>,
    ) -> Self {
        Self {
            config,
            cmd_rx,
            event_tx,
            wake,
            control,
            eager_user: None,
            handled_cancel_gen: 0,
        }
    }

    fn emit(&self, event: GreetdEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ref wake) = self.wake {
            wake();
        }
    }

    fn run(&mut self) {
        while let Ok(EnvelopedCommand { gen, cmd }) = self.cmd_rx.recv() {
            if self.control.is_shutdown() {
                zeroize_command(cmd);
                break;
            }
            if matches!(cmd, GreetdCommand::Shutdown) {
                break;
            }
            if matches!(cmd, GreetdCommand::Cancel) {
                if gen <= self.handled_cancel_gen {
                    continue;
                }
                self.handled_cancel_gen = self.control.cancel_gen().max(gen);
                self.eager_user = None;
                self.emit(GreetdEvent::Cancelled);
                continue;
            }
            if self.control.cancel_gen() > gen {
                zeroize_command(cmd);
                continue;
            }

            match cmd {
                GreetdCommand::Shutdown | GreetdCommand::Cancel => unreachable!(),
                GreetdCommand::Submit {
                    username, secret, ..
                }
                | GreetdCommand::PrefillSecret {
                    username, secret, ..
                } => {
                    self.eager_user = None;
                    self.verify(gen, username, secret);
                }
                GreetdCommand::StartEager { username, .. } => {
                    self.eager_user = Some(username);
                    self.emit(GreetdEvent::Prompt {
                        secret: true,
                        message: "Password: ".to_owned(),
                    });
                }
                GreetdCommand::Answer { response, .. } => {
                    let Some(username) = self.eager_user.take() else {
                        if let AuthResponse::Secret(mut buf) = response {
                            buf.clear();
                        }
                        continue;
                    };
                    match response {
                        AuthResponse::Secret(secret) => self.verify(gen, username, secret),
                        AuthResponse::Visible(text) => {
                            let mut buf = SecretBuf::new();
                            buf.push_str(&text);
                            self.verify(gen, username, buf);
                        }
                    }
                }
            }
        }
    }

    fn verify(&mut self, cmd_gen: u64, username: String, mut secret: SecretBuf) {
        let accepted = !secret.is_empty() && secret.as_str() != self.config.fail_password;
        secret.clear();

        if !self.config.delay.is_zero() {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return;
            }
            if guard.cancel_gen > cmd_gen {
                self.handled_cancel_gen = self.handled_cancel_gen.max(guard.cancel_gen);
                drop(guard);
                self.emit(GreetdEvent::Cancelled);
                return;
            }
            guard.in_flight = true;
            // Wake any test waiting via `wait_in_flight`.
            self.control.cv.notify_all();
            let (mut guard, _) = self
                .control
                .cv
                .wait_timeout_while(guard, self.config.delay, |s| {
                    !s.shutdown && s.cancel_gen == cmd_gen
                })
                .unwrap_or_else(|e| e.into_inner());
            guard.in_flight = false;
            let cancel_gen = guard.cancel_gen;
            let shutdown = guard.shutdown;
            drop(guard);

            if shutdown {
                return;
            }
            if cancel_gen > cmd_gen {
                self.handled_cancel_gen = self.handled_cancel_gen.max(cancel_gen);
                self.emit(GreetdEvent::Cancelled);
                return;
            }
        } else {
            let cancel_gen = self.control.cancel_gen();
            if cancel_gen > cmd_gen {
                self.handled_cancel_gen = self.handled_cancel_gen.max(cancel_gen);
                self.emit(GreetdEvent::Cancelled);
                return;
            }
        }

        if accepted {
            self.emit(GreetdEvent::AuthSucceeded { username });
            self.emit(GreetdEvent::SessionStarted);
        } else {
            self.emit(GreetdEvent::AuthFailed("Authentication failed".to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn accept_timeout(listener: &UnixListener, timeout: Duration) -> Option<UnixStream> {
        listener.set_nonblocking(true).ok()?;
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(timeout));
                    let _ = stream.set_write_timeout(Some(timeout));
                    return Some(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
        None
    }

    fn temp_sock_path(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "swaywardgreet-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("greetd.sock");
        let _ = fs::remove_file(&path);
        path
    }

    fn secret(s: &str) -> SecretBuf {
        let mut buf = SecretBuf::new();
        assert!(buf.push_str(s));
        buf
    }

    fn fast_policy(max_attempts: usize) -> ReconnectPolicy {
        ReconnectPolicy {
            max_attempts,
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(40),
        }
    }

    fn spawn_mock_server<F>(path: &PathBuf, handler: F) -> JoinHandle<()>
    where
        F: FnOnce(UnixListener) + Send + 'static,
    {
        let listener = UnixListener::bind(path).expect("bind mock greetd socket");
        thread::spawn(move || handler(listener))
    }

    #[test]
    fn secret_frame_serialization_matches_greetd_ipc_wire_format() {
        // Worst-case 1024-byte secret where every byte expands 6x (`\u0001` -> 6144 bytes).
        let worst_case_1024 = "\x01".repeat(1024);
        let samples = [
            "",
            "hunter2",
            r#"p@ss"with\quotes\and/slashes"#,
            "line1\nline2\r\ttab\x08\x0c\x01\x1f",
            "unicode-é-日本語-🦀",
            worst_case_1024.as_str(),
        ];

        for sample in samples {
            let s = secret(sample);
            let custom_frame = encode_secret_response_frame(&s);
            assert_eq!(
                custom_frame.capacity(),
                SECRET_FRAME_CAPACITY,
                "secret frame must never reallocate (len={})",
                sample.len()
            );

            // Compare byte-for-byte against greetd_ipc::Request::write_to.
            let mut reference_frame = Vec::new();
            Request::PostAuthMessageResponse {
                response: Some(sample.to_owned()),
            }
            .write_to(&mut reference_frame)
            .unwrap();
            assert_eq!(&*custom_frame, &reference_frame);

            // Verify greetd_ipc::Request::read_from decodes it cleanly.
            let mut cursor = Cursor::new(&custom_frame[..]);
            match Request::read_from(&mut cursor).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some(sample));
                }
                other => panic!("unexpected decoded request: {other:?}"),
            }
        }
    }

    #[test]
    fn lazy_password_success() {
        let sock = temp_sock_path("lazy-success");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "alice"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password: ".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("hunter2"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { cmd, env } => {
                    assert_eq!(cmd, vec!["swayward"]);
                    assert_eq!(env, vec!["XDG_SESSION_TYPE=wayland"]);
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_ref = Arc::clone(&wake_count);
        let client = GreetdClient::connect_with_policy(
            sock.clone(),
            fast_policy(3),
            Some(Box::new(move || {
                wake_ref.fetch_add(1, Ordering::SeqCst);
            })),
        );

        client
            .submit(
                "alice".into(),
                secret("hunter2"),
                vec!["swayward".into()],
                vec!["XDG_SESSION_TYPE=wayland".into()],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "alice".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );
        // emit() sends on the channel before calling wake(), so recv_timeout can return before
        // the second wake callback increments the counter.
        let deadline = std::time::Instant::now() + TIMEOUT;
        while wake_count.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(wake_count.load(Ordering::SeqCst), 2);

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn eager_session_prompt_and_answer() {
        let sock = temp_sock_path("eager-session");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "bob"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Touch finger or enter password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("s3cr3t"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { cmd, env } => {
                    assert_eq!(cmd, vec!["niri"]);
                    assert_eq!(env, vec!["XDG_SESSION_TYPE=wayland"]);
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .start_eager("bob".into(), vec!["swayward".into()], vec![])
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Touch finger or enter password:".into(),
            }
        );

        client
            .answer(
                AuthResponse::Secret(secret("s3cr3t")),
                vec!["niri".into()],
                vec!["XDG_SESSION_TYPE=wayland".into()],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "bob".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn visible_prompt_never_receives_pending_secret() {
        let sock = temp_sock_path("visible-no-leak");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "carol"),
                other => panic!("unexpected: {other:?}"),
            }
            // Server sends a Visible prompt FIRST while pending_secret is still populated.
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Visible,
                auth_message: "OTP code:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Must receive the explicit visible OTP answer, NOT the pre-typed password!
            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("654321"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            // Follow-up Secret prompt must also ask the user (pending_secret was already dropped).
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("fresh-pw"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "carol".into(),
                secret("must-not-leak"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: false,
                message: "OTP code:".into(),
            }
        );

        client
            .answer(
                AuthResponse::Visible("654321".into()),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            }
        );

        client
            .answer(
                AuthResponse::Secret(secret("fresh-pw")),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "carol".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn info_and_error_auth_messages_auto_ack_and_error_clears_pending_secret() {
        let sock = temp_sock_path("info-error-ack");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Info,
                auth_message: "Welcome".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => assert!(response.is_none()),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Error,
                auth_message: "Fprint failed".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => assert!(response.is_none()),
                other => panic!("unexpected: {other:?}"),
            }
            // Because Error AuthMessage cleared pending_secret, this Secret prompt must be
            // forwarded to the UI instead of auto-answered.
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("retyped"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "dave".into(),
                secret("initial-pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Info("Welcome".into())
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::ErrorBanner("Fprint failed".into())
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            }
        );

        client
            .answer(
                AuthResponse::Secret(secret("retyped")),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "dave".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn auth_error_resets_to_idle_and_next_submit_creates_fresh_session() {
        let sock = temp_sock_path("auth-error-reset");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();

            // Attempt 1: bad password -> AuthError
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "eve"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("wrong"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::AuthError,
                description: "bad password".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Must cancel the failed session before creating a fresh one (greetd keeps the
            // session alive daemon-wide after AuthError until CancelSession).
            match Request::read_from(&mut stream).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession after AuthError, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            // Attempt 2: must send a fresh CreateSession on the same stream
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "eve"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("right"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "eve".into(),
                secret("wrong"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthFailed("bad password".into())
        );

        client
            .submit(
                "eve".into(),
                secret("right"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "eve".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn start_session_error_emits_error_and_resets_to_idle() {
        let sock = temp_sock_path("start-session-error");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::Error,
                description: "session exec not found".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Next submit still works from Idle (greetd already took the configuring slot on
            // StartSession before any fallible operation).
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "frank"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "frank".into(),
                secret("pw"),
                vec!["/nonexistent".into()],
                vec![],
            )
            .unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "frank".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Error("session exec not found".into())
        );

        client
            .submit(
                "frank".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "frank".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn between_request_cancel_sends_cancel_session() {
        let sock = temp_sock_path("cancel-between");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "grace"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .start_eager("grace".into(), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            }
        );

        client.cancel();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn in_flight_cancel_shuts_down_socket_and_reconnects() {
        let sock = temp_sock_path("cancel-in-flight");
        let (stalled_tx, stalled_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let server = spawn_mock_server(&sock, move |listener| {
            // Connection 1: accept, read CreateSession, then stall without replying.
            let Some(mut stalled_stream) = accept_timeout(&listener, TIMEOUT) else {
                return;
            };
            match Request::read_from(&mut stalled_stream) {
                Ok(Request::CreateSession { username }) => assert_eq!(username, "heidi"),
                other => panic!("unexpected: {other:?}"),
            }
            // Signal test that worker is now blocked inside Response::read_from.
            let _ = stalled_tx.send(());

            // Connection 2: worker reconnects after shutdown(Both), cancels the daemon-global
            // session, and then succeeds on the next submit.
            let Some(mut fresh_stream) = accept_timeout(&listener, TIMEOUT) else {
                let _ = release_rx.recv_timeout(TIMEOUT);
                return;
            };
            match Request::read_from(&mut fresh_stream) {
                Ok(Request::CancelSession) => {}
                other => panic!("expected CancelSession on reconnected stream, got: {other:?}"),
            }
            Response::Success.write_to(&mut fresh_stream).unwrap();
            match Request::read_from(&mut fresh_stream) {
                Ok(Request::CreateSession { username }) => assert_eq!(username, "ivan"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut fresh_stream).unwrap();
            match Request::read_from(&mut fresh_stream) {
                Ok(Request::StartSession { .. }) => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut fresh_stream).unwrap();
            let _ = release_rx.recv_timeout(TIMEOUT);
            drop(stalled_stream);
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "heidi".into(),
                secret("slow-pam"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();

        // Bounded wait until the server has read CreateSession and is stalling.
        stalled_rx
            .recv_timeout(TIMEOUT)
            .expect("mock server did not receive CreateSession before timeout");
        client.cancel();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );

        // Next submit uses the fresh reconnected socket and succeeds.
        client
            .submit("ivan".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "ivan".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        let _ = release_tx.send(());
        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn back_to_back_submit_and_cancel_never_starts_session_and_emits_single_cancelled() {
        // Part 1: In-flight cancellation synchronized with channel barriers (no timing sleeps).
        // Even if the server replies Response::Success right as cancel() fires, StartSession must
        // never be sent and exactly one Cancelled event is emitted.
        let sock = temp_sock_path("submit-cancel-inflight");
        let start_session_seen = Arc::new(AtomicBool::new(false));
        let server_flag = Arc::clone(&start_session_seen);
        let (create_seen_tx, create_seen_rx) = mpsc::channel::<()>();
        let (release_reply_tx, release_reply_rx) = mpsc::channel::<()>();

        let server = spawn_mock_server(&sock, move |listener| {
            let Some(mut stream) = accept_timeout(&listener, TIMEOUT) else {
                return;
            };
            if let Ok(Request::CreateSession { .. }) = Request::read_from(&mut stream) {
                let _ = create_seen_tx.send(());
                let _ = release_reply_rx.recv_timeout(TIMEOUT);
                let _ = Response::Success.write_to(&mut stream);
                if let Ok(Request::StartSession { .. }) = Request::read_from(&mut stream) {
                    server_flag.store(true, Ordering::SeqCst);
                }
            }
            // Accept the post-cancel reconnect and acknowledge the cleanup CancelSession.
            if let Some(mut s2) = accept_timeout(&listener, TIMEOUT) {
                match Request::read_from(&mut s2) {
                    Ok(Request::CancelSession) => {
                        let _ = Response::Success.write_to(&mut s2);
                    }
                    other => {
                        panic!("expected CancelSession on post-cancel reconnect, got: {other:?}")
                    }
                }
            }
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "racer".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        create_seen_rx
            .recv_timeout(TIMEOUT)
            .expect("server did not receive CreateSession");
        client.cancel();
        let _ = release_reply_tx.send(());

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );
        assert_eq!(
            client.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        );
        assert!(
            !start_session_seen.load(Ordering::SeqCst),
            "StartSession must never be sent after in-flight cancel()"
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());

        // Part 2: Queued cancellation. While the worker is blocked in a first request, enqueue
        // a second Submit followed immediately by cancel(). The queued Submit must be dropped
        // before ever reaching the server, and only a single Cancelled event is emitted.
        let sock2 = temp_sock_path("submit-cancel-queued");
        let queued_user_seen = Arc::new(AtomicBool::new(false));
        let queued_flag = Arc::clone(&queued_user_seen);
        let (first_seen_tx, first_seen_rx) = mpsc::channel::<()>();

        let server2 = spawn_mock_server(&sock2, move |listener| {
            let Some(mut s1) = accept_timeout(&listener, TIMEOUT) else {
                return;
            };
            if let Ok(Request::CreateSession { username }) = Request::read_from(&mut s1) {
                assert_eq!(username, "blocker");
                let _ = first_seen_tx.send(());
                // Hold s1 open until worker shuts it down on cancel().
                let _ = Request::read_from(&mut s1);
            }
            // On the reconnected stream, acknowledge cleanup CancelSession and then verify the
            // very next CreateSession is our fresh "marker" submit — never "queued-user".
            let mut s2 = accept_timeout(&listener, TIMEOUT).expect("accept s2");
            match Request::read_from(&mut s2) {
                Ok(Request::CancelSession) => {
                    Response::Success.write_to(&mut s2).unwrap();
                }
                other => panic!("expected CancelSession on s2, got: {other:?}"),
            }
            match Request::read_from(&mut s2) {
                Ok(Request::CreateSession { username }) => {
                    if username == "queued-user" {
                        queued_flag.store(true, Ordering::SeqCst);
                    }
                    assert_eq!(username, "marker");
                    Response::Success.write_to(&mut s2).unwrap();
                    match Request::read_from(&mut s2) {
                        Ok(Request::StartSession { .. }) => {
                            Response::Success.write_to(&mut s2).unwrap();
                        }
                        other => panic!("expected StartSession for marker, got: {other:?}"),
                    }
                }
                other => panic!("expected marker CreateSession on s2, got: {other:?}"),
            }
        });

        let client2 = GreetdClient::connect_with_policy(sock2.clone(), fast_policy(3), None);
        client2
            .start_eager("blocker".into(), vec!["swayward".into()], vec![])
            .unwrap();
        first_seen_rx
            .recv_timeout(TIMEOUT)
            .expect("server did not receive blocker CreateSession");

        // Enqueue a Submit behind the blocked worker, then immediately cancel both.
        client2
            .submit(
                "queued-user".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        client2.cancel();

        assert_eq!(
            client2.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );
        assert_eq!(
            client2.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        );
        // Send a fresh marker submit to force the worker through the queue and prove
        // "queued-user" was dropped rather than merely unread.
        client2
            .submit(
                "marker".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client2.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "marker".into()
            }
        );
        assert_eq!(
            client2.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );
        assert!(
            !queued_user_seen.load(Ordering::SeqCst),
            "superseded queued Submit must never reach greetd"
        );

        drop(client2);
        server2.join().unwrap();
        let _ = fs::remove_dir_all(sock2.parent().unwrap());
    }

    #[test]
    fn eager_presubmit_reuses_session_without_second_create_session() {
        let sock = temp_sock_path("eager-presubmit");
        let (create_seen_tx, create_seen_rx) = mpsc::channel::<()>();
        let (release_prompt_tx, release_prompt_rx) = mpsc::channel::<()>();
        let create_count = Arc::new(AtomicUsize::new(0));
        let create_count_srv = Arc::clone(&create_count);

        let server = spawn_mock_server(&sock, move |listener| {
            let mut stream = accept_timeout(&listener, TIMEOUT).expect("accept");
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => {
                    assert_eq!(username, "alice");
                    create_count_srv.fetch_add(1, Ordering::SeqCst);
                }
                other => panic!("unexpected: {other:?}"),
            }
            let _ = create_seen_tx.send(());
            // Hold CreateSession (simulating pam_fprintd waiting for a finger) until the test
            // queues PrefillSecret.
            release_prompt_rx.recv_timeout(TIMEOUT).unwrap();
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password: ".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Must receive PostAuthMessageResponse on the SAME session (no CancelSession, no 2nd
            // CreateSession).
            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("early-pw"));
                }
                other => panic!("expected direct answer on eager session, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { cmd, .. } => assert_eq!(cmd, vec!["swayward"]),
                other => panic!("expected StartSession, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .start_eager("alice".into(), vec!["swayward".into()], vec![])
            .unwrap();
        create_seen_rx.recv_timeout(TIMEOUT).unwrap();

        // User submits password BEFORE the first Prompt arrives.
        client
            .prefill_secret(
                "alice".into(),
                secret("early-pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        let _ = release_prompt_tx.send(());

        // Prompt arrives, immediately followed by AuthSucceeded + SessionStarted.
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password: ".into(),
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::PrefillConsumed
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "alice".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );
        assert_eq!(create_count.load(Ordering::SeqCst), 1);

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn session_changed_while_create_session_blocks_is_the_one_started() {
        let sock = temp_sock_path("session-change-blocked");
        let (create_seen_tx, create_seen_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = spawn_mock_server(&sock, move |listener| {
            let mut stream = accept_timeout(&listener, TIMEOUT).expect("accept");
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "alice"),
                other => panic!("unexpected: {other:?}"),
            }
            create_seen_tx.send(()).unwrap();
            // Fingerprint reader waiting: no reply until the user has picked another session.
            release_rx.recv_timeout(TIMEOUT).unwrap();
            Response::Success.write_to(&mut stream).unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { cmd, env } => {
                    assert_eq!(cmd, vec!["niri"]);
                    assert_eq!(env, vec!["XDG_CURRENT_DESKTOP=niri"]);
                }
                other => panic!("expected StartSession, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .start_eager("alice".into(), vec!["swayward".into()], vec![])
            .unwrap();
        create_seen_rx.recv_timeout(TIMEOUT).unwrap();
        client.set_session(vec!["niri".into()], vec!["XDG_CURRENT_DESKTOP=niri".into()]);
        release_tx.send(()).unwrap();

        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "alice".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn prefill_on_idle_worker_reports_consumed_before_follow_up_prompt() {
        // The prefilled secret either answers the first Secret prompt or is dropped by a PAM
        // error. Both must be reported before the next Secret prompt reaches the UI.
        for pam_error_first in [false, true] {
            let sock = temp_sock_path(&format!("prefill-consumed-{pam_error_first}"));
            let server = spawn_mock_server(&sock, move |listener| {
                let mut stream = accept_timeout(&listener, TIMEOUT).expect("accept");
                match Request::read_from(&mut stream).unwrap() {
                    Request::CreateSession { username } => assert_eq!(username, "alice"),
                    other => panic!("unexpected: {other:?}"),
                }
                let (kind, message, want) = if pam_error_first {
                    (AuthMessageType::Error, "Fingerprint failed", None)
                } else {
                    (AuthMessageType::Secret, "Password:", Some("pw"))
                };
                Response::AuthMessage {
                    auth_message_type: kind,
                    auth_message: message.into(),
                }
                .write_to(&mut stream)
                .unwrap();
                match Request::read_from(&mut stream).unwrap() {
                    Request::PostAuthMessageResponse { response } => {
                        assert_eq!(response.as_deref(), want);
                    }
                    other => panic!("unexpected: {other:?}"),
                }
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "PIN:".into(),
                }
                .write_to(&mut stream)
                .unwrap();
            });

            let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
            client
                .prefill_secret(
                    "alice".into(),
                    secret("pw"),
                    vec!["swayward".into()],
                    vec![],
                )
                .unwrap();
            assert_eq!(
                client.recv_timeout(TIMEOUT).unwrap(),
                GreetdEvent::PrefillConsumed
            );
            if pam_error_first {
                assert_eq!(
                    client.recv_timeout(TIMEOUT).unwrap(),
                    GreetdEvent::ErrorBanner("Fingerprint failed".into())
                );
            }
            assert_eq!(
                client.recv_timeout(TIMEOUT).unwrap(),
                GreetdEvent::Prompt {
                    secret: true,
                    message: "PIN:".into(),
                }
            );

            drop(client);
            server.join().unwrap();
            let _ = fs::remove_dir_all(sock.parent().unwrap());
        }
    }

    #[test]
    fn socket_disconnect_reconnects_with_backoff() {
        let sock = temp_sock_path("disconnect-reconnect");
        let sock_for_server = sock.clone();
        let server = spawn_mock_server(&sock, move |listener| {
            // Connection 1: immediately drop upon receiving CreateSession.
            let (mut stream1, _) = listener.accept().unwrap();
            let _ = Request::read_from(&mut stream1);
            drop(stream1);
            drop(listener);
            let _ = fs::remove_file(&sock_for_server);

            // Simulate brief downtime so worker hits at least one backoff retry.
            thread::sleep(Duration::from_millis(35));

            let listener2 = UnixListener::bind(&sock_for_server).unwrap();
            let (mut stream2, _) = listener2.accept().unwrap();
            match Request::read_from(&mut stream2).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "judy"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream2).unwrap();
            match Request::read_from(&mut stream2).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream2).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(8), None);
        client
            .submit("judy".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();

        match client.recv_timeout(TIMEOUT).unwrap() {
            GreetdEvent::Error(msg) => assert!(msg.contains("greetd IPC error"), "got: {msg}"),
            other => panic!("expected Error on disconnect, got: {other:?}"),
        }

        // After reconnect completes, next submit succeeds.
        client
            .submit("judy".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "judy".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn permanent_socket_loss_emits_fatal_after_bounded_backoff() {
        let sock = temp_sock_path("permanent-loss");
        // No listener exists at `sock`.
        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(2), None);
        match client.recv_timeout(TIMEOUT).unwrap() {
            GreetdEvent::Fatal(msg) => assert!(msg.contains("after 2 attempt(s)"), "got: {msg}"),
            other => panic!("expected Fatal, got: {other:?}"),
        }
        drop(client);
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn generic_error_resets_connection_and_reconnects() {
        let sock = temp_sock_path("generic-error-reset");
        let server = spawn_mock_server(&sock, |listener| {
            // Connection 1: returns ErrorType::Error
            let (mut stream1, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream1).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "kate"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::Error,
                description: "internal pam error".into(),
            }
            .write_to(&mut stream1)
            .unwrap();

            // Connection 2: worker must drop distrusted stream1 first, reconnect, send
            // CancelSession on the fresh stream, then proceed with the next submit.
            let (mut stream2, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream2).unwrap() {
                Request::CancelSession => {}
                other => panic!(
                    "expected CancelSession on fresh stream after generic error, got: {other:?}"
                ),
            }
            Response::Success.write_to(&mut stream2).unwrap();
            match Request::read_from(&mut stream2).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "kate"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream2).unwrap();
            match Request::read_from(&mut stream2).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream2).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit("kate".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Error("internal pam error".into())
        );

        client
            .submit("kate".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "kate".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn create_session_already_configuring_cancels_and_retries() {
        let sock = temp_sock_path("stale-session-retry");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            // First CreateSession fails because a stale session is still open in greetd.
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "nina"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::Error,
                description: "a session is already being configured".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Worker must send CancelSession and immediately retry CreateSession.
            match Request::read_from(&mut stream).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession on stale session, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "nina"),
                other => panic!("expected retried CreateSession, got: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
            .write_to(&mut stream)
            .unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::PostAuthMessageResponse { response } => {
                    assert_eq!(response.as_deref(), Some("pw"));
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit("nina".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "nina".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn create_session_already_configuring_stops_after_one_retry() {
        let sock = temp_sock_path("stale-session-bounded");
        let create_count = Arc::new(AtomicUsize::new(0));
        let create_count_srv = Arc::clone(&create_count);

        let server = spawn_mock_server(&sock, move |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            // Attempt 1: stale session error.
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => {
                    assert_eq!(username, "oscar");
                    create_count_srv.fetch_add(1, Ordering::SeqCst);
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::Error,
                description: "a session is already being configured".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Cleanup CancelSession.
            match Request::read_from(&mut stream).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            // Attempt 2: still busy — must NOT loop into a 3rd CreateSession.
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => {
                    assert_eq!(username, "oscar");
                    create_count_srv.fetch_add(1, Ordering::SeqCst);
                }
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::Error,
                description: "a session is already being configured".into(),
            }
            .write_to(&mut stream)
            .unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "oscar".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Error("greetd session busy; please try again".into())
        );
        assert_eq!(create_count.load(Ordering::SeqCst), 2);

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn cancel_session_quietly_times_out_without_wedging_next_submit() {
        let sock = temp_sock_path("cleanup-timeout");
        let (stalled_tx, stalled_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let server = spawn_mock_server(&sock, move |listener| {
            // Connection 1: stall on CreateSession until client cancels.
            let mut s1 = accept_timeout(&listener, TIMEOUT).expect("accept s1");
            match Request::read_from(&mut s1) {
                Ok(Request::CreateSession { username }) => assert_eq!(username, "paul"),
                other => panic!("unexpected on s1: {other:?}"),
            }
            let _ = stalled_tx.send(());

            // Connection 2: accept cleanup CancelSession and stall without replying (simulating
            // greetd still busy in PAM).
            let mut s2 = accept_timeout(&listener, TIMEOUT).expect("accept s2");
            match Request::read_from(&mut s2) {
                Ok(Request::CancelSession) => {}
                other => panic!("expected CancelSession on s2, got: {other:?}"),
            }

            // Connection 3: after CLEANUP_CANCEL_TIMEOUT, worker drops s2 and reconnects for the
            // next Submit without freezing.
            let mut s3 = accept_timeout(&listener, TIMEOUT).expect("accept s3");
            match Request::read_from(&mut s3) {
                Ok(Request::CreateSession { username }) => assert_eq!(username, "quinn"),
                other => panic!("expected CreateSession on s3, got: {other:?}"),
            }
            Response::Success.write_to(&mut s3).unwrap();
            match Request::read_from(&mut s3) {
                Ok(Request::StartSession { .. }) => {}
                other => panic!("expected StartSession on s3, got: {other:?}"),
            }
            Response::Success.write_to(&mut s3).unwrap();

            let _ = release_rx.recv_timeout(TIMEOUT);
            drop(s2);
            drop(s1);
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit("paul".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        stalled_rx.recv_timeout(TIMEOUT).unwrap();
        client.cancel();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );

        client
            .submit(
                "quinn".into(),
                secret("pw"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(Duration::from_secs(1)).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "quinn".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        let _ = release_tx.send(());
        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn start_session_success_not_discarded_by_racing_cancel() {
        let sock = temp_sock_path("start-session-commit");
        let (start_seen_tx, start_seen_rx) = mpsc::channel::<()>();

        let server = spawn_mock_server(&sock, move |listener| {
            let mut stream = accept_timeout(&listener, TIMEOUT).expect("accept");
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "rosa"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("expected StartSession, got: {other:?}"),
            }
            // Write Success BEFORE signaling the test to fire cancel(), so Response::read_from
            // decodes Ok(Response::Success) even if cancel_gen advances before post-check.
            Response::Success.write_to(&mut stream).unwrap();
            let _ = start_seen_tx.send(());
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit("rosa".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "rosa".into()
            }
        );
        start_seen_rx.recv_timeout(TIMEOUT).unwrap();
        client.cancel();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn start_session_unexpected_auth_message_reconnects_and_cancels() {
        let sock = temp_sock_path("start-session-auth-msg");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut s1, _) = listener.accept().unwrap();
            match Request::read_from(&mut s1).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "sam"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut s1).unwrap();
            match Request::read_from(&mut s1).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Info,
                auth_message: "unexpected".into(),
            }
            .write_to(&mut s1)
            .unwrap();

            // Worker reconnects, sends CancelSession, then accepts next login.
            let (mut s2, _) = listener.accept().unwrap();
            match Request::read_from(&mut s2).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession on s2, got: {other:?}"),
            }
            Response::Success.write_to(&mut s2).unwrap();
            match Request::read_from(&mut s2).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "sam"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut s2).unwrap();
            match Request::read_from(&mut s2).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut s2).unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit("sam".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "sam".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Error("unexpected auth message in StartSession reply".into())
        );

        client
            .submit("sam".into(), secret("pw"), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "sam".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn cancel_during_auth_error_cleanup_still_sends_cancel_session() {
        let sock = temp_sock_path("cancel-during-auth-cleanup");
        let cancel_seen = Arc::new(AtomicBool::new(false));
        let cancel_seen_srv = Arc::clone(&cancel_seen);
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server = spawn_mock_server(&sock, move |listener| {
            let mut s1 = accept_timeout(&listener, TIMEOUT).expect("accept s1");
            match Request::read_from(&mut s1).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "tina"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Error {
                error_type: ErrorType::AuthError,
                description: "bad password".into(),
            }
            .write_to(&mut s1)
            .unwrap();

            // Either s1 receives CancelSession directly (if cancel raced after write) or s2
            // receives it from the queued Idle Cancel because session_dirty stayed true. Keep
            // listener alive until the client finishes, because cancel() may also interrupt s1
            // right after s1 wrote Success and trigger a second CancelSession on s2.
            if let Ok(Request::CancelSession) = Request::read_from(&mut s1) {
                cancel_seen_srv.store(true, Ordering::SeqCst);
                let _ = Response::Success.write_to(&mut s1);
            }
            let _ = listener.set_nonblocking(true);
            let deadline = std::time::Instant::now() + TIMEOUT;
            while done_rx.try_recv().is_err() && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut s2, _)) => {
                        let _ = s2.set_nonblocking(false);
                        let _ = s2.set_read_timeout(Some(TIMEOUT));
                        let _ = s2.set_write_timeout(Some(TIMEOUT));
                        if let Ok(Request::CancelSession) = Request::read_from(&mut s2) {
                            cancel_seen_srv.store(true, Ordering::SeqCst);
                            let _ = Response::Success.write_to(&mut s2);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .submit(
                "tina".into(),
                secret("wrong"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthFailed("bad password".into())
        );
        client.cancel();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Cancelled
        );

        let _ = done_tx.send(());
        drop(client);
        server.join().unwrap();
        assert!(
            cancel_seen.load(Ordering::SeqCst),
            "CancelSession must still be sent even when cancel() races post-AuthError cleanup"
        );
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn switch_user_in_eager_mode_cancels_previous_session() {
        let sock = temp_sock_path("eager-switch-user");
        let server = spawn_mock_server(&sock, |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "leo"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password for leo:".into(),
            }
            .write_to(&mut stream)
            .unwrap();

            // Switching to "mia" must cancel leo's open session first.
            match Request::read_from(&mut stream).unwrap() {
                Request::CancelSession => {}
                other => panic!("expected CancelSession, got: {other:?}"),
            }
            Response::Success.write_to(&mut stream).unwrap();

            match Request::read_from(&mut stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "mia"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password for mia:".into(),
            }
            .write_to(&mut stream)
            .unwrap();
        });

        let client = GreetdClient::connect_with_policy(sock.clone(), fast_policy(3), None);
        client
            .start_eager("leo".into(), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password for leo:".into(),
            }
        );

        client
            .start_eager("mia".into(), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password for mia:".into(),
            }
        );

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_dir_all(sock.parent().unwrap());
    }

    #[test]
    fn mock_backend_handles_preview_flow() {
        let client = GreetdClient::mock_with_config(
            MockGreetdConfig {
                delay: Duration::from_millis(10),
                fail_password: "wrong".into(),
            },
            None,
        );

        client
            .submit(
                "demo".into(),
                secret("wrong"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthFailed("Authentication failed".into())
        );

        client
            .submit(
                "demo".into(),
                secret("preview"),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::AuthSucceeded {
                username: "demo".into()
            }
        );
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::SessionStarted
        );
    }

    #[test]
    fn mock_backend_supports_eager_and_in_flight_cancel() {
        let client = GreetdClient::mock_with_config(
            MockGreetdConfig {
                delay: Duration::from_secs(5),
                fail_password: "wrong".into(),
            },
            None,
        );

        client
            .start_eager("demo".into(), vec!["swayward".into()], vec![])
            .unwrap();
        assert_eq!(
            client.recv_timeout(TIMEOUT).unwrap(),
            GreetdEvent::Prompt {
                secret: true,
                message: "Password: ".into(),
            }
        );

        client
            .answer(
                AuthResponse::Secret(secret("preview")),
                vec!["swayward".into()],
                vec![],
            )
            .unwrap();
        // Synchronize on MockWorker entering verify() instead of sleeping.
        assert!(
            client.wait_in_flight(TIMEOUT),
            "mock worker did not enter verify()"
        );
        client.cancel();
        assert_eq!(
            client.recv_timeout(Duration::from_millis(500)).unwrap(),
            GreetdEvent::Cancelled
        );
    }
}
