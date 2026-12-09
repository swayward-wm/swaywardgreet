//! `greetd` IPC worker thread, auth state machine, and `--preview` mock backend.

use std::env;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use greetd_ipc::codec::SyncCodec;
use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use swayward_ui::secret::SecretBuf;
use zeroize::Zeroize as _;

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
    /// Answer an active [`GreetdEvent::Prompt`] and supply the currently selected session.
    Answer {
        response: AuthResponse,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Update the selected session command/env for an already-open eager session.
    SetSession {
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    /// Cancel any active session (between requests via `CancelSession`, or in-flight via socket
    /// shutdown + reconnect).
    Cancel,
    /// Stop the worker thread cleanly.
    Shutdown,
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
    cancel_requested: bool,
    shutdown: bool,
    active_stream: Option<UnixStream>,
}

impl SharedControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(ControlState {
                in_flight: false,
                cancel_requested: false,
                shutdown: false,
                active_stream: None,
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
#[allow(dead_code)]
pub struct GreetdClient {
    cmd_tx: Sender<GreetdCommand>,
    event_rx: Receiver<GreetdEvent>,
    control: Arc<SharedControl>,
    worker: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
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
    /// so in-flight requests are unblocked immediately.
    pub fn send(&self, cmd: GreetdCommand) -> Result<(), SendError<GreetdCommand>> {
        if matches!(cmd, GreetdCommand::Cancel) {
            self.cancel();
            return Ok(());
        }
        self.cmd_tx.send(cmd)
    }

    /// Lazy-mode submit helper.
    pub fn submit(
        &self,
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.cmd_tx.send(GreetdCommand::Submit {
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
        self.cmd_tx.send(GreetdCommand::StartEager {
            username,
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
        self.cmd_tx.send(GreetdCommand::Answer {
            response,
            session_cmd,
            session_env,
        })
    }

    /// Update the selected session for an open eager session.
    pub fn set_session(
        &self,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    ) -> Result<(), SendError<GreetdCommand>> {
        self.cmd_tx.send(GreetdCommand::SetSession {
            session_cmd,
            session_env,
        })
    }

    /// Cancel an active or in-flight authentication request.
    ///
    /// If the worker is currently blocked in socket I/O, shuts down the socket fd so `read()`
    /// returns immediately; otherwise queues a between-request `CancelSession`.
    pub fn cancel(&self) {
        let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.in_flight {
            guard.cancel_requested = true;
            if let Some(ref stream) = guard.active_stream {
                let _ = stream.shutdown(Shutdown::Both);
            }
            drop(guard);
            self.control.cv.notify_all();
            return;
        }
        drop(guard);
        let _ = self.cmd_tx.send(GreetdCommand::Cancel);
    }

    /// Non-blocking poll for the next [`GreetdEvent`].
    pub fn try_recv(&self) -> Result<GreetdEvent, TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Blocking receive with timeout (primarily for tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<GreetdEvent, RecvTimeoutError> {
        self.event_rx.recv_timeout(timeout)
    }

    /// Access the underlying event receiver.
    pub fn events(&self) -> &Receiver<GreetdEvent> {
        &self.event_rx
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
        }
        self.control.cv.notify_all();
        let _ = self.cmd_tx.send(GreetdCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Active session metadata while the worker is waiting for user input after an `AuthMessage`.
struct SessionContext {
    username: String,
    session_cmd: Vec<String>,
    session_env: Vec<String>,
}

enum WorkerState {
    Idle,
    WaitingForPrompt(SessionContext),
}

enum RoundTrip {
    Response(Response),
    Cancelled,
    IoError(String),
    Fatal,
}

fn clear_secret(slot: &mut Option<SecretBuf>) {
    if let Some(mut buf) = slot.take() {
        buf.clear();
    }
}

struct IpcWorker {
    socket_path: PathBuf,
    policy: ReconnectPolicy,
    cmd_rx: Receiver<GreetdCommand>,
    event_tx: Sender<GreetdEvent>,
    wake: Option<WakeCallback>,
    control: Arc<SharedControl>,
    stream: Option<UnixStream>,
    state: WorkerState,
    stopped: bool,
}

impl IpcWorker {
    fn new(
        socket_path: PathBuf,
        policy: ReconnectPolicy,
        cmd_rx: Receiver<GreetdCommand>,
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
            stopped: false,
        }
    }

    fn emit(&self, event: GreetdEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ref wake) = self.wake {
            wake();
        }
    }

    fn run(&mut self) {
        if !self.reconnect() {
            return;
        }

        while !self.stopped {
            let Ok(cmd) = self.cmd_rx.recv() else {
                break;
            };
            if self.control.is_shutdown() {
                break;
            }
            match cmd {
                GreetdCommand::Shutdown => break,
                GreetdCommand::Submit {
                    username,
                    mut secret,
                    session_cmd,
                    session_env,
                } => {
                    if matches!(self.state, WorkerState::WaitingForPrompt(_))
                        && !self.cancel_between_requests(false)
                    {
                        secret.clear();
                        break;
                    }
                    let ctx = SessionContext {
                        username: username.clone(),
                        session_cmd,
                        session_env,
                    };
                    self.start_session_flow(ctx, Some(secret));
                }
                GreetdCommand::StartEager {
                    username,
                    session_cmd,
                    session_env,
                } => {
                    if matches!(self.state, WorkerState::WaitingForPrompt(_))
                        && !self.cancel_between_requests(false)
                    {
                        break;
                    }
                    let ctx = SessionContext {
                        username,
                        session_cmd,
                        session_env,
                    };
                    self.start_session_flow(ctx, None);
                }
                GreetdCommand::Answer {
                    response,
                    session_cmd,
                    session_env,
                } => {
                    let prev = std::mem::replace(&mut self.state, WorkerState::Idle);
                    match prev {
                        WorkerState::WaitingForPrompt(mut ctx) => {
                            ctx.session_cmd = session_cmd;
                            ctx.session_env = session_env;
                            self.handle_answer(ctx, response);
                        }
                        WorkerState::Idle => {
                            if let AuthResponse::Secret(mut buf) = response {
                                buf.clear();
                            }
                            tracing::debug!("ignoring Answer while greetd worker is Idle");
                        }
                    }
                }
                GreetdCommand::SetSession {
                    session_cmd,
                    session_env,
                } => {
                    if let WorkerState::WaitingForPrompt(ref mut ctx) = self.state {
                        ctx.session_cmd = session_cmd;
                        ctx.session_env = session_env;
                    }
                }
                GreetdCommand::Cancel => {
                    if matches!(self.state, WorkerState::WaitingForPrompt(_)) {
                        self.cancel_between_requests(true);
                    } else {
                        self.emit(GreetdEvent::Cancelled);
                    }
                }
            }
        }
    }

    fn start_session_flow(&mut self, ctx: SessionContext, mut pending_secret: Option<SecretBuf>) {
        let req = Request::CreateSession {
            username: ctx.username.clone(),
        };
        tracing::debug!(user = %ctx.username, "greetd: CreateSession");
        match self.round_trip_plain(req) {
            RoundTrip::Response(resp) => self.drive_pam_loop(ctx, &mut pending_secret, resp),
            RoundTrip::Cancelled => {
                clear_secret(&mut pending_secret);
                self.handle_in_flight_cancel();
            }
            RoundTrip::IoError(err) => {
                clear_secret(&mut pending_secret);
                self.handle_io_error(err);
            }
            RoundTrip::Fatal => {
                clear_secret(&mut pending_secret);
            }
        }
        clear_secret(&mut pending_secret);
    }

    fn handle_answer(&mut self, ctx: SessionContext, response: AuthResponse) {
        let rt = match response {
            AuthResponse::Secret(secret) => {
                tracing::debug!("greetd: PostAuthMessageResponse (secret)");
                self.round_trip_secret(secret)
            }
            AuthResponse::Visible(text) => {
                tracing::debug!("greetd: PostAuthMessageResponse (visible)");
                self.round_trip_plain(Request::PostAuthMessageResponse {
                    response: Some(text),
                })
            }
        };

        let mut no_pending: Option<SecretBuf> = None;
        match rt {
            RoundTrip::Response(resp) => self.drive_pam_loop(ctx, &mut no_pending, resp),
            RoundTrip::Cancelled => self.handle_in_flight_cancel(),
            RoundTrip::IoError(err) => self.handle_io_error(err),
            RoundTrip::Fatal => {}
        }
    }

    fn drive_pam_loop(
        &mut self,
        ctx: SessionContext,
        pending_secret: &mut Option<SecretBuf>,
        mut response: Response,
    ) {
        loop {
            match response {
                Response::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message,
                } => {
                    if let Some(secret) = pending_secret.take() {
                        tracing::debug!("greetd: auto-answering Secret prompt");
                        match self.round_trip_secret(secret) {
                            RoundTrip::Response(next) => response = next,
                            RoundTrip::Cancelled => {
                                self.handle_in_flight_cancel();
                                return;
                            }
                            RoundTrip::IoError(err) => {
                                self.handle_io_error(err);
                                return;
                            }
                            RoundTrip::Fatal => return,
                        }
                    } else {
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
                    match self.round_trip_plain(Request::PostAuthMessageResponse { response: None })
                    {
                        RoundTrip::Response(next) => response = next,
                        RoundTrip::Cancelled => {
                            clear_secret(pending_secret);
                            self.handle_in_flight_cancel();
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
                    clear_secret(pending_secret);
                    self.emit(GreetdEvent::ErrorBanner(auth_message));
                    tracing::debug!("greetd: acking Error AuthMessage");
                    match self.round_trip_plain(Request::PostAuthMessageResponse { response: None })
                    {
                        RoundTrip::Response(next) => response = next,
                        RoundTrip::Cancelled => {
                            self.handle_in_flight_cancel();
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
                    self.emit(GreetdEvent::AuthSucceeded {
                        username: ctx.username,
                    });
                    tracing::debug!("greetd: StartSession");
                    let start_req = Request::StartSession {
                        cmd: ctx.session_cmd,
                        env: ctx.session_env,
                    };
                    match self.round_trip_plain(start_req) {
                        RoundTrip::Response(Response::Success) => {
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::SessionStarted);
                        }
                        RoundTrip::Response(Response::Error { description, .. }) => {
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::Error(description));
                        }
                        RoundTrip::Response(Response::AuthMessage { .. }) => {
                            self.stream = None;
                            self.state = WorkerState::Idle;
                            self.emit(GreetdEvent::Error(
                                "unexpected auth message in StartSession reply".to_owned(),
                            ));
                        }
                        RoundTrip::Cancelled => self.handle_in_flight_cancel(),
                        RoundTrip::IoError(err) => self.handle_io_error(err),
                        RoundTrip::Fatal => {}
                    }
                    return;
                }
                Response::Error {
                    error_type: ErrorType::AuthError,
                    description,
                } => {
                    clear_secret(pending_secret);
                    self.state = WorkerState::Idle;
                    self.emit(GreetdEvent::AuthFailed(description));
                    return;
                }
                Response::Error {
                    error_type: ErrorType::Error,
                    description,
                } => {
                    clear_secret(pending_secret);
                    self.state = WorkerState::Idle;
                    self.stream = None;
                    self.emit(GreetdEvent::Error(description));
                    return;
                }
            }
        }
    }

    /// Cancel an open session between requests by sending `CancelSession`.
    /// Returns `false` if the worker encountered a fatal reconnect failure and must stop.
    fn cancel_between_requests(&mut self, emit_event: bool) -> bool {
        self.state = WorkerState::Idle;
        tracing::debug!("greetd: CancelSession");
        match self.round_trip_plain(Request::CancelSession) {
            RoundTrip::Response(Response::Success) => {
                if emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                true
            }
            RoundTrip::Response(Response::Error { description, .. }) => {
                tracing::debug!(%description, "greetd: CancelSession returned error");
                if emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                true
            }
            RoundTrip::Response(Response::AuthMessage { .. }) => {
                self.stream = None;
                let ok = self.reconnect();
                if ok && emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                ok
            }
            RoundTrip::Cancelled => {
                let ok = self.reconnect();
                if ok && emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                ok
            }
            RoundTrip::IoError(err) => {
                tracing::debug!(%err, "greetd: CancelSession I/O error; reconnecting");
                let ok = self.reconnect();
                if ok && emit_event {
                    self.emit(GreetdEvent::Cancelled);
                }
                ok
            }
            RoundTrip::Fatal => false,
        }
    }

    fn handle_in_flight_cancel(&mut self) {
        self.state = WorkerState::Idle;
        self.stream = None;
        if self.control.is_shutdown() {
            self.stopped = true;
            return;
        }
        if self.reconnect() {
            self.emit(GreetdEvent::Cancelled);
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

    fn round_trip_plain(&mut self, req: Request) -> RoundTrip {
        if self.stream.is_none() && !self.reconnect() {
            return RoundTrip::Fatal;
        }
        self.do_round_trip(|stream| req.write_to(stream))
    }

    fn round_trip_secret(&mut self, mut secret: SecretBuf) -> RoundTrip {
        if self.stream.is_none() && !self.reconnect() {
            secret.clear();
            return RoundTrip::Fatal;
        }
        self.do_round_trip(|stream| {
            let mut req = Request::PostAuthMessageResponse {
                response: Some(secret.as_str().to_owned()),
            };
            let res = req.write_to(stream);
            // Zeroize both the temporary String and the SecretBuf immediately after write,
            // before blocking in read_from.
            if let Request::PostAuthMessageResponse {
                response: Some(ref mut s),
            } = req
            {
                s.zeroize();
            }
            secret.clear();
            res
        })
    }

    fn do_round_trip<F>(&mut self, write_fn: F) -> RoundTrip
    where
        F: FnOnce(&mut UnixStream) -> Result<(), greetd_ipc::codec::Error>,
    {
        let Some(ref mut stream) = self.stream else {
            return RoundTrip::IoError("not connected".to_owned());
        };

        {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return RoundTrip::Cancelled;
            }
            guard.in_flight = true;
            guard.cancel_requested = false;
            guard.active_stream = stream.try_clone().ok();
        }

        let io_res = write_fn(stream).and_then(|()| Response::read_from(stream));

        let (cancelled, shutdown) = {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight = false;
            guard.active_stream = None;
            (std::mem::take(&mut guard.cancel_requested), guard.shutdown)
        };

        if shutdown {
            self.stream = None;
            self.stopped = true;
            return RoundTrip::Cancelled;
        }
        if cancelled {
            self.stream = None;
            return RoundTrip::Cancelled;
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
                    self.stream = Some(stream);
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
    cmd_rx: Receiver<GreetdCommand>,
    event_tx: Sender<GreetdEvent>,
    wake: Option<WakeCallback>,
    control: Arc<SharedControl>,
    eager_user: Option<String>,
}

impl MockWorker {
    fn new(
        config: MockGreetdConfig,
        cmd_rx: Receiver<GreetdCommand>,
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
        }
    }

    fn emit(&self, event: GreetdEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ref wake) = self.wake {
            wake();
        }
    }

    fn run(&mut self) {
        while let Ok(cmd) = self.cmd_rx.recv() {
            if self.control.is_shutdown() {
                break;
            }
            match cmd {
                GreetdCommand::Shutdown => break,
                GreetdCommand::Submit {
                    username, secret, ..
                } => {
                    self.eager_user = None;
                    self.verify(username, secret);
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
                        AuthResponse::Secret(secret) => self.verify(username, secret),
                        AuthResponse::Visible(text) => {
                            let mut buf = SecretBuf::new();
                            buf.push_str(&text);
                            self.verify(username, buf);
                        }
                    }
                }
                GreetdCommand::SetSession { .. } => {}
                GreetdCommand::Cancel => {
                    self.eager_user = None;
                    self.emit(GreetdEvent::Cancelled);
                }
            }
        }
    }

    fn verify(&mut self, username: String, mut secret: SecretBuf) {
        let accepted = !secret.is_empty() && secret.as_str() != self.config.fail_password;
        secret.clear();

        if !self.config.delay.is_zero() {
            let mut guard = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return;
            }
            guard.in_flight = true;
            guard.cancel_requested = false;
            let (mut guard, _) = self
                .control
                .cv
                .wait_timeout_while(guard, self.config.delay, |s| {
                    !s.shutdown && !s.cancel_requested
                })
                .unwrap_or_else(|e| e.into_inner());
            guard.in_flight = false;
            let cancelled = std::mem::take(&mut guard.cancel_requested);
            let shutdown = guard.shutdown;
            drop(guard);

            if shutdown {
                return;
            }
            if cancelled {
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
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(3);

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
        assert_eq!(wake_count.load(Ordering::SeqCst), 2);

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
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

            // Next submit still works from Idle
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
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn in_flight_cancel_shuts_down_socket_and_reconnects() {
        let sock = temp_sock_path("cancel-in-flight");
        let stalled_barrier = Arc::new(Barrier::new(2));
        let server_barrier = Arc::clone(&stalled_barrier);

        let server = spawn_mock_server(&sock, move |listener| {
            // Connection 1: accept, read CreateSession, then stall without replying!
            let (mut stalled_stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut stalled_stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "heidi"),
                other => panic!("unexpected: {other:?}"),
            }
            // Signal test that worker is now blocked inside Response::read_from.
            server_barrier.wait();

            // Connection 2: worker reconnects after shutdown(Both) and succeeds.
            let (mut fresh_stream, _) = listener.accept().unwrap();
            match Request::read_from(&mut fresh_stream).unwrap() {
                Request::CreateSession { username } => assert_eq!(username, "ivan"),
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut fresh_stream).unwrap();
            match Request::read_from(&mut fresh_stream).unwrap() {
                Request::StartSession { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
            Response::Success.write_to(&mut fresh_stream).unwrap();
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

        // Wait until the server has read CreateSession and is stalling.
        stalled_barrier.wait();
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

        drop(client);
        server.join().unwrap();
        let _ = fs::remove_file(&sock);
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
        let _ = fs::remove_file(&sock);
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

            // Connection 2: worker must have dropped stream1 and reconnected for next submit
            let (mut stream2, _) = listener.accept().unwrap();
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
        // Give the mock worker a moment to enter its 5s delay, then cancel.
        thread::sleep(Duration::from_millis(20));
        client.cancel();
        assert_eq!(
            client.recv_timeout(Duration::from_millis(500)).unwrap(),
            GreetdEvent::Cancelled
        );
    }
}
