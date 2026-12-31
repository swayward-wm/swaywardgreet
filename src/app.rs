//! Complete `swaywardgreet` Wayland application over `calloop`, connecting
//! `swayward_ui::canvas::WidgetCanvas`, `src/ui/**`, `src/greetd.rs`, `src/config/**`,
//! `src/sessions.rs`, `src/users.rs`, `src/state_file.rs`, and `src/power.rs`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use calloop::channel::{self, Sender as ChannelSender};
use calloop::ping;
use calloop::signals::{Signal, Signals};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle, RegistrationToken};
use smithay::utils::Point;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::cursor_shape::CursorShapeManager;
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer, BTN_LEFT,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::WaylandSurface as _;
use smithay_client_toolkit::shm::slot::{Buffer as ShmBuffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use swayward_ui::animation::{Animation, Clock};
use swayward_ui::config::Animations;
use swayward_ui::egl::Gpu;
use swayward_ui::render;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface};
use wayland_client::{Connection, Proxy as _, QueueHandle};

use crate::cli::{Cli, ShellRole};
use crate::config::{Config, CustomSession, LoadError, PowerActionKind};
use crate::greetd::{AuthResponse, GreetdClient, GreetdEvent, WakeCallback};
use crate::power::{self, Outcome as PowerOutcome, PowerAction, SystemProbe};
use crate::scale;
use crate::sessions::{self, Session};
use crate::state_file::{self, PersistedState};
use crate::surface::{ActiveChange, ActiveOutputTracker, Images, OutputInfo, Role, Surface};
use crate::ui::layout::{CursorKind, HitTarget};
use crate::ui::state::HoverTarget;
use crate::ui::state::{power_action_from_kind, power_kind_from_action, GreeterState, KeyModifiers, UiAction};
use crate::users;

/// Redraw cadence while an animation is running (~60 Hz).
const ANIM_FRAME: Duration = Duration::from_millis(16);

/// Polling interval for config file mtime changes under `--preview`.
const PREVIEW_POLL: Duration = Duration::from_millis(500);

/// Default logical size for the `--preview` xdg window before the compositor configures one.
const DEFAULT_PREVIEW_SIZE: (i32, i32) = (1280, 800);

/// Resolved Wayland surface role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveShell {
    Layer,
    Xdg { fullscreen: bool },
}

/// Select the effective Wayland surface role from CLI flags and compositor globals.
///
/// - `--preview` always uses a normal `xdg-shell` window.
/// - `--shell layer` requires `zwlr_layer_shell_v1` (errors if absent).
/// - `--shell xdg` forces a fullscreen `xdg-shell` window.
/// - Default auto-selects `wlr-layer-shell-v1` if advertised, else fullscreen `xdg-shell`.
pub fn select_shell(
    requested: Option<ShellRole>,
    preview: bool,
    has_layer_shell: bool,
) -> anyhow::Result<EffectiveShell> {
    if preview {
        return Ok(EffectiveShell::Xdg { fullscreen: false });
    }
    match requested {
        Some(ShellRole::Layer) => {
            if has_layer_shell {
                Ok(EffectiveShell::Layer)
            } else {
                anyhow::bail!(
                    "--shell layer requested, but compositor does not advertise zwlr_layer_shell_v1"
                );
            }
        }
        Some(ShellRole::Xdg) => Ok(EffectiveShell::Xdg { fullscreen: true }),
        None => {
            if has_layer_shell {
                Ok(EffectiveShell::Layer)
            } else {
                Ok(EffectiveShell::Xdg { fullscreen: true })
            }
        }
    }
}

/// Result sent from a background power-action thread back to the calloop event loop.
struct PowerResult {
    action: PowerAction,
    outcome: Result<PowerOutcome, String>,
}

/// Whole-screen fade-in animation state.
struct FadeIn {
    clock: Clock,
    opacity: Option<Animation>,
    config: Animations,
}

impl FadeIn {
    fn new(config: Animations, no_fade_in: bool) -> Self {
        let mut f = Self {
            clock: Clock::default(),
            opacity: None,
            config,
        };
        if !no_fade_in {
            f.start();
        }
        f
    }

    fn start(&mut self) {
        self.clock.clear();
        let cfg = self.config.get(self.config.fade_in);
        if cfg.off {
            self.opacity = None;
            return;
        }
        let anim = Animation::new(self.clock.clone(), 0.0, 1.0, 0.0, cfg);
        if !anim.is_done() {
            self.opacity = Some(anim);
        }
    }

    fn set_config(&mut self, config: Animations) {
        self.config = config;
    }

    fn tick_clock(&mut self) {
        self.clock.clear();
    }

    fn clock(&self) -> &Clock {
        &self.clock
    }

    fn opacity(&self) -> f32 {
        self.opacity
            .as_ref()
            .map_or(1.0, |a| a.clamped_value().clamp(0.0, 1.0) as f32)
    }

    fn is_animating(&self) -> bool {
        self.opacity.as_ref().is_some_and(|a| !a.is_done())
    }
}

/// Preview config live-reload watcher state.
struct PreviewWatcher {
    config_path: PathBuf,
    files: Vec<PathBuf>,
    stamps: Vec<Option<SystemTime>>,
}

impl PreviewWatcher {
    fn new(config_path: PathBuf, files: Vec<PathBuf>) -> Self {
        let stamps = file_stamps(&files);
        Self {
            config_path,
            files,
            stamps,
        }
    }
}

fn file_stamps(files: &[PathBuf]) -> Vec<Option<SystemTime>> {
    files
        .iter()
        .map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
        .collect()
}

/// xkb's Control is real modifier bit 2.
const MOD_CONTROL: u32 = 1 << 2;

/// Whether Ctrl is held or latched (sticky keys), not locked.
fn ctrl_active(modifiers: Modifiers, raw: RawModifiers) -> bool {
    modifiers.ctrl && (raw.depressed | raw.latched) & MOD_CONTROL != 0
}

/// Per-keyboard XKB state and recency metadata used to choose which keyboard drives the UI's
/// `$LAYOUT` and caps/num-lock indicators.
#[derive(Default)]
struct KeyboardState {
    modifiers: Modifiers,
    ctrl: bool,
    layout: u32,
    layout_names: Vec<String>,
    /// Monotonic `App::input_clock` stamp of the last real input event from this keyboard (key
    /// press, or a modifier change that is not the compositor's post-enter sync).
    last_input: u64,
    /// Set on `wl_keyboard::enter` and cleared on the first `modifiers` event so the compositor's
    /// immediate post-enter modifier sync does not make an idle keyboard the active one.
    initial_modifiers_pending: bool,
    /// Surface currently holding this keyboard's focus, if any.
    focus: Option<wl_surface::WlSurface>,
}

/// The keyboard that most recently produced real input (key press, or a modifier change that is
/// not the post-enter sync) drives caps/num/layout; ties prefer one with a parsed keymap.
fn active_keyboard<'a>(
    keyboards: impl Iterator<Item = &'a KeyboardState>,
) -> Option<&'a KeyboardState> {
    keyboards.max_by_key(|k| (k.last_input, !k.layout_names.is_empty()))
}

/// Logical-pixel accumulation threshold for continuous (touchpad / high-res) vertical scroll
/// events before cycling a user or session pill by one step.
const CONTINUOUS_SCROLL_THRESHOLD: f64 = 15.0;

/// Convert a pointer vertical axis frame into discrete scroll steps (`-N..=N`).
///
/// Discrete wheel detents step immediately and clear any fractional accumulator. Continuous
/// deltas (touchpads where `discrete == 0`) accumulate until crossing
/// [`CONTINUOUS_SCROLL_THRESHOLD`], and `stop` resets the fractional remainder.
fn accumulate_scroll_steps(accum: &mut f64, discrete: i32, absolute: f64, stop: bool) -> i32 {
    if discrete != 0 {
        *accum = 0.0;
        return discrete;
    }
    let mut steps = 0;
    if absolute.is_finite() && absolute != 0.0 {
        *accum += absolute;
        while accum.abs() >= CONTINUOUS_SCROLL_THRESHOLD {
            let dir = if *accum > 0.0 { 1 } else { -1 };
            steps += dir;
            *accum -= f64::from(dir) * CONTINUOUS_SCROLL_THRESHOLD;
        }
    }
    if stop {
        *accum = 0.0;
    }
    steps
}

/// Client-side key repeater for BackSpace, Delete, and arrow keys.
#[derive(Default)]
struct Repeater {
    info: Option<(Duration, Duration)>,
    key: Option<(u32, RegistrationToken)>,
}

impl Repeater {
    fn set_info(&mut self, info: RepeatInfo) {
        self.info = match info {
            RepeatInfo::Repeat { rate, delay } => Some((
                Duration::from_millis(delay.into()),
                Duration::from_micros(1_000_000 / u64::from(rate.get())),
            )),
            RepeatInfo::Disable => None,
        };
    }

    fn start<D: 'static>(
        &mut self,
        handle: &LoopHandle<'static, D>,
        code: u32,
        mut tick: impl FnMut(&mut D) -> bool + 'static,
    ) {
        self.stop(handle);
        let Some((delay, gap)) = self.info else {
            return;
        };
        let token = handle.insert_source(Timer::from_duration(delay), move |_, _, data| {
            if tick(data) {
                TimeoutAction::ToDuration(gap)
            } else {
                TimeoutAction::Drop
            }
        });
        if let Ok(token) = token {
            self.key = Some((code, token));
        }
    }

    fn release<D: 'static>(&mut self, handle: &LoopHandle<'static, D>, code: u32) {
        if self.key.as_ref().is_some_and(|(held, _)| *held == code) {
            self.stop(handle);
        }
    }

    fn stop<D: 'static>(&mut self, handle: &LoopHandle<'static, D>) {
        if let Some((_, token)) = self.key.take() {
            handle.remove(token);
        }
    }
}

/// Keys that repeat while held (deletion and navigation arrows).
fn repeats(keysym: Keysym) -> bool {
    matches!(
        keysym,
        Keysym::BackSpace
            | Keysym::Delete
            | Keysym::Left
            | Keysym::Right
            | Keysym::Up
            | Keysym::Down
    )
}

/// Pointer handle supporting both `wp-cursor-shape-v1` and `wl_cursor_theme` fallback.
enum PointerDevice {
    /// Preferred: `ThemedPointer` uses `wp-cursor-shape-v1` when advertised and automatically
    /// falls back to `wl_cursor_theme` over `wl_shm` when absent.
    Themed(ThemedPointer),
    /// Fallback when `wl_shm` is unavailable.
    Plain {
        pointer: wl_pointer::WlPointer,
        cursor_shape: Option<WpCursorShapeDeviceV1>,
    },
}

impl PointerDevice {
    fn wl_pointer(&self) -> &wl_pointer::WlPointer {
        match self {
            Self::Themed(t) => t.pointer(),
            Self::Plain { pointer, .. } => pointer,
        }
    }

    fn release(self) {
        match self {
            Self::Themed(t) => drop(t),
            Self::Plain {
                pointer,
                cursor_shape,
            } => {
                if let Some(dev) = cursor_shape {
                    dev.destroy();
                }
                if pointer.version() >= 3 {
                    pointer.release();
                }
            }
        }
    }
}

/// Map our logical [`CursorKind`] to an xcursor / cursor-shape [`CursorIcon`].
fn cursor_kind_to_icon(kind: CursorKind) -> CursorIcon {
    match kind {
        CursorKind::Default => CursorIcon::Default,
        CursorKind::Pointer => CursorIcon::Pointer,
        CursorKind::Text => CursorIcon::Text,
    }
}

/// Built-in 16x16 ARGB8888 arrow cursor (hotspot `(1, 1)`) used as a last-resort fallback when
/// neither `wp-cursor-shape-v1` nor any system xcursor theme is available.
const FALLBACK_CURSOR_SIZE: i32 = 16;

fn render_fallback_arrow_argb8888(
) -> [u8; (FALLBACK_CURSOR_SIZE * FALLBACK_CURSOR_SIZE * 4) as usize] {
    #[rustfmt::skip]
    const BITMAP: [&[u8; 16]; 16] = [
        b"................",
        b".##.............",
        b".#*#............",
        b".#**#...........",
        b".#***#..........",
        b".#****#.........",
        b".#*****#........",
        b".#******#.......",
        b".#*******#......",
        b".#********#.....",
        b".#*****####.....",
        b".#**#**#........",
        b".#*#.#**#.......",
        b".##..#**#.......",
        b"......##........",
        b"................",
    ];
    let mut buf = [0u8; (FALLBACK_CURSOR_SIZE * FALLBACK_CURSOR_SIZE * 4) as usize];
    for (y, row) in BITMAP.iter().enumerate() {
        for (x, &ch) in row.iter().enumerate() {
            let px: [u8; 4] = match ch {
                // ARGB8888 little-endian: [B, G, R, A]
                b'#' => [0x00, 0x00, 0x00, 0xff],
                b'*' => [0xff, 0xff, 0xff, 0xff],
                _ => [0x00, 0x00, 0x00, 0x00],
            };
            let idx = (y * FALLBACK_CURSOR_SIZE as usize + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&px);
        }
    }
    buf
}

/// Per-seat input devices and pointer tracking state.
struct SeatInput {
    seat: wl_seat::WlSeat,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<PointerDevice>,
    keys: KeyboardState,
    repeat: Repeater,
    pointer_surface: Option<wl_surface::WlSurface>,
    pointer_pos: (f64, f64),
    pointer_enter_serial: Option<u32>,
    last_cursor_kind: Option<CursorKind>,
    fallback_cursor: Option<(SlotPool, ShmBuffer)>,
    scroll_accum_y: f64,
}

impl SeatInput {
    fn release_keyboard(&mut self, handle: &LoopHandle<'static, App>) {
        self.repeat.stop(handle);
        self.repeat = Repeater::default();
        if let Some(keyboard) = self.keyboard.take() {
            if keyboard.version() >= 3 {
                keyboard.release();
            }
        }
        self.keys = KeyboardState::default();
    }

    fn release_pointer(&mut self) {
        self.pointer_surface = None;
        self.pointer_enter_serial = None;
        self.last_cursor_kind = None;
        self.fallback_cursor = None;
        if let Some(pointer) = self.pointer.take() {
            pointer.release();
        }
    }
}

/// How to re-arm an eager session after a worker event, in increasing priority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Rearm {
    #[default]
    No,
    Backoff,
    Now,
}

/// Decides when to open an eager `greetd` session. Idle in lazy mode, where
/// [`GreeterState::eager_username`] is always `None`.
#[derive(Debug, Default)]
struct EagerSession {
    /// Consecutive failures without user input while re-arming (bounds the retry loop).
    failure_streak: u32,
    /// Scheduled backoff deadline to re-arm.
    rearm_at: Option<Instant>,
    /// Whether the user submitted anything since the last eager start.
    user_submitted: bool,
    /// Whether a session was requested since the last `cancel()`. A `Cancelled` event that arrives
    /// while this is set belongs to an earlier cancel and must not restart the session.
    requested: bool,
}

impl EagerSession {
    const MAX_FAILURES: u32 = 5;

    fn reset_backoff(&mut self) {
        self.failure_streak = 0;
        self.rearm_at = None;
    }

    /// Open a session for the current user, if eager mode is on and a user is chosen.
    fn start(&mut self, state: &GreeterState, greetd: &GreetdClient) {
        self.rearm_at = None;
        let Some(username) = state.eager_username() else {
            return;
        };
        let (cmd, env) = state
            .current_session()
            .map(|s| (s.cmd.clone(), s.env.clone()))
            .unwrap_or_default();
        self.user_submitted = false;
        self.requested = true;
        let _ = greetd.start_eager(username.to_owned(), cmd, env);
    }

    fn on_submit(&mut self) {
        self.reset_backoff();
        self.user_submitted = true;
        self.requested = true;
    }

    /// Cancel the current session. The resulting `Cancelled` event re-arms for whichever user is
    /// selected by then.
    fn cancel(&mut self, greetd: &GreetdClient) {
        self.reset_backoff();
        self.requested = false;
        greetd.cancel();
    }

    fn on_event(&mut self, event: &GreetdEvent) -> Rearm {
        match event {
            GreetdEvent::Prompt { .. } | GreetdEvent::AuthSucceeded { .. } => {
                self.reset_backoff();
                Rearm::No
            }
            GreetdEvent::AuthFailed(_) if self.user_submitted => {
                self.reset_backoff();
                Rearm::Now
            }
            GreetdEvent::Cancelled if self.requested => Rearm::No,
            GreetdEvent::Cancelled => {
                self.reset_backoff();
                Rearm::Now
            }
            // An AuthFailed nobody typed for (reader timeout, locked account) would fail again
            // at once, so it backs off like an error.
            GreetdEvent::AuthFailed(_) | GreetdEvent::Error(_) => Rearm::Backoff,
            GreetdEvent::Info(_)
            | GreetdEvent::ErrorBanner(_)
            | GreetdEvent::PrefillConsumed
            | GreetdEvent::SessionStarted
            | GreetdEvent::Fatal(_) => Rearm::No,
        }
    }

    /// Carry out the re-arm decided by [`Self::on_event`], once `state` has applied the events.
    fn rearm(&mut self, how: Rearm, state: &GreeterState, greetd: &GreetdClient, now: Instant) {
        match how {
            Rearm::Now => self.start(state, greetd),
            Rearm::Backoff
                if state.eager_username().is_some() && self.failure_streak < Self::MAX_FAILURES =>
            {
                let backoff = Duration::from_millis(200 * (1u64 << self.failure_streak.min(4)));
                self.failure_streak += 1;
                self.rearm_at = Some(now + backoff);
            }
            Rearm::Backoff | Rearm::No => {}
        }
    }
}

/// Forward the authentication part of a UI action to the worker. Other actions do nothing here.
fn dispatch_auth_action(
    action: UiAction,
    state: &mut GreeterState,
    greetd: &GreetdClient,
    eager: &mut EagerSession,
    eager_mode: bool,
) {
    let res = match action {
        UiAction::SubmitPassword {
            username,
            secret,
            session_cmd,
            session_env,
        } => {
            eager.on_submit();
            if eager_mode {
                greetd.prefill_secret(username, secret, session_cmd, session_env)
            } else {
                greetd.submit(username, secret, session_cmd, session_env)
            }
        }
        UiAction::SubmitAnswer {
            response,
            secret,
            session_cmd,
            session_env,
        } => {
            let answer = secret
                .map(AuthResponse::Secret)
                .or(response.map(AuthResponse::Visible));
            let Some(answer) = answer else { return };
            eager.on_submit();
            greetd.answer(answer, session_cmd, session_env)
        }
        UiAction::CancelAuth => {
            eager.cancel(greetd);
            return;
        }
        UiAction::UserChanged { username } => {
            tracing::debug!(user = %username, "user changed");
            eager.cancel(greetd);
            return;
        }
        UiAction::None | UiAction::Redraw | UiAction::RunPower(_) => return,
    };
    if let Err(err) = res {
        tracing::error!("greetd worker channel closed: {err}");
        state.error_banner = Some("greetd worker is unavailable".to_owned());
    }
}

/// Main `swaywardgreet` Wayland application state.
pub struct App {
    conn: Connection,
    handle: LoopHandle<'static, App>,
    registry: RegistryState,
    compositor: CompositorState,
    outputs: OutputState,
    seats: SeatState,
    shm: Option<Shm>,
    layer_shell: Option<LayerShell>,
    _xdg_shell: Option<XdgShell>,
    shell_mode: EffectiveShell,
    scales: Option<scale::Managers>,
    cursor_shape_manager: Option<CursorShapeManager>,

    surfaces: Vec<Surface>,
    active_output: ActiveOutputTracker,
    inputs: Vec<SeatInput>,
    input_clock: u64,

    gpu: Gpu,
    config: Config,
    images: Images,
    state: GreeterState,
    fade: FadeIn,

    greetd: GreetdClient,
    power_tx: ChannelSender<PowerResult>,
    state_dir: PathBuf,
    preview: bool,
    preview_watcher: Option<PreviewWatcher>,

    /// Single unified calloop timer for state deadlines, animations, and clock minute ticks.
    timer: Option<RegistrationToken>,
    eager: EagerSession,
    /// Set when the event loop should exit.
    exit: Option<ExitCode>,
}

/// Prevent core dumps or same-uid ptrace from exposing passwords in memory.
fn harden_process() {
    let zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain syscalls with valid arguments.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::setrlimit(libc::RLIMIT_CORE, &zero);
    }
}

/// Convert config [`CustomSession`] entries into [`Session`]s.
pub(crate) fn custom_sessions_from_config(custom: &[CustomSession]) -> Vec<Session> {
    custom
        .iter()
        .map(|c| {
            let mut env = vec!["XDG_SESSION_TYPE=wayland".to_owned()];
            if let Some(first) = c.desktop_names.first() {
                env.push(format!("XDG_SESSION_DESKTOP={first}"));
                env.push(format!("XDG_CURRENT_DESKTOP={}", c.desktop_names.join(":")));
            }
            Session {
                id: c.id.clone(),
                name: c.name.clone(),
                cmd: c.exec.clone(),
                env,
                desktop_names: c.desktop_names.clone(),
            }
        })
        .collect()
}

/// Resolve visible [`PowerAction`]s from config, gating `reboot-to-firmware` on EFI + logind
/// support (unless an explicit command override is configured).
fn resolve_power_actions(config: &Config) -> Vec<PowerAction> {
    let probe = SystemProbe;
    config
        .power
        .actions
        .iter()
        .copied()
        .filter(|&kind| {
            if kind == PowerActionKind::RebootToFirmware {
                let has_override = config
                    .power
                    .overrides
                    .get(&kind)
                    .and_then(|o| o.command.as_ref())
                    .is_some();
                power::firmware_reboot_visible(&probe, has_override)
            } else {
                true
            }
        })
        .map(power_action_from_kind)
        .collect()
}

/// Load config from `path`, falling back to built-in defaults plus an error banner on failure,
/// and returning the list of files to watch for `--preview` live reload.
fn load_config_with_files(path: &Path) -> (Config, Option<String>, Vec<PathBuf>) {
    match Config::load(path) {
        Ok(parsed) => {
            for w in &parsed.warnings {
                tracing::warn!("{w}");
            }
            (parsed.config, None, parsed.includes)
        }
        Err(LoadError::Read { err, .. }) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!("no config at {path:?}; using the built-in defaults");
            (Config::default(), None, vec![path.to_owned()])
        }
        Err(err) => {
            let banner = err.banner();
            tracing::error!("{banner}");
            (Config::default(), Some(banner), vec![path.to_owned()])
        }
    }
}

/// Current local wall-clock `(hour, minute)` and duration until the next minute boundary.
fn local_time_and_next_minute() -> ((u32, u32), Duration) {
    // SAFETY: `time` and `localtime_r` operate on local stack structs.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return ((0, 0), Duration::from_secs(60));
        }
        let hour = tm.tm_hour.clamp(0, 23) as u32;
        let min = tm.tm_min.clamp(0, 59) as u32;
        let sec = tm.tm_sec.clamp(0, 59) as u64;
        ((hour, min), Duration::from_secs(60 - sec))
    }
}

fn setup_gpu(
    conn: &Connection,
    compositor: &CompositorState,
    qh: &QueueHandle<App>,
) -> anyhow::Result<Gpu> {
    let mut gpu = Gpu::new(conn).context("failed to initialize EGL / GLES renderer")?;
    // CRITICAL: initialize shared shaders, rounded-box shapes, and borders right after Gpu::new.
    render::init(&mut gpu.renderer);
    let scratch = compositor.create_surface(qh);
    let checked = gpu.check_surface(&scratch);
    scratch.destroy();
    checked.context("EGL surface probe failed")?;
    Ok(gpu)
}

/// Process a single [`GreetdEvent`] against `state`, persisting `state.kdl` on `AuthSucceeded`
/// (unless `preview` is true), returning `Some(ExitCode::SUCCESS)` on `SessionStarted`, and
/// returning `Some(ExitCode::FAILURE)` on `Fatal` so greetd/the wrapper restarts the greeter.
pub fn process_greetd_event(
    event: GreetdEvent,
    state: &mut GreeterState,
    config: &Config,
    state_dir: &Path,
    preview: bool,
    now: Instant,
) -> (bool, Option<ExitCode>) {
    match event {
        GreetdEvent::AuthSucceeded { ref username } => {
            if !preview {
                let persisted = PersistedState {
                    last_user: config.user.remember_last.then(|| username.clone()),
                    last_session: config
                        .session
                        .remember_last
                        .then(|| state.current_session().map(|s| s.id.clone()))
                        .flatten(),
                };
                state_file::save(state_dir, &persisted);
            }
            let redraw = state.on_greetd_event(event, now);
            (redraw, None)
        }
        GreetdEvent::SessionStarted => {
            let _ = state.on_greetd_event(event, now);
            (false, Some(ExitCode::SUCCESS))
        }
        GreetdEvent::Fatal(ref msg) => {
            tracing::error!("fatal greetd error, exiting: {msg}");
            let redraw = state.on_greetd_event(event, now);
            (redraw, Some(ExitCode::FAILURE))
        }
        other => {
            let redraw = state.on_greetd_event(other, now);
            (redraw, None)
        }
    }
}

/// Entry point for running the Wayland greeter application.
pub fn run(cli: &Cli) -> ExitCode {
    harden_process();
    match run_inner(cli) {
        Ok(code) => code,
        Err(err) => {
            tracing::error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Block `SIGINT` and `SIGTERM` via `calloop::signals::Signals` before any worker or Mesa thread
/// is spawned so every child thread inherits the blocked signal mask and signals are delivered
/// solely to the calloop event loop.
fn setup_signals() -> anyhow::Result<Signals> {
    Signals::new(&[Signal::SIGINT, Signal::SIGTERM]).context("signal handler")
}

fn run_inner(cli: &Cli) -> anyhow::Result<ExitCode> {
    // CRITICAL: install signal mask BEFORE spawning any thread (Mesa EGL/GLES, greetd worker,
    // power-action threads) so SIGINT/SIGTERM are never delivered to an unmasked worker thread.
    let signals = setup_signals()?;

    let (config, config_banner, watched_files) = load_config_with_files(&cli.config);

    let discovered_users = users::discover(config.user.show_users);
    let custom_sessions = custom_sessions_from_config(&config.session.custom_sessions);
    let wayland_dirs = config.session.effective_wayland_dirs();
    let discovered_sessions = sessions::discover(&wayland_dirs, &custom_sessions);
    let power_actions = resolve_power_actions(&config);
    let persisted = if cli.preview {
        PersistedState::default()
    } else {
        state_file::load(&cli.state_dir)
    };

    let state = GreeterState::new(
        &config,
        &persisted,
        discovered_users,
        discovered_sessions,
        power_actions,
        config_banner,
    );

    if let Some(display) = &cli.display {
        // SAFETY: still single-threaded before spawning worker threads.
        unsafe { std::env::set_var("WAYLAND_DISPLAY", display) };
    }
    let conn = Connection::connect_to_env().with_context(|| {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| "unset".to_owned());
        format!(
            "error connecting to the Wayland display ($WAYLAND_DISPLAY: {}, $XDG_RUNTIME_DIR: {}); \
             run inside a Wayland session, set WAYLAND_DISPLAY, or pass --display NAME",
            var("WAYLAND_DISPLAY"),
            var("XDG_RUNTIME_DIR"),
        )
    })?;
    let (globals, queue) = registry_queue_init(&conn).context("error reading Wayland globals")?;
    let qh: QueueHandle<App> = queue.handle();

    let mut event_loop = EventLoop::<App>::try_new().context("failed to create calloop")?;
    let handle = event_loop.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor is missing")?;
    let layer_shell = LayerShell::bind(&globals, &qh).ok();
    let shell_mode = select_shell(cli.shell, cli.preview, layer_shell.is_some())?;
    let (layer_shell, xdg_shell) = match shell_mode {
        EffectiveShell::Layer => (layer_shell, None),
        EffectiveShell::Xdg { .. } => {
            let xdg = XdgShell::bind(&globals, &qh)
                .context("xdg-shell is missing; required for xdg/preview mode")?;
            (None, Some(xdg))
        }
    };

    let gpu = setup_gpu(&conn, &compositor, &qh)?;
    let images = Images::load_all(&config.widgets);

    // Wake calloop immediately when the greetd worker emits an event.
    let (greetd_ping, greetd_ping_source) = ping::make_ping().context("calloop ping")?;
    handle
        .insert_source(greetd_ping_source, |_, _, app| {
            app.drain_greetd_events();
        })
        .map_err(|e| anyhow::anyhow!("insert greetd ping source: {}", e.error))?;
    let wake: WakeCallback = Box::new(move || greetd_ping.ping());

    let greetd = if cli.preview {
        GreetdClient::mock(Some(wake))
    } else {
        GreetdClient::connect_env(Some(wake))
            .context("failed to connect to greetd ($GREETD_SOCK)")?
    };

    // Background power-action result channel.
    let (power_tx, power_rx) = channel::channel::<PowerResult>();
    handle
        .insert_source(power_rx, |event, _, app| {
            if let channel::Event::Msg(res) = event {
                app.on_power_result(res);
            }
        })
        .map_err(|e| anyhow::anyhow!("insert power channel: {}", e.error))?;

    // Clean exit on SIGINT / SIGTERM (signals were already blocked before spawning any thread).
    let preview_flag = cli.preview;
    handle
        .insert_source(signals, move |event, _, app| {
            tracing::info!("received {:?}; exiting", event.signal());
            app.exit = Some(if preview_flag {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        })
        .map_err(|e| anyhow::anyhow!("insert signals source: {}", e.error))?;

    let fade = FadeIn::new(config.animations, cli.no_fade_in);
    let preview_watcher = cli
        .preview
        .then(|| PreviewWatcher::new(cli.config.clone(), watched_files));

    let mut app = App {
        conn: conn.clone(),
        handle: handle.clone(),
        registry: RegistryState::new(&globals),
        compositor,
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        shm: Shm::bind(&globals, &qh).ok(),
        layer_shell,
        _xdg_shell: xdg_shell,
        shell_mode,
        scales: scale::Managers::bind(&globals, &qh),
        cursor_shape_manager: CursorShapeManager::bind(&globals, &qh).ok(),
        surfaces: Vec::new(),
        active_output: ActiveOutputTracker::new(),
        inputs: Vec::new(),
        input_clock: 0,
        gpu,
        config,
        images,
        state,
        fade,
        greetd,
        power_tx,
        state_dir: cli.state_dir.clone(),
        preview: cli.preview,
        preview_watcher,
        timer: None,
        eager: EagerSession::default(),
        exit: None,
    };

    WaylandSource::new(conn.clone(), queue)
        .insert(handle.clone())
        .map_err(|e| anyhow::anyhow!("insert WaylandSource: {}", e.error))?;

    // Initial roundtrip so outputs (names/descriptions/scales) and seats are known.
    dispatch(&mut event_loop, &mut app, Some(Duration::ZERO))?;
    conn.roundtrip().context("Wayland initial roundtrip")?;
    dispatch(&mut event_loop, &mut app, Some(Duration::ZERO))?;

    // Create surfaces according to the selected role.
    match app.shell_mode {
        EffectiveShell::Layer => {
            let outputs: Vec<wl_output::WlOutput> = app.outputs.outputs().collect();
            for output in outputs {
                app.add_layer_surface(&qh, output);
            }
        }
        EffectiveShell::Xdg { fullscreen } => {
            app.create_xdg_surface(&qh, fullscreen, cli.preview_output.clone());
        }
    }

    // Eager greetd session creation (opt-in for fingerprint/smartcard-first PAM stacks).
    app.eager.start(&app.state, &app.greetd);

    // Under `--preview`, poll watched config files for live reload.
    if app.preview_watcher.is_some() {
        handle
            .insert_source(Timer::from_duration(PREVIEW_POLL), |_, _, app| {
                app.poll_preview_config();
                TimeoutAction::ToDuration(PREVIEW_POLL)
            })
            .map_err(|e| anyhow::anyhow!("insert preview poll timer: {}", e.error))?;
    }

    app.reschedule_timer();

    while app.exit.is_none() {
        dispatch(&mut event_loop, &mut app, None)?;
    }

    Ok(app.exit.unwrap_or(ExitCode::FAILURE))
}

fn dispatch(
    event_loop: &mut EventLoop<'static, App>,
    app: &mut App,
    timeout: Option<Duration>,
) -> anyhow::Result<()> {
    event_loop.dispatch(timeout, app)?;
    if let Some(err) = app.conn.protocol_error() {
        anyhow::bail!("Wayland protocol error: {err}");
    }
    Ok(())
}

impl App {
    fn output_info(&self, output: &wl_output::WlOutput) -> OutputInfo {
        self.outputs
            .info(output)
            .map(|info| OutputInfo {
                name: info.name,
                description: info.description,
            })
            .unwrap_or_default()
    }

    fn add_layer_surface(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let Some(layer_shell) = &self.layer_shell else {
            return;
        };
        if self.surfaces.iter().any(|s| s.output() == Some(&output)) {
            return;
        }
        let wl_surface = self.compositor.create_surface(qh);
        let layer_surface = layer_shell.create_layer_surface(
            qh,
            wl_surface,
            Layer::Overlay,
            Some("swaywardgreet"),
            Some(&output),
        );
        layer_surface.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_size(0, 0);

        let mut surface = Surface::new(Role::Layer {
            layer_surface,
            output,
        });
        surface.fractional = self
            .scales
            .as_ref()
            .map(|m| m.attach(surface.wl_surface(), qh));

        let id = surface.surface_id();
        let active_change = self.active_output.add(id);
        let is_active = self.active_output.is_active(id);
        surface.keyboard_exclusive = is_active;
        if let Role::Layer {
            ref layer_surface, ..
        } = surface.role
        {
            layer_surface.set_keyboard_interactivity(if is_active {
                KeyboardInteractivity::Exclusive
            } else {
                KeyboardInteractivity::None
            });
            layer_surface.commit();
        }
        self.surfaces.push(surface);
        if active_change.is_some() {
            self.apply_active_change(active_change);
        }
    }

    fn create_xdg_surface(
        &mut self,
        qh: &QueueHandle<Self>,
        fullscreen: bool,
        preview_output: Option<String>,
    ) {
        let Some(xdg) = &self._xdg_shell else {
            return;
        };
        let wl_surface = self.compositor.create_surface(qh);
        let window = xdg.create_window(wl_surface, WindowDecorations::ServerDefault, qh);
        if self.preview {
            window.set_title("swaywardgreet preview");
            window.set_app_id("swaywardgreet-preview");
        } else {
            window.set_title("swaywardgreet");
            window.set_app_id("swaywardgreet");
        }
        if fullscreen {
            window.set_fullscreen(None);
        }
        window.commit();

        let info = OutputInfo {
            name: preview_output,
            description: None,
        };
        let mut surface = Surface::new(Role::Xdg { window, info });
        surface.fractional = self
            .scales
            .as_ref()
            .map(|m| m.attach(surface.wl_surface(), qh));
        surface.canvas.size = DEFAULT_PREVIEW_SIZE.into();
        let id = surface.surface_id();
        self.active_output.add(id);
        self.surfaces.push(surface);
    }

    /// Apply a change in `active_output` by updating `KeyboardInteractivity` on affected layer
    /// surfaces (committing both old and new) and redrawing all outputs.
    fn apply_active_change(&mut self, change: Option<ActiveChange>) {
        let Some(change) = change else {
            return;
        };
        if let Some(prev_id) = change.previous {
            if let Some(s) = self.surfaces.iter_mut().find(|s| s.surface_id() == prev_id) {
                s.set_keyboard_exclusive(false);
            }
        }
        if let Some(curr_id) = change.current {
            if let Some(s) = self.surfaces.iter_mut().find(|s| s.surface_id() == curr_id) {
                s.set_keyboard_exclusive(true);
            }
        }
        self.draw_all();
        // e2e sync marker (tests/e2e/test_greeter.py); keep in sync.
        tracing::debug!(
            "active output changed: prev={:?} curr={:?}",
            change.previous,
            change.current
        );
    }

    fn remove_surface_by_id(&mut self, id: u32) {
        // Drop Surface first so EGLSurface/viewport drop before wl_surface.
        self.surfaces.retain(|s| s.surface_id() != id);
        let change = self.active_output.remove(id);
        if change.is_some() {
            self.apply_active_change(change);
        }
    }

    /// Update a surface's preferred scale (called by `scale::ScaleData` or `CompositorHandler`).
    pub fn set_scale(&mut self, surface: &wl_surface::WlSurface, scale: f64) {
        let Some(index) = self.surfaces.iter().position(|s| s.wl_surface() == surface) else {
            return;
        };
        let s = &mut self.surfaces[index];
        s.scale_known = true;
        if (s.canvas.scale - scale).abs() > f64::EPSILON {
            s.canvas.scale = scale;
            if s.configured {
                self.reconfigure(index);
            }
        }
    }

    fn reconfigure(&mut self, index: usize) {
        if !self.surfaces[index].configured {
            return;
        }
        let info = match &self.surfaces[index].role {
            Role::Layer { output, .. } => self.output_info(output),
            Role::Xdg { info, .. } => info.clone(),
        };
        let surface = &mut self.surfaces[index];
        surface.layout(&self.config, &info);
        if let Err(err) = surface.ensure_egl(Some(&self.gpu)) {
            tracing::error!("cannot create EGL surface for output: {err:#}");
            return;
        }
        self.draw_surface(index);
        self.reschedule_timer();
    }

    fn draw_surface(&mut self, index: usize) {
        if self.exit.is_some() {
            return;
        }
        self.fade.tick_clock();
        let (time, _) = local_time_and_next_minute();
        let active = self
            .active_output
            .is_active(self.surfaces[index].surface_id());
        let opacity = self.fade.opacity();
        let clock = self.fade.clock();
        match self.surfaces[index].draw(
            &mut self.gpu,
            &self.config,
            &self.images,
            &self.state,
            clock,
            opacity,
            time,
            active,
        ) {
            Ok(true) => {
                // e2e sync marker (tests/e2e/conftest.py); keep in sync.
                tracing::debug!(
                    "surface frame swapped: id={}",
                    self.surfaces[index].surface_id()
                );
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!("error drawing surface: {err:#}");
            }
        }
    }

    fn draw_all(&mut self) {
        if self.exit.is_some() {
            return;
        }
        self.fade.tick_clock();
        let (time, _) = local_time_and_next_minute();
        let opacity = self.fade.opacity();
        let clock = self.fade.clock();
        for surface in &mut self.surfaces {
            let active = self.active_output.is_active(surface.surface_id());
            match surface.draw(
                &mut self.gpu,
                &self.config,
                &self.images,
                &self.state,
                clock,
                opacity,
                time,
                active,
            ) {
                Ok(true) => {
                    // e2e sync marker (tests/e2e/conftest.py); keep in sync.
                    tracing::debug!("surface frame swapped: id={}", surface.surface_id());
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!("error drawing surface: {err:#}");
                }
            }
        }
        self.reschedule_timer();
    }

    fn needs_anim_frames(&self) -> bool {
        self.fade.is_animating()
            || self
                .surfaces
                .iter()
                .any(|s| s.canvas.has_active_animations())
    }

    /// Schedule a single unified calloop timer for the earliest deadline among:
    /// - active animations (fade-in / widget animations at 60 Hz),
    /// - `GreeterState::next_deadline()` (power confirm, input idle, auth fail, clear input),
    /// - `WidgetCanvas::next_wake()` (input-field fade-out timer),
    /// - next wall-clock minute boundary (for `$TIME` / `$TIME12`).
    fn reschedule_timer(&mut self) {
        if let Some(token) = self.timer.take() {
            self.handle.remove(token);
        }
        if self.exit.is_some() {
            return;
        }
        let now = Instant::now();
        let (_, to_next_min) = local_time_and_next_minute();
        let mut delay = to_next_min;

        if self.needs_anim_frames() {
            delay = delay.min(ANIM_FRAME);
        }
        if let Some(deadline) = self.state.next_deadline() {
            delay = delay.min(deadline.saturating_duration_since(now));
        }
        if let Some(rearm) = self.eager.rearm_at {
            delay = delay.min(rearm.saturating_duration_since(now));
        }
        let clock_now = self.fade.clock().now();
        if let Some(wake) = self
            .surfaces
            .iter()
            .filter_map(|s| s.canvas.next_wake())
            .min()
        {
            delay = delay.min(wake.saturating_sub(clock_now));
        }

        let token = self
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, app| {
                app.timer = None;
                app.on_timer_tick();
                TimeoutAction::Drop
            })
            .ok();
        self.timer = token;
    }

    fn on_timer_tick(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let now = Instant::now();
        let _ = self.state.tick(now);
        if self.eager.rearm_at.is_some_and(|rearm| now >= rearm) {
            self.eager.start(&self.state, &self.greetd);
        }
        // Always draw on timer tick: animations, state deadlines, field fades, and minute ticks
        // all expect a frame (WidgetCanvas damage-tracks unchanged frames cheaply).
        self.draw_all();
    }

    fn dispatch_ui_action(&mut self, action: UiAction) {
        // The action may have changed the session while the worker is blocked in PAM.
        if let Some(s) = self.state.current_session() {
            self.greetd.set_session(s.cmd.clone(), s.env.clone());
        }
        match action {
            UiAction::None => return,
            UiAction::Redraw => {}
            UiAction::RunPower(action) => self.spawn_power_action(action),
            action => dispatch_auth_action(
                action,
                &mut self.state,
                &self.greetd,
                &mut self.eager,
                self.config.general.eager_session,
            ),
        }
        self.draw_all();
    }

    fn spawn_power_action(&mut self, action: PowerAction) {
        let override_cmd = self
            .config
            .power
            .overrides
            .get(&power_kind_from_action(action))
            .and_then(|o| o.command.clone());
        let preview = self.preview;
        let tx = self.power_tx.clone();
        self.state.status_banner = Some(format!("Running {}...", action.label()));
        if let Err(err) = thread::Builder::new()
            .name("power-action".to_owned())
            .spawn(move || {
                let outcome = power::execute(
                    action,
                    override_cmd.as_deref(),
                    preview,
                    power::DEFAULT_TIMEOUT,
                );
                let _ = tx.send(PowerResult { action, outcome });
            })
        {
            tracing::error!("failed to spawn power action thread: {err}");
            self.state.error_banner =
                Some(format!("{}: failed to spawn thread: {err}", action.label()));
        }
    }

    fn on_power_result(&mut self, res: PowerResult) {
        match res.outcome {
            Ok(PowerOutcome::DryRun(msg)) => {
                self.state.status_banner = Some(msg);
                self.state.error_banner = None;
            }
            Ok(PowerOutcome::Ran) => {
                self.state.status_banner = Some(format!("{} requested", res.action.label()));
                self.state.error_banner = None;
            }
            Err(err) => {
                tracing::error!("power action failed: {err}");
                self.state.status_banner = None;
                self.state.error_banner = Some(err);
            }
        }
        self.draw_all();
    }

    fn drain_greetd_events(&mut self) {
        let mut needs_redraw = false;
        let mut rearm = Rearm::No;
        let mut applied_events: Vec<&'static str> = Vec::new();

        while let Ok(ev) = self.greetd.try_recv() {
            rearm = rearm.max(self.eager.on_event(&ev));
            let label = match &ev {
                GreetdEvent::Prompt { secret: true, .. } => Some("prompt (secret)"),
                GreetdEvent::Prompt { secret: false, .. } => Some("prompt (visible)"),
                GreetdEvent::AuthSucceeded { .. } => Some("auth_succeeded"),
                GreetdEvent::AuthFailed(_) => Some("auth_failed"),
                GreetdEvent::Cancelled => Some("cancelled"),
                GreetdEvent::Error(_) => Some("error"),
                GreetdEvent::Info(_)
                | GreetdEvent::ErrorBanner(_)
                | GreetdEvent::PrefillConsumed
                | GreetdEvent::SessionStarted
                | GreetdEvent::Fatal(_) => None,
            };
            let (redraw, exit) = process_greetd_event(
                ev,
                &mut self.state,
                &self.config,
                &self.state_dir,
                self.preview,
                Instant::now(),
            );
            needs_redraw |= redraw;
            if let Some(l) = label {
                applied_events.push(l);
            }
            if let Some(code) = exit {
                self.exit = Some(code);
                return;
            }
        }

        self.eager
            .rearm(rearm, &self.state, &self.greetd, Instant::now());
        self.reschedule_timer();

        if needs_redraw {
            self.draw_all();
        }
        // e2e sync marker (tests/e2e/test_greeter.py); keep in sync.
        for label in applied_events {
            tracing::debug!("greetd event applied: {label}");
        }
    }

    fn poll_preview_config(&mut self) {
        let Some(watcher) = &mut self.preview_watcher else {
            return;
        };
        let now = file_stamps(&watcher.files);
        if now == watcher.stamps {
            return;
        }
        watcher.stamps = now;
        let path = watcher.config_path.clone();
        match Config::load(&path) {
            Ok(parsed) => {
                tracing::info!("preview: config reloaded from {}", path.display());
                for w in &parsed.warnings {
                    tracing::warn!("{w}");
                }
                watcher.stamps = file_stamps(&parsed.includes);
                watcher.files = parsed.includes;

                let discovered_users = users::discover(parsed.config.user.show_users);
                let custom = custom_sessions_from_config(&parsed.config.session.custom_sessions);
                let wayland_dirs = parsed.config.session.effective_wayland_dirs();
                let discovered_sessions = sessions::discover(&wayland_dirs, &custom);
                let power_actions = resolve_power_actions(&parsed.config);
                self.images = Images::load_all(&parsed.config.widgets);
                self.fade.set_config(parsed.config.animations);
                self.state = GreeterState::new(
                    &parsed.config,
                    &PersistedState::default(),
                    discovered_users,
                    discovered_sessions,
                    power_actions,
                    None,
                );
                self.config = parsed.config;
                for i in 0..self.surfaces.len() {
                    self.reconfigure(i);
                }
                self.refresh_all_pointer_cursors();
            }
            Err(err) => {
                let banner = err.banner();
                tracing::warn!("preview: config reload failed: {banner}");
                self.state.config_error_banner = Some(banner);
                self.draw_all();
            }
        }
    }

    fn seat_input(&mut self, seat: &wl_seat::WlSeat) -> &mut SeatInput {
        let index = match self.inputs.iter().position(|i| &i.seat == seat) {
            Some(index) => index,
            None => {
                self.inputs.push(SeatInput {
                    seat: seat.clone(),
                    keyboard: None,
                    pointer: None,
                    keys: KeyboardState::default(),
                    repeat: Repeater::default(),
                    pointer_surface: None,
                    pointer_pos: (0.0, 0.0),
                    pointer_enter_serial: None,
                    last_cursor_kind: None,
                    fallback_cursor: None,
                    scroll_accum_y: 0.0,
                });
                self.inputs.len() - 1
            }
        };
        &mut self.inputs[index]
    }

    fn input_of(&mut self, keyboard: &wl_keyboard::WlKeyboard) -> Option<&mut SeatInput> {
        self.inputs
            .iter_mut()
            .find(|i| i.keyboard.as_ref() == Some(keyboard))
    }

    fn has_keyboard(&self, keyboard: &wl_keyboard::WlKeyboard) -> bool {
        self.inputs
            .iter()
            .any(|i| i.keyboard.as_ref() == Some(keyboard))
    }

    fn touch_keyboard(
        &mut self,
        keyboard: &wl_keyboard::WlKeyboard,
        speaks: bool,
        update: impl FnOnce(&mut KeyboardState),
    ) {
        self.input_clock += 1;
        let stamp = self.input_clock;
        if let Some(input) = self.input_of(keyboard) {
            if speaks {
                input.keys.last_input = stamp;
            }
            update(&mut input.keys);
            self.sync_keyboard_state();
        }
    }

    fn sync_keyboard_state(&mut self) {
        let shown = active_keyboard(
            self.inputs
                .iter()
                .filter(|i| i.keyboard.is_some())
                .map(|i| &i.keys),
        );
        let (layout_idx, layout_name, has_multi, caps, num) = match shown {
            Some(k) => (
                k.layout,
                k.layout_names.get(k.layout as usize).cloned(),
                k.layout_names.len() > 1,
                k.modifiers.caps_lock,
                k.modifiers.num_lock,
            ),
            None => (0, None, false, false, false),
        };
        let changed = self.state.caps_lock != caps
            || self.state.num_lock != num
            || self.state.layout_index != layout_idx
            || self.state.layout_name != layout_name
            || self.state.has_multiple_layouts != has_multi;
        if changed {
            self.state.caps_lock = caps;
            self.state.num_lock = num;
            self.state.layout_index = layout_idx;
            self.state.layout_name = layout_name;
            self.state.has_multiple_layouts = has_multi;
            self.draw_all();
        }
    }

    fn on_key_press(&mut self, keyboard: &wl_keyboard::WlKeyboard, event: KeyEvent) {
        self.touch_keyboard(keyboard, true, |k| k.initial_modifiers_pending = false);
        let handle = self.handle.clone();
        if let Some(input) = self.input_of(keyboard) {
            if repeats(event.keysym) {
                let kbd = keyboard.clone();
                let tick_event = event.clone();
                input
                    .repeat
                    .start(&handle, event.raw_code, move |app: &mut App| {
                        let alive = app
                            .input_of(&kbd)
                            .is_some_and(|i| i.keys.focus.as_ref().is_some_and(|s| s.is_alive()));
                        if !alive {
                            if let Some(input) = app.input_of(&kbd) {
                                input.repeat.key = None;
                            }
                            return false;
                        }
                        app.on_key_repeat(&kbd, tick_event.clone());
                        true
                    });
            } else {
                input.repeat.stop(&handle);
            }
        }
        self.handle_key(keyboard, event);
    }

    fn on_key_repeat(&mut self, keyboard: &wl_keyboard::WlKeyboard, event: KeyEvent) {
        if repeats(event.keysym) && self.has_keyboard(keyboard) {
            self.handle_key(keyboard, event);
        }
    }

    fn handle_key(&mut self, keyboard: &wl_keyboard::WlKeyboard, event: KeyEvent) {
        let mods = self
            .inputs
            .iter()
            .find(|i| i.keyboard.as_ref() == Some(keyboard))
            .map(|i| KeyModifiers {
                ctrl: i.keys.ctrl,
                alt: i.keys.modifiers.alt,
                shift: i.keys.modifiers.shift,
                logo: i.keys.modifiers.logo,
            })
            .unwrap_or_default();

        let action = self
            .state
            .on_key(event.keysym, event.utf8.as_deref(), mods, Instant::now());
        self.dispatch_ui_action(action);
    }

    /// Re-apply cursor visibility / shape for every seat whose pointer is currently inside a
    /// surface (e.g. after live config reload toggles `hide_cursor`).
    fn refresh_all_pointer_cursors(&mut self) {
        let active: Vec<(wl_pointer::WlPointer, wl_surface::WlSurface, (f64, f64))> = self
            .inputs
            .iter()
            .filter_map(|i| {
                let pointer = i.pointer.as_ref()?.wl_pointer().clone();
                let surface = i.pointer_surface.clone()?;
                Some((pointer, surface, i.pointer_pos))
            })
            .collect();
        for (pointer, surface, pos) in active {
            self.update_pointer_cursor(&pointer, &surface, pos, true);
        }
    }

    fn update_pointer_hover(&mut self, surface: &wl_surface::WlSurface, pos: (f64, f64)) {
        let hover = self
            .surfaces
            .iter()
            .find(|s| s.wl_surface() == surface)
            .filter(|s| self.active_output.is_active(s.surface_id()))
            .and_then(|s| match s.layout.hit_test(Point::from(pos)) {
                Some(HitTarget::UserPill) => Some(HoverTarget::UserPill),
                Some(HitTarget::SessionPill) => Some(HoverTarget::SessionPill),
                Some(HitTarget::DropdownItem(kind, idx)) => {
                    Some(HoverTarget::DropdownItem(kind, idx))
                }
                Some(HitTarget::PowerButton(i)) => Some(HoverTarget::PowerButton(i)),
                Some(HitTarget::InputField | HitTarget::DropdownPanel) | None => None,
            });
        if let Some(HoverTarget::DropdownItem(_, idx)) = hover {
            self.state.dropdown_highlight = idx;
        }
        if self.state.hover != hover {
            self.state.hover = hover;
            self.draw_all();
        }
    }

    fn update_pointer_cursor(
        &mut self,
        pointer: &wl_pointer::WlPointer,
        surface: &wl_surface::WlSurface,
        pos: (f64, f64),
        force: bool,
    ) {
        let hide_cursor = self.config.general.hide_cursor;
        let user_editing = self.state.user_pill_is_editing();
        let kind = self
            .surfaces
            .iter()
            .find(|s| s.wl_surface() == surface)
            .filter(|s| self.active_output.is_active(s.surface_id()))
            .map(|s| s.layout.cursor_kind(Point::from(pos), user_editing))
            .unwrap_or(CursorKind::Default);

        let conn = self.conn.clone();
        let shm = self.shm.as_ref();
        let Some(input) = self
            .inputs
            .iter_mut()
            .find(|i| i.pointer.as_ref().map(PointerDevice::wl_pointer) == Some(pointer))
        else {
            return;
        };
        let Some(serial) = input.pointer_enter_serial else {
            return;
        };
        if hide_cursor {
            if force {
                input.last_cursor_kind = None;
                input.fallback_cursor = None;
                match input.pointer.as_ref() {
                    Some(PointerDevice::Themed(themed)) => {
                        let _ = themed.hide_cursor();
                    }
                    Some(PointerDevice::Plain { pointer, .. }) => {
                        pointer.set_cursor(serial, None, 0, 0);
                    }
                    None => {}
                }
            }
            return;
        }
        if !force && input.last_cursor_kind == Some(kind) {
            return;
        }
        input.last_cursor_kind = Some(kind);
        match input.pointer.as_ref() {
            Some(PointerDevice::Themed(themed)) => {
                if let Err(err) = themed.set_cursor(&conn, cursor_kind_to_icon(kind)) {
                    tracing::debug!("themed cursor unavailable ({err}); using built-in SHM arrow");
                    if let Some(shm) = shm {
                        let stride = FALLBACK_CURSOR_SIZE * 4;
                        let bytes = render_fallback_arrow_argb8888();
                        if let Ok(mut pool) = SlotPool::new(bytes.len(), shm) {
                            if let Ok((buffer, canvas)) = pool.create_buffer(
                                FALLBACK_CURSOR_SIZE,
                                FALLBACK_CURSOR_SIZE,
                                stride,
                                wayland_client::protocol::wl_shm::Format::Argb8888,
                            ) {
                                canvas.copy_from_slice(&bytes);
                                let cursor_surf = themed.surface();
                                if buffer.attach_to(cursor_surf).is_ok() {
                                    cursor_surf.damage_buffer(
                                        0,
                                        0,
                                        FALLBACK_CURSOR_SIZE,
                                        FALLBACK_CURSOR_SIZE,
                                    );
                                    cursor_surf.commit();
                                    themed.pointer().set_cursor(serial, Some(cursor_surf), 1, 1);
                                    input.fallback_cursor = Some((pool, buffer));
                                }
                            }
                        }
                    }
                } else {
                    input.fallback_cursor = None;
                }
            }
            Some(PointerDevice::Plain {
                cursor_shape: Some(dev),
                ..
            }) => {
                let shape = match kind {
                    CursorKind::Default => Shape::Default,
                    CursorKind::Pointer => Shape::Pointer,
                    CursorKind::Text => Shape::Text,
                };
                dev.set_shape(serial, shape);
            }
            _ => {}
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let id = layer.wl_surface().id().protocol_id();
        tracing::info!("layer surface {id} closed by compositor");
        self.remove_surface_by_id(id);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(index) = self
            .surfaces
            .iter()
            .position(|s| s.wl_surface() == layer.wl_surface())
        else {
            return;
        };
        let (w, h) = configure.new_size;
        let s = &mut self.surfaces[index];
        if !s.scale_known {
            if let Some(info) = s.output().and_then(|o| self.outputs.info(o)) {
                s.canvas.scale = f64::from(info.scale_factor.max(1));
            }
        }
        if w > 0 && h > 0 {
            s.canvas.size = (w as i32, h as i32).into();
        }
        s.configured = true;
        self.reconfigure(index);
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = Some(if self.preview {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let Some(index) = self
            .surfaces
            .iter()
            .position(|s| s.wl_surface() == window.wl_surface())
        else {
            return;
        };
        let current = self.surfaces[index].canvas.size;
        let w = configure.new_size.0.map_or(current.w, |w| w.get() as i32);
        let h = configure.new_size.1.map_or(current.h, |h| h.get() as i32);
        self.surfaces[index].canvas.size = (w, h).into();
        self.surfaces[index].configured = true;
        self.reconfigure(index);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        let Some(index) = self.surfaces.iter().position(|s| s.wl_surface() == surface) else {
            return;
        };
        if self.surfaces[index].fractional.is_some() {
            return;
        }
        self.set_scale(surface, f64::from(factor.max(1)));
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.shell_mode == EffectiveShell::Layer {
            self.add_layer_surface(qh, output);
        }
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if let Some(id) = self
            .surfaces
            .iter()
            .find(|s| s.output() == Some(&output))
            .map(Surface::surface_id)
        {
            self.remove_surface_by_id(id);
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.seat_input(&seat);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        // e2e sync marker (tests/e2e/test_greeter.py); keep in sync.
        tracing::debug!("seat capability added: {capability}");
        match capability {
            Capability::Keyboard if self.seat_input(&seat).keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.seat_input(&seat).keyboard = Some(keyboard),
                    Err(err) => tracing::warn!("cannot get keyboard: {err}"),
                }
            }
            Capability::Pointer if self.seat_input(&seat).pointer.is_none() => {
                let device = if let Some(shm) = &self.shm {
                    let cursor_surface = self.compositor.create_surface(qh);
                    match self.seats.get_pointer_with_theme::<Self, ()>(
                        qh,
                        &seat,
                        shm.wl_shm(),
                        cursor_surface,
                        ThemeSpec::default(),
                    ) {
                        Ok(themed) => Some(PointerDevice::Themed(themed)),
                        Err(err) => {
                            tracing::warn!("cannot get themed pointer: {err}");
                            None
                        }
                    }
                } else {
                    match self.seats.get_pointer(qh, &seat) {
                        Ok(pointer) => {
                            let cursor_shape = self
                                .cursor_shape_manager
                                .as_ref()
                                .map(|m| m.get_shape_device(&pointer, qh));
                            Some(PointerDevice::Plain {
                                pointer,
                                cursor_shape,
                            })
                        }
                        Err(err) => {
                            tracing::warn!("cannot get pointer: {err}");
                            None
                        }
                    }
                };
                if let Some(device) = device {
                    self.seat_input(&seat).pointer = Some(device);
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        tracing::debug!("seat capability removed: {capability}");
        let Some(input) = self.inputs.iter_mut().find(|i| i.seat == seat) else {
            return;
        };
        match capability {
            Capability::Keyboard => {
                input.release_keyboard(&self.handle);
                self.sync_keyboard_state();
            }
            Capability::Pointer => input.release_pointer(),
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if let Some(index) = self.inputs.iter().position(|i| i.seat == seat) {
            let mut input = self.inputs.remove(index);
            input.release_keyboard(&self.handle);
            input.release_pointer();
            self.sync_keyboard_state();
        }
    }
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        if let Some(input) = self.input_of(keyboard) {
            input.keys.focus = Some(surface.clone());
            input.keys.initial_modifiers_pending = true;
        }
        // e2e sync marker (tests/e2e/conftest.py, tests/e2e/test_greeter.py); keep in sync.
        tracing::debug!(
            "keyboard focus entered surface id={}",
            surface.id().protocol_id()
        );
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        let handle = self.handle.clone();
        if let Some(input) = self.input_of(keyboard) {
            input.keys.focus = None;
            input.keys.initial_modifiers_pending = false;
            input.repeat.stop(&handle);
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.on_key_press(keyboard, event);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.on_key_repeat(keyboard, event);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let handle = self.handle.clone();
        if let Some(input) = self.input_of(keyboard) {
            input.repeat.release(&handle, event.raw_code);
        }
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        if let Some(input) = self.input_of(keyboard) {
            input.repeat.set_info(info);
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        raw: RawModifiers,
        layout: u32,
    ) {
        // Only treat this modifier event as real input (`speaks`) once the compositor's initial
        // post-enter modifier sync has already been consumed, so an idle keyboard gaining focus
        // does not steal active-keyboard status for `$LAYOUT` / caps-lock display.
        let speaks = self
            .input_of(keyboard)
            .is_some_and(|i| !i.keys.initial_modifiers_pending);
        self.touch_keyboard(keyboard, speaks, |k| {
            k.initial_modifiers_pending = false;
            k.modifiers = modifiers;
            k.ctrl = ctrl_active(modifiers, raw);
            k.layout = layout;
        });
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        let names = layout_names(&keymap.as_string());
        // e2e sync marker (tests/e2e/conftest.py); keep in sync.
        tracing::debug!("keymap layouts: {names:?}");
        self.touch_keyboard(keyboard, false, |k| k.layout_names = names);
    }
}

fn layout_names(keymap: &str) -> Vec<String> {
    use xkbcommon::xkb;
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let Some(keymap) = xkb::Keymap::new_from_string(
        &ctx,
        keymap.to_owned(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    ) else {
        return Vec::new();
    };
    (0..keymap.num_layouts())
        .map(|i| keymap.layout_get_name(i).to_owned())
        .collect()
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    let id = event.surface.id().protocol_id();
                    // Explicitly ignore enter for active-output switching so bumping the mouse
                    // mid-password does not teleport keyboard focus.
                    let _ = self.active_output.on_pointer_enter(id);
                    if let Some(input) = self.inputs.iter_mut().find(|i| {
                        i.pointer.as_ref().map(PointerDevice::wl_pointer) == Some(pointer)
                    }) {
                        input.pointer_surface = Some(event.surface.clone());
                        input.pointer_pos = event.position;
                        input.pointer_enter_serial = Some(serial);
                        input.last_cursor_kind = None;
                    }
                    self.update_pointer_hover(&event.surface, event.position);
                    self.update_pointer_cursor(pointer, &event.surface, event.position, true);
                }
                PointerEventKind::Leave { .. } => {
                    if let Some(input) = self.inputs.iter_mut().find(|i| {
                        i.pointer.as_ref().map(PointerDevice::wl_pointer) == Some(pointer)
                    }) {
                        input.pointer_surface = None;
                        input.pointer_enter_serial = None;
                        input.last_cursor_kind = None;
                        input.scroll_accum_y = 0.0;
                    }
                    if self.state.hover.take().is_some() {
                        self.draw_all();
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(input) = self.inputs.iter_mut().find(|i| {
                        i.pointer.as_ref().map(PointerDevice::wl_pointer) == Some(pointer)
                    }) {
                        input.pointer_pos = event.position;
                    }
                    self.update_pointer_hover(&event.surface, event.position);
                    self.update_pointer_cursor(pointer, &event.surface, event.position, false);
                }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    let id = event.surface.id().protocol_id();
                    if let Some(change) = self.active_output.on_pointer_click(id) {
                        // Clicked on an inactive monitor: migrate keyboard focus & UI here.
                        self.apply_active_change(Some(change));
                        self.update_pointer_cursor(pointer, &event.surface, event.position, false);
                        continue;
                    }
                    let layout = self
                        .surfaces
                        .iter()
                        .find(|s| s.surface_id() == id)
                        .filter(|s| self.active_output.is_active(s.surface_id()))
                        .map(|s| s.layout.clone());
                    if let Some(layout) = layout {
                        let action = self.state.on_pointer_click(
                            &layout,
                            Point::from(event.position),
                            Instant::now(),
                        );
                        self.dispatch_ui_action(action);
                        self.update_pointer_cursor(pointer, &event.surface, event.position, false);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = if let Some(input) = self.inputs.iter_mut().find(|i| {
                        i.pointer.as_ref().map(PointerDevice::wl_pointer) == Some(pointer)
                    }) {
                        accumulate_scroll_steps(
                            &mut input.scroll_accum_y,
                            vertical.discrete,
                            vertical.absolute,
                            vertical.stop,
                        )
                    } else {
                        let mut scratch = 0.0;
                        accumulate_scroll_steps(
                            &mut scratch,
                            vertical.discrete,
                            vertical.absolute,
                            vertical.stop,
                        )
                    };
                    if steps == 0 {
                        continue;
                    }
                    let id = event.surface.id().protocol_id();
                    let layout = self
                        .surfaces
                        .iter()
                        .find(|s| s.surface_id() == id)
                        .filter(|s| self.active_output.is_active(s.surface_id()))
                        .map(|s| s.layout.clone());
                    if let Some(layout) = layout {
                        // Deliver the full multi-detent delta in one call: repeating a
                        // single-step call would re-derive every step from the same stale
                        // layout and advance only one row.
                        let action = self.state.on_pointer_scroll(
                            &layout,
                            Point::from(event.position),
                            f64::from(steps),
                        );
                        self.dispatch_ui_action(action);
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        self.shm
            .as_mut()
            .expect("shm events only arrive once shm is bound")
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
delegate_dispatch2!(App);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::UserEntry;

    #[test]
    fn shell_auto_selection_and_overrides() {
        // Default auto-selects layer-shell when advertised, else fullscreen xdg-shell.
        assert_eq!(
            select_shell(None, false, true).unwrap(),
            EffectiveShell::Layer
        );
        assert_eq!(
            select_shell(None, false, false).unwrap(),
            EffectiveShell::Xdg { fullscreen: true }
        );

        // Explicit --shell xdg forces fullscreen xdg-shell even when layer-shell exists.
        assert_eq!(
            select_shell(Some(ShellRole::Xdg), false, true).unwrap(),
            EffectiveShell::Xdg { fullscreen: true }
        );

        // Explicit --shell layer succeeds with layer-shell, errors without it.
        assert_eq!(
            select_shell(Some(ShellRole::Layer), false, true).unwrap(),
            EffectiveShell::Layer
        );
        assert!(select_shell(Some(ShellRole::Layer), false, false).is_err());

        // --preview always uses non-fullscreen xdg-shell window.
        assert_eq!(
            select_shell(None, true, true).unwrap(),
            EffectiveShell::Xdg { fullscreen: false }
        );
        assert_eq!(
            select_shell(Some(ShellRole::Layer), true, false).unwrap(),
            EffectiveShell::Xdg { fullscreen: false }
        );
    }

    fn make_test_state() -> (Config, GreeterState) {
        let config = Config::default();
        let users = vec![UserEntry {
            username: "alice".into(),
            display_name: "Alice".into(),
            uid: 1000,
            home: PathBuf::from("/home/alice"),
            shell: PathBuf::from("/bin/bash"),
        }];
        let sessions = vec![Session {
            id: "swayward.desktop".into(),
            name: "Swayward".into(),
            cmd: vec!["/usr/bin/swayward".into(), "--secret-flag".into()],
            env: vec!["XDG_SESSION_TYPE=wayland".into()],
            desktop_names: vec!["swayward".into()],
        }];
        let state = GreeterState::new(
            &config,
            &PersistedState::default(),
            users,
            sessions,
            vec![],
            None,
        );
        (config, state)
    }

    #[test]
    fn auth_succeeded_persists_state_kdl_and_session_started_exits_cleanly() {
        let dir = std::env::temp_dir().join(format!("swg-app-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let (config, mut state) = make_test_state();
        let now = Instant::now();

        // AuthSucceeded persists last-user and last-session id (NOT raw Exec) to state.kdl.
        let (redraw, exit) = process_greetd_event(
            GreetdEvent::AuthSucceeded {
                username: "alice".into(),
            },
            &mut state,
            &config,
            &dir,
            false,
            now,
        );
        assert!(redraw);
        assert!(exit.is_none());

        let loaded = state_file::load(&dir);
        assert_eq!(loaded.last_user.as_deref(), Some("alice"));
        assert_eq!(loaded.last_session.as_deref(), Some("swayward.desktop"));
        let raw = std::fs::read_to_string(dir.join(state_file::FILE_NAME)).unwrap();
        assert!(!raw.contains("/usr/bin/swayward"));
        assert!(!raw.contains("--secret-flag"));

        // SessionStarted requests immediate clean ExitCode::SUCCESS.
        let (_redraw, exit) = process_greetd_event(
            GreetdEvent::SessionStarted,
            &mut state,
            &config,
            &dir,
            false,
            now,
        );
        assert_eq!(exit, Some(ExitCode::SUCCESS));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fatal_greetd_event_exits_with_failure() {
        let dir = std::env::temp_dir().join(format!("swg-app-fatal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (config, mut state) = make_test_state();
        let (redraw, exit) = process_greetd_event(
            GreetdEvent::Fatal("socket gone".into()),
            &mut state,
            &config,
            &dir,
            false,
            Instant::now(),
        );
        assert!(redraw);
        assert_eq!(exit, Some(ExitCode::FAILURE));
        assert_eq!(state.error_banner.as_deref(), Some("socket gone"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_last_opt_out_controls_persistence_and_initial_selection() {
        let dir = std::env::temp_dir().join(format!("swg-app-remember-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let users = vec![
            UserEntry {
                username: "alice".into(),
                display_name: "Alice".into(),
                uid: 1000,
                home: PathBuf::from("/home/alice"),
                shell: PathBuf::from("/bin/bash"),
            },
            UserEntry {
                username: "bob".into(),
                display_name: "Bob".into(),
                uid: 1001,
                home: PathBuf::from("/home/bob"),
                shell: PathBuf::from("/bin/bash"),
            },
        ];
        let sessions = vec![
            Session {
                id: "swayward.desktop".into(),
                name: "Swayward".into(),
                cmd: vec!["swayward".into()],
                env: vec![],
                desktop_names: vec![],
            },
            Session {
                id: "niri.desktop".into(),
                name: "Niri".into(),
                cmd: vec!["niri".into()],
                env: vec![],
                desktop_names: vec![],
            },
        ];
        let stale = PersistedState {
            last_user: Some("bob".into()),
            last_session: Some("niri.desktop".into()),
        };
        let now = Instant::now();

        // Case 1: user.remember_last = false, session.remember_last = true.
        let mut cfg = Config::default();
        cfg.user.remember_last = false;
        cfg.session.remember_last = true;
        let mut st = GreeterState::new(&cfg, &stale, users.clone(), sessions.clone(), vec![], None);
        assert_eq!(st.current_username(), Some("alice"));
        assert_eq!(
            st.current_session().map(|s| s.id.as_str()),
            Some("niri.desktop")
        );
        process_greetd_event(
            GreetdEvent::AuthSucceeded {
                username: "bob".into(),
            },
            &mut st,
            &cfg,
            &dir,
            false,
            now,
        );
        let loaded = state_file::load(&dir);
        assert_eq!(loaded.last_user, None);
        assert_eq!(loaded.last_session.as_deref(), Some("niri.desktop"));

        // Case 2: user.remember_last = true, session.remember_last = false.
        let mut cfg = Config::default();
        cfg.user.remember_last = true;
        cfg.session.remember_last = false;
        let mut st = GreeterState::new(&cfg, &stale, users.clone(), sessions.clone(), vec![], None);
        assert_eq!(st.current_username(), Some("bob"));
        assert_eq!(
            st.current_session().map(|s| s.id.as_str()),
            Some("swayward.desktop")
        );
        process_greetd_event(
            GreetdEvent::AuthSucceeded {
                username: "bob".into(),
            },
            &mut st,
            &cfg,
            &dir,
            false,
            now,
        );
        let loaded = state_file::load(&dir);
        assert_eq!(loaded.last_user.as_deref(), Some("bob"));
        assert_eq!(loaded.last_session, None);

        // Case 3: both remember_last = false.
        let mut cfg = Config::default();
        cfg.user.remember_last = false;
        cfg.session.remember_last = false;
        let mut st = GreeterState::new(&cfg, &stale, users, sessions, vec![], None);
        assert_eq!(st.current_username(), Some("alice"));
        assert_eq!(
            st.current_session().map(|s| s.id.as_str()),
            Some("swayward.desktop")
        );
        process_greetd_event(
            GreetdEvent::AuthSucceeded {
                username: "bob".into(),
            },
            &mut st,
            &cfg,
            &dir,
            false,
            now,
        );
        let loaded = state_file::load(&dir);
        assert_eq!(loaded, PersistedState::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touchpad_scroll_accumulates_until_threshold_and_resets_on_stop() {
        let mut accum = 0.0;
        // Small continuous frames below 15.0 logical px do not step.
        assert_eq!(accumulate_scroll_steps(&mut accum, 0, 5.0, false), 0);
        assert_eq!(accumulate_scroll_steps(&mut accum, 0, 5.0, false), 0);
        // Crossing 15.0 produces one step and retains remainder.
        assert_eq!(accumulate_scroll_steps(&mut accum, 0, 6.0, false), 1);
        assert!((accum - 1.0).abs() < 1e-6);
        // Stop resets remainder.
        assert_eq!(accumulate_scroll_steps(&mut accum, 0, 0.0, true), 0);
        assert_eq!(accum, 0.0);
        // Negative scroll steps backward.
        assert_eq!(accumulate_scroll_steps(&mut accum, 0, -16.0, false), -1);
        // Discrete wheel steps immediately and clears accumulator.
        assert_eq!(accumulate_scroll_steps(&mut accum, 1, 0.0, false), 1);
        assert_eq!(accum, 0.0);
    }

    #[test]
    fn auth_succeeded_in_preview_does_not_write_state_kdl() {
        let dir = std::env::temp_dir().join(format!("swg-app-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let (config, mut state) = make_test_state();
        let (_redraw, exit) = process_greetd_event(
            GreetdEvent::AuthSucceeded {
                username: "alice".into(),
            },
            &mut state,
            &config,
            &dir,
            true,
            Instant::now(),
        );
        assert!(exit.is_none());
        assert!(!dir.join(state_file::FILE_NAME).exists());
    }

    #[test]
    fn signals_blocked_before_thread_spawn_are_inherited() {
        let _signals = setup_signals().expect("setup_signals");
        let (sigint_blocked, sigterm_blocked) = thread::spawn(|| unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            assert_eq!(libc::pthread_sigmask(0, std::ptr::null(), &mut set), 0);
            (
                libc::sigismember(&set, libc::SIGINT) == 1,
                libc::sigismember(&set, libc::SIGTERM) == 1,
            )
        })
        .join()
        .expect("worker thread panicked");

        assert!(sigint_blocked, "spawned thread must inherit SIGINT blocked");
        assert!(
            sigterm_blocked,
            "spawned thread must inherit SIGTERM blocked"
        );
    }

    #[test]
    fn cursor_kind_maps_to_expected_cursor_icon() {
        assert_eq!(
            cursor_kind_to_icon(CursorKind::Default),
            CursorIcon::Default
        );
        assert_eq!(
            cursor_kind_to_icon(CursorKind::Pointer),
            CursorIcon::Pointer
        );
        assert_eq!(cursor_kind_to_icon(CursorKind::Text), CursorIcon::Text);
    }

    #[test]
    fn fallback_arrow_cursor_has_visible_pixels_and_hotspot() {
        let bytes = render_fallback_arrow_argb8888();
        let opaque = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 0xff)
            .count();
        assert!(opaque > 20, "fallback arrow must contain visible pixels");
        // Hotspot (1, 1) is the opaque arrow tip.
        let tip = (FALLBACK_CURSOR_SIZE as usize + 1) * 4;
        assert_eq!(bytes[tip + 3], 0xff);
    }

    /// Eager-mode state plus a preview worker, driven like `App` does without Wayland.
    struct EagerHarness {
        config: Config,
        state: GreeterState,
        greetd: GreetdClient,
        eager: EagerSession,
        now: Instant,
    }

    impl EagerHarness {
        fn new() -> Self {
            let mut config = Config::default();
            config.general.eager_session = true;
            let user = |name: &str, uid| UserEntry {
                username: name.into(),
                display_name: name.into(),
                uid,
                home: PathBuf::from("/"),
                shell: PathBuf::from("/bin/sh"),
            };
            let sessions = vec![Session {
                id: "swayward.desktop".into(),
                name: "Swayward".into(),
                cmd: vec!["swayward".into()],
                env: vec![],
                desktop_names: vec![],
            }];
            let state = GreeterState::new(
                &config,
                &PersistedState::default(),
                vec![user("alice", 1000), user("bob", 1001)],
                sessions,
                vec![],
                None,
            );
            Self {
                config,
                state,
                greetd: GreetdClient::mock(None),
                eager: EagerSession::default(),
                now: Instant::now(),
            }
        }

        fn dispatch(&mut self, action: UiAction) {
            dispatch_auth_action(
                action,
                &mut self.state,
                &self.greetd,
                &mut self.eager,
                self.config.general.eager_session,
            );
        }

        fn apply(&mut self, event: GreetdEvent) {
            let how = self.eager.on_event(&event);
            process_greetd_event(
                event,
                &mut self.state,
                &self.config,
                Path::new("/nonexistent"),
                true,
                self.now,
            );
            self.eager.rearm(how, &self.state, &self.greetd, self.now);
        }

        /// Apply worker events until it goes quiet; returns `(prompts, cancels)`.
        fn settle(&mut self) -> (usize, usize) {
            let mut seen = (0, 0);
            while let Ok(event) = self.greetd.recv_timeout(Duration::from_millis(200)) {
                match event {
                    GreetdEvent::Prompt { .. } => seen.0 += 1,
                    GreetdEvent::Cancelled => seen.1 += 1,
                    ref other => panic!("unexpected event: {other:?}"),
                }
                self.apply(event);
            }
            seen
        }
    }

    #[test]
    fn user_change_starts_one_eager_session() {
        let mut h = EagerHarness::new();
        h.eager.start(&h.state, &h.greetd);
        assert_eq!(h.settle(), (1, 0));

        let action = h.state.cycle_user(1);
        assert!(matches!(&action, UiAction::UserChanged { username } if username == "bob"));
        h.dispatch(action);
        assert_eq!(h.settle(), (1, 1), "one Cancelled, then one new session");

        // A Cancelled left over from an earlier cancel must not restart the new session.
        h.apply(GreetdEvent::Cancelled);
        assert_eq!(h.settle(), (0, 0));
    }

    #[test]
    fn manual_entry_holds_eager_session_until_escape() {
        let mut h = EagerHarness::new();
        h.eager.start(&h.state, &h.greetd);
        // No prompt has reached the UI yet.
        let action = h.state.enter_manual_username();
        h.dispatch(action);
        // The mock prompts at once, so that prompt may or may not beat the cancel.
        let (prompts, cancels) = h.settle();
        assert!(
            prompts <= 1 && cancels == 1,
            "{prompts} prompts, {cancels} cancels"
        );
        assert_eq!(
            h.state.input_mode,
            crate::ui::state::InputMode::ManualUsername
        );
        assert!(!h.eager.requested);

        let action = h.state.on_key(
            Keysym::Escape,
            None,
            crate::ui::state::KeyModifiers::default(),
            h.now,
        );
        h.dispatch(action);
        assert_eq!(h.settle(), (1, 1));
        assert_eq!(h.state.current_username(), Some("alice"));
    }

    #[test]
    fn auth_failed_without_submission_backs_off_and_stops() {
        let mut h = EagerHarness::new();
        let failed = || GreetdEvent::AuthFailed("reader timeout".into());
        h.eager.start(&h.state, &h.greetd);
        for ms in [200, 400, 800, 1600, 3200] {
            h.apply(failed());
            assert_eq!(h.eager.rearm_at, Some(h.now + Duration::from_millis(ms)));
            // What the timer does at the deadline.
            h.eager.start(&h.state, &h.greetd);
            assert_eq!(h.eager.rearm_at, None);
        }
        h.apply(failed());
        assert_eq!(h.eager.rearm_at, None, "retries are bounded");

        // A failure of something the user submitted re-arms at once with a fresh streak.
        h.eager.on_submit();
        h.apply(failed());
        assert_eq!(h.eager.failure_streak, 0);
        assert_eq!(h.eager.rearm_at, None);
        assert!(!h.eager.user_submitted, "a new session was started");

        // That submission does not excuse the next unattended failure.
        h.apply(failed());
        assert_eq!(h.eager.rearm_at, Some(h.now + Duration::from_millis(200)));
    }
}
