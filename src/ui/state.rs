//! Pure greeter interactive UI state machine and keyboard navigation.
//!
//! No Wayland or GLES dependencies: fully unit-testable in isolation.

use std::time::{Duration, Instant};

use swayward_ui::secret::SecretBuf;
use swayward_ui::state::{AuthState, AuthView, InputState};
use swayward_ui::textvars::{self, Vars};
use xkbcommon::xkb::{self, Keysym};

use crate::config::{BindingsConfig, Config, PowerActionKind};
use crate::greetd::GreetdEvent;
use crate::power::PowerAction;
use crate::sessions::Session;
use crate::state_file::{self, PersistedState};
use crate::users::UserEntry;

/// Input-idle decay timer (matches swaylock / swaywardlock).
pub const INPUT_IDLE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Inline 2-press power confirmation window.
pub const POWER_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);

/// Label shown on the user pill when manual entry is selected with no username yet.
pub const OTHER_USER_LABEL: &str = "Other...";

/// Maximum byte length for plaintext input (manual username or visible PAM prompt); passwords are
/// bounded separately by `SecretBuf`'s 1024-byte capacity.
const MAX_VISIBLE_INPUT_BYTES: usize = 256;

/// Currently focused interactive control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Input,
    UserPill,
    SessionPill,
    PowerButton(usize),
}

/// Which selector currently has its dropdown popup open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropdownKind {
    User,
    Session,
}

/// Control currently under the pointer, used for button hover styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    UserPill,
    SessionPill,
    DropdownItem(DropdownKind, usize),
    PowerButton(usize),
}

/// Active mode of the text input field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// Masked secret input stored in `SecretBuf`.
    Password,
    /// Plaintext input for a `greetd` `Visible` PAM prompt (OTP, security question, etc.).
    VisiblePrompt,
    /// Plaintext input for typing a custom username (`Enter` confirms and returns to `Password`,
    /// `Esc` cancels and restores the previous user).
    ManualUsername,
}

/// Modifier state for keyboard events (decoupled from Wayland/SCTK).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

/// Action returned by keyboard and pointer handlers for the application loop to dispatch.
#[derive(Debug)]
pub enum UiAction {
    None,
    Redraw,
    SubmitPassword {
        username: String,
        secret: SecretBuf,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    SubmitAnswer {
        response: Option<String>,
        secret: Option<SecretBuf>,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
    },
    CancelAuth,
    UserChanged {
        username: String,
    },
    RunPower(PowerAction),
}

/// Parsed quick-key bindings from [`BindingsConfig`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParsedBindings {
    pub cycle_user: Option<Keysym>,
    pub cycle_session: Option<Keysym>,
    pub focus_power: Option<Keysym>,
}

impl ParsedBindings {
    pub fn from_config(cfg: &BindingsConfig) -> Self {
        Self {
            cycle_user: parse_keysym(&cfg.cycle_user),
            cycle_session: parse_keysym(&cfg.cycle_session),
            focus_power: parse_keysym(&cfg.focus_power),
        }
    }
}

/// Parse an XKB keysym name (e.g. `"F2"`, `"F3"`, `"F10"`). Empty or invalid names return `None`.
pub fn parse_keysym(name: &str) -> Option<Keysym> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sym = xkb::keysym_from_name(trimmed, xkb::KEYSYM_CASE_INSENSITIVE);
    if sym == Keysym::NoSymbol {
        tracing::warn!(key = %trimmed, "ignoring unknown binding keysym");
        None
    } else {
        Some(sym)
    }
}

/// Convert a config [`PowerActionKind`] to a runtime [`PowerAction`].
pub fn power_action_from_kind(kind: PowerActionKind) -> PowerAction {
    match kind {
        PowerActionKind::Suspend => PowerAction::Suspend,
        PowerActionKind::Reboot => PowerAction::Reboot,
        PowerActionKind::RebootToFirmware => PowerAction::RebootToFirmware,
        PowerActionKind::Poweroff => PowerAction::Poweroff,
    }
}

/// Convert a runtime [`PowerAction`] to its config [`PowerActionKind`].
pub fn power_kind_from_action(action: PowerAction) -> PowerActionKind {
    match action {
        PowerAction::Suspend => PowerActionKind::Suspend,
        PowerAction::Reboot => PowerActionKind::Reboot,
        PowerAction::RebootToFirmware => PowerActionKind::RebootToFirmware,
        PowerAction::Poweroff => PowerActionKind::Poweroff,
    }
}

/// Escape Pango markup metacharacters (`&`, `<`, `>`) in untrusted runtime strings
/// (GECOS display names, PAM prompts/errors, session names, keyboard layout names)
/// so they can be safely substituted into Pango-markup label/input templates.
pub fn escape_pango_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Complete interactive UI state for `swaywardgreet`.
pub struct GreeterState {
    pub users: Vec<UserEntry>,
    pub selected_user: Option<usize>,
    pub manual_username: Option<String>,
    pub show_users: bool,
    pub allow_manual: bool,

    pub sessions: Vec<Session>,
    pub selected_session: Option<usize>,

    pub power_actions: Vec<PowerAction>,
    power_confirm: Vec<bool>,
    pub pending_power_confirm: Option<(usize, Instant)>,

    pub focus: FocusTarget,
    pub hover: Option<HoverTarget>,
    pub open_dropdown: Option<DropdownKind>,
    pub dropdown_highlight: usize,
    /// Index of the first item shown in an open dropdown popup that is too tall for the
    /// viewport. The layout clamps this and always keeps `dropdown_highlight` in view.
    pub dropdown_scroll: usize,
    pub input_mode: InputMode,
    password: SecretBuf,
    pub visible_buf: String,

    pub auth: AuthState,
    pub input_state: InputState,
    pub highlight_start: u32,
    pub keystrokes: u64,
    pub failed_attempts: u32,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub layout_name: Option<String>,
    pub layout_index: u32,
    pub has_multiple_layouts: bool,

    pub prompt: Option<String>,
    pub status_banner: Option<String>,
    pub error_banner: Option<String>,
    /// Persistent startup/reload config-error banner; kept separate from transient PAM/power
    /// banners so power results or new auth attempts do not wipe it.
    pub config_error_banner: Option<String>,
    pub last_failure: Option<String>,

    eager_session: bool,
    pending_eager_prefill: bool,
    awaiting_prompt_answer: bool,
    starting_session: bool,
    previous_user_before_manual: Option<(Option<usize>, Option<String>)>,

    fail_timeout: Duration,
    clear_after: Duration,
    input_idle_at: Option<Instant>,
    auth_idle_at: Option<Instant>,
    clear_at: Option<Instant>,

    bindings: ParsedBindings,
    rng_state: u64,
}

impl GreeterState {
    /// Construct initial greeter state from config, persisted state, discovered users/sessions,
    /// visible power actions, and an optional startup config-error banner.
    pub fn new(
        config: &Config,
        persisted: &PersistedState,
        users: Vec<UserEntry>,
        sessions: Vec<Session>,
        power_actions: Vec<PowerAction>,
        config_error_banner: Option<String>,
    ) -> Self {
        let user_default = config.user.default.as_deref();
        let persisted_for_user = if config.user.remember_last {
            persisted
        } else {
            &PersistedState::default()
        };
        let selected_user = state_file::resolve_user(user_default, persisted_for_user, &users)
            .and_then(|u| users.iter().position(|x| x.username == u.username));

        let manual_username = if selected_user.is_none() {
            user_default
                .or(persisted_for_user.last_user.as_deref())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        } else {
            None
        };

        let session_default = config.session.default.as_deref();
        let persisted_for_session = if config.session.remember_last {
            persisted
        } else {
            &PersistedState::default()
        };
        let selected_session =
            state_file::resolve_session(session_default, persisted_for_session, &sessions)
                .and_then(|s| sessions.iter().position(|x| x.id == s.id));

        let power_confirm = power_actions
            .iter()
            .map(|&a| config.power.confirm_for(power_kind_from_action(a)))
            .collect();

        // If no user is known at all and manual entry is allowed, start editing the username pill.
        let input_mode =
            if selected_user.is_none() && manual_username.is_none() && config.user.allow_manual {
                InputMode::ManualUsername
            } else {
                InputMode::Password
            };
        let initial_focus = if input_mode == InputMode::ManualUsername {
            FocusTarget::UserPill
        } else {
            FocusTarget::Input
        };

        Self {
            users,
            selected_user,
            manual_username,
            show_users: config.user.show_users,
            allow_manual: config.user.allow_manual,
            sessions,
            selected_session,
            power_actions,
            power_confirm,
            pending_power_confirm: None,
            focus: initial_focus,
            hover: None,
            open_dropdown: None,
            dropdown_highlight: 0,
            dropdown_scroll: 0,
            input_mode,
            password: SecretBuf::new(),
            visible_buf: String::new(),
            auth: AuthState::Idle,
            input_state: InputState::Idle,
            highlight_start: 0,
            keystrokes: 0,
            failed_attempts: 0,
            caps_lock: false,
            num_lock: false,
            layout_name: None,
            layout_index: 0,
            has_multiple_layouts: false,
            prompt: None,
            status_banner: None,
            error_banner: None,
            config_error_banner,
            last_failure: None,
            eager_session: config.general.eager_session,
            pending_eager_prefill: false,
            awaiting_prompt_answer: false,
            starting_session: false,
            previous_user_before_manual: None,
            fail_timeout: Duration::from_millis(config.general.fail_timeout_ms.into()),
            clear_after: Duration::from_millis(config.general.clear_input_after_ms.into()),
            input_idle_at: None,
            auth_idle_at: None,
            clear_at: None,
            bindings: ParsedBindings::from_config(&config.bindings),
            rng_state: 0x9e37_79b9_7f4a_7c15,
        }
    }

    /// Active error banner to display: transient auth/power error if present, else the persistent
    /// startup/reload config-error banner.
    pub fn effective_error_banner(&self) -> Option<&str> {
        self.error_banner
            .as_deref()
            .or(self.config_error_banner.as_deref())
    }

    /// Clear transient PAM/greetd/power banners without touching [`Self::config_error_banner`].
    pub fn clear_transient_banners(&mut self) {
        self.status_banner = None;
        self.error_banner = None;
    }

    /// Number of characters currently in the secret password buffer (tests only).
    #[cfg(test)]
    pub fn password_len(&self) -> usize {
        self.password.len_chars()
    }

    /// Whether the user pill is visible and focusable.
    pub fn show_user_pill(&self) -> bool {
        (self.show_users && !self.users.is_empty()) || self.allow_manual
    }

    /// Whether the session pill is visible and focusable.
    pub fn show_session_pill(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Currently active username (either from discovered `users` or `manual_username`).
    pub fn current_username(&self) -> Option<&str> {
        if let Some(idx) = self.selected_user {
            if let Some(u) = self.users.get(idx) {
                return Some(u.username.as_str());
            }
        }
        self.manual_username.as_deref()
    }

    /// Username to open an eager session for: `None` in lazy mode, and while the user is still
    /// choosing (typing a username or resting on `"Other..."`).
    pub fn eager_username(&self) -> Option<&str> {
        if !self.eager_session || self.user_pill_is_editing() || self.is_on_other_slot() {
            return None;
        }
        self.current_username()
    }

    /// Display name for the active user (GECOS full name if set, else username).
    pub fn current_display_name(&self) -> Option<&str> {
        if let Some(idx) = self.selected_user {
            if let Some(u) = self.users.get(idx) {
                if !u.display_name.is_empty() {
                    return Some(u.display_name.as_str());
                }
                return Some(u.username.as_str());
            }
        }
        self.manual_username.as_deref()
    }

    /// Whether the user pill opens a dropdown of discovered accounts.
    pub fn user_pill_has_dropdown(&self) -> bool {
        self.show_users && !self.users.is_empty()
    }

    /// Whether the user pill is currently in inline text-editing mode.
    pub fn user_pill_is_editing(&self) -> bool {
        self.input_mode == InputMode::ManualUsername
    }

    /// Whether the user pill is currently showing placeholder text while editing.
    pub fn user_pill_is_placeholder(&self) -> bool {
        self.user_pill_is_editing() && self.visible_buf.is_empty()
    }

    /// Display text rendered inside the user pill (shows inline edit buffer + caret while editing).
    pub fn user_pill_display(&self) -> std::borrow::Cow<'_, str> {
        if self.user_pill_is_editing() {
            if self.visible_buf.is_empty() {
                std::borrow::Cow::Borrowed("Username")
            } else {
                std::borrow::Cow::Owned(format!("{}|", self.visible_buf))
            }
        } else {
            std::borrow::Cow::Borrowed(self.user_pill_label())
        }
    }

    /// Items shown in the dropdown popup for `kind`.
    pub fn dropdown_items(&self, kind: DropdownKind) -> Vec<String> {
        match kind {
            DropdownKind::User => {
                if !self.user_pill_has_dropdown() {
                    return Vec::new();
                }
                let mut items: Vec<String> = self
                    .users
                    .iter()
                    .map(|u| {
                        if u.display_name.is_empty() {
                            u.username.clone()
                        } else {
                            u.display_name.clone()
                        }
                    })
                    .collect();
                if self.allow_manual {
                    items.push(OTHER_USER_LABEL.to_owned());
                }
                items
            }
            DropdownKind::Session => self.sessions.iter().map(|s| s.name.clone()).collect(),
        }
    }

    /// Index of the currently active selection inside `kind`'s dropdown, if any.
    pub fn dropdown_selected_index(&self, kind: DropdownKind) -> Option<usize> {
        match kind {
            DropdownKind::User => self.selected_user.or_else(|| {
                (self.allow_manual && self.user_pill_has_dropdown()).then_some(self.users.len())
            }),
            DropdownKind::Session => self.selected_session,
        }
    }

    /// Label rendered inside the user pill when not editing.
    pub fn user_pill_label(&self) -> &str {
        self.current_display_name().unwrap_or(OTHER_USER_LABEL)
    }

    /// Currently selected session, if any.
    pub fn current_session(&self) -> Option<&Session> {
        self.selected_session.and_then(|i| self.sessions.get(i))
    }

    /// Label rendered inside the session pill.
    pub fn session_pill_label(&self) -> Option<&str> {
        self.current_session().map(|s| s.name.as_str())
    }

    /// Whether `power_actions[idx]` currently has an active inline confirm prompt.
    pub fn is_power_confirm_pending(&self, idx: usize) -> bool {
        matches!(self.pending_power_confirm, Some((i, _)) if i == idx)
    }

    /// Label rendered on power button `idx` (switches to `"Reboot?"` etc. while armed).
    #[cfg(test)]
    pub fn power_button_label(&self, idx: usize) -> Option<&'static str> {
        let action = *self.power_actions.get(idx)?;
        if self.is_power_confirm_pending(idx) {
            Some(action.confirm_label())
        } else {
            Some(action.label())
        }
    }

    /// Ordered list of currently visible focusable targets.
    pub fn focus_targets(&self) -> Vec<FocusTarget> {
        let mut out = Vec::with_capacity(3 + self.power_actions.len());
        out.push(FocusTarget::Input);
        if self.show_user_pill() {
            out.push(FocusTarget::UserPill);
        }
        if self.show_session_pill() {
            out.push(FocusTarget::SessionPill);
        }
        for i in 0..self.power_actions.len() {
            out.push(FocusTarget::PowerButton(i));
        }
        out
    }

    /// Read-only view of authentication & input state for `swayward-ui` widgets.
    ///
    /// The ring / input-field is strictly for authentication (password and PAM prompts);
    /// manual username entry happens inline inside the user pill instead.
    pub fn auth_view(&self) -> AuthView<'_> {
        // Pass the `$PROMPT` placeholder rather than raw PAM text so `WidgetCanvas`'s
        // template resolver substitutes it in a single pass with Pango markup escaped
        // (preventing untrusted PAM strings from injecting `$VAR` expansion or markup).
        let prompt_override = self.prompt.as_deref().map(|_| "$PROMPT");
        let visible_text = match self.input_mode {
            InputMode::VisiblePrompt => Some(self.visible_buf.as_str()),
            InputMode::Password | InputMode::ManualUsername => None,
        };
        AuthView {
            auth: self.auth,
            input: self.input_state,
            highlight_start: self.highlight_start,
            password_len: self.password.len_chars(),
            failed_attempts: self.failed_attempts,
            caps_lock: self.caps_lock,
            num_lock: self.num_lock,
            keystrokes: self.keystrokes,
            layout_name: self.layout_name.as_deref(),
            has_multiple_layouts: self.has_multiple_layouts,
            prompt_override,
            focused: self.focus == FocusTarget::Input,
            visible_text,
        }
    }

    /// Resolve a `label` or `input-field` template string using `swayward_ui::textvars` plus all
    /// greeter variables (`$USER`, `$DISPLAY_NAME`, `$SESSION`, `$PROMPT`, `$FAIL`, `$ATTEMPTS`,
    /// `$LAYOUT`, `$TIME`, `$TIME12`).
    ///
    /// PAM prompt/failure, user, display name, and session values are Pango-markup-escaped and
    /// never re-scanned for `$VAR` expansion.
    pub fn resolve_template(&self, template: &str, time: (u32, u32)) -> String {
        let user = escape_pango_markup(self.current_username().unwrap_or(""));
        let display_name = escape_pango_markup(self.current_display_name().unwrap_or(""));
        let session = escape_pango_markup(self.session_pill_label().unwrap_or(""));
        let prompt = escape_pango_markup(self.prompt.as_deref().unwrap_or(""));
        let fail = escape_pango_markup(self.last_failure.as_deref().unwrap_or(""));
        let layout = escape_pango_markup(self.layout_name.as_deref().unwrap_or(""));
        let vars = Vars {
            user: &user,
            desc: &display_name,
            time,
            attempts: self.failed_attempts,
            layout_index: self.layout_index,
            layout_name: &layout,
            fail: &fail,
            pam_prompt: &prompt,
            pam_fail: &fail,
            fprint_prompt: "",
            fprint_fail: "",
        };
        let extra = [
            ("$DISPLAY_NAME", display_name.as_str()),
            ("$SESSION", session.as_str()),
            ("$PROMPT", prompt.as_str()),
        ];
        textvars::substitute_with_extra(template, &vars, &extra)
    }

    /// Earliest pending timer deadline, for scheduling the calloop timer.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.input_idle_at,
            self.auth_idle_at,
            self.clear_at,
            self.pending_power_confirm.map(|(_, d)| d),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Advance timers to `now`. Returns `true` if any visible state changed and a redraw is needed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some((_, deadline)) = self.pending_power_confirm {
            if now >= deadline {
                self.pending_power_confirm = None;
                changed = true;
            }
        }
        if let Some(t) = self.input_idle_at {
            if now >= t {
                self.input_idle_at = None;
                self.input_state = InputState::Idle;
                changed = true;
            }
        }
        if let Some(t) = self.auth_idle_at {
            if now >= t {
                self.auth_idle_at = None;
                if self.auth == AuthState::Invalid {
                    self.auth = AuthState::Idle;
                    changed = true;
                }
            }
        }
        if let Some(t) = self.clear_at {
            if now >= t {
                self.clear_at = None;
                let mut cleared = false;
                if !self.password.is_empty() {
                    self.password.clear();
                    cleared = true;
                }
                if self.input_mode != InputMode::Password && !self.visible_buf.is_empty() {
                    self.visible_buf.clear();
                    cleared = true;
                }
                if cleared {
                    self.input_state = InputState::Clear;
                    self.input_idle_at = Some(now + INPUT_IDLE_TIMEOUT);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Apply an incoming [`GreetdEvent`] from the worker thread. Returns `true` if redraw is
    /// needed.
    pub fn on_greetd_event(&mut self, event: GreetdEvent, now: Instant) -> bool {
        match event {
            GreetdEvent::Prompt { secret, message } => {
                // Leaving a user for manual entry cancels their session, so this prompt raced the
                // cancel. Applying it would end the edit and send the rest of the username to the
                // password field.
                if self.user_pill_is_editing() || self.is_on_other_slot() {
                    return false;
                }
                // In eager mode, a pre-submitted secret is already queued for the first Secret
                // prompt; merge the prompt text and stay Validating instead of resetting to Idle.
                if self.auth == AuthState::Validating && self.pending_eager_prefill && secret {
                    self.pending_eager_prefill = false;
                    self.prompt = Some(message);
                    return true;
                }
                // Keep a password typed before the first prompt arrived. Follow-up prompts ask
                // for something else.
                let follow_up = self.awaiting_prompt_answer || self.auth == AuthState::Validating;
                if !secret || follow_up || self.input_mode != InputMode::Password {
                    self.password.clear();
                }
                self.pending_eager_prefill = false;
                self.pending_power_confirm = None;
                self.prompt = Some(message);
                self.awaiting_prompt_answer = true;
                // Preserve AuthState::Invalid during fail_timeout when an eager session re-arms
                // right after AuthFailed so the user still sees the failure ring.
                if self.auth != AuthState::Invalid {
                    self.auth = AuthState::Idle;
                    self.auth_idle_at = None;
                }
                self.open_dropdown = None;
                self.visible_buf.clear();
                self.input_mode = if secret {
                    InputMode::Password
                } else {
                    InputMode::VisiblePrompt
                };
                self.focus = FocusTarget::Input;
                true
            }
            GreetdEvent::Info(msg) => {
                self.status_banner = Some(msg);
                true
            }
            GreetdEvent::ErrorBanner(msg) => {
                self.error_banner = Some(msg);
                true
            }
            GreetdEvent::PrefillConsumed => {
                self.pending_eager_prefill = false;
                false
            }
            GreetdEvent::AuthSucceeded { .. } => {
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.starting_session = true;
                self.auth = AuthState::Idle;
                self.auth_idle_at = None;
                self.clear_transient_banners();
                self.password.clear();
                self.visible_buf.clear();
                true
            }
            GreetdEvent::SessionStarted => {
                self.starting_session = false;
                self.password.clear();
                self.visible_buf.clear();
                false
            }
            GreetdEvent::AuthFailed(msg) => {
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.starting_session = false;
                self.auth = AuthState::Invalid;
                self.failed_attempts = self.failed_attempts.saturating_add(1);
                self.last_failure = Some(msg);
                // Keep the banners: PAM explains the failure there (e.g. account lockout). The
                // next keystroke or submit clears them.
                self.prompt = None;
                self.input_mode = InputMode::Password;
                self.password.clear();
                self.visible_buf.clear();
                self.auth_idle_at = Some(now + self.fail_timeout);
                true
            }
            GreetdEvent::Error(msg) | GreetdEvent::Fatal(msg) => {
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.starting_session = false;
                self.auth = AuthState::Idle;
                self.auth_idle_at = None;
                self.status_banner = None;
                self.error_banner = Some(msg);
                self.prompt = None;
                self.password.clear();
                if self.input_mode != InputMode::ManualUsername {
                    self.input_mode = InputMode::Password;
                    self.visible_buf.clear();
                }
                true
            }
            GreetdEvent::Cancelled => {
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.starting_session = false;
                self.auth = AuthState::Idle;
                self.auth_idle_at = None;
                self.clear_transient_banners();
                self.prompt = None;
                self.password.clear();
                if self.input_mode != InputMode::ManualUsername {
                    self.input_mode = InputMode::Password;
                    self.visible_buf.clear();
                }
                true
            }
        }
    }

    /// Handle a key press event.
    pub fn on_key(
        &mut self,
        keysym: Keysym,
        utf8: Option<&str>,
        mods: KeyModifiers,
        now: Instant,
    ) -> UiAction {
        // Esc always works, even while Validating, so in-flight auth can be cancelled.
        if keysym == Keysym::Escape {
            return self.handle_escape(now);
        }

        // Quick keys (when not holding Ctrl/Alt/Logo, and not validating).
        if self.auth != AuthState::Validating && !mods.ctrl && !mods.alt && !mods.logo {
            if self.bindings.cycle_user == Some(keysym) {
                if self.show_user_pill() {
                    self.open_dropdown = None;
                    self.focus = FocusTarget::UserPill;
                }
                return self.cycle_user(1);
            }
            if self.bindings.cycle_session == Some(keysym) {
                let pending_user = self.leave_user_pill_edit();
                if self.show_session_pill() {
                    self.open_dropdown = None;
                    self.focus = FocusTarget::SessionPill;
                }
                let action = self.cycle_session(1);
                return pending_user.unwrap_or(action);
            }
            if self.bindings.focus_power == Some(keysym) {
                return self.focus_power_bar();
            }
        }

        // Focus traversal: Tab / Shift+Tab (ISO_Left_Tab).
        if keysym == Keysym::ISO_Left_Tab || (keysym == Keysym::Tab && mods.shift) {
            return self.move_focus(-1);
        }
        if keysym == Keysym::Tab {
            if self.focus == FocusTarget::UserPill
                && self.input_mode == InputMode::ManualUsername
                && !self.visible_buf.trim().is_empty()
            {
                return self.commit_manual_username();
            }
            return self.move_focus(1);
        }

        if self.auth == AuthState::Validating {
            return UiAction::None;
        }

        // If a dropdown is open, route navigation/selection keys to it regardless of focus.
        if let Some(kind) = self.open_dropdown {
            return self.handle_dropdown_key(kind, keysym);
        }

        match self.focus {
            FocusTarget::Input => self.handle_input_key(keysym, utf8, mods, now),
            FocusTarget::UserPill => self.handle_user_pill_key(keysym, utf8, mods, now),
            FocusTarget::SessionPill => self.handle_session_pill_key(keysym),
            FocusTarget::PowerButton(idx) => self.handle_power_key(idx, keysym, now),
        }
    }

    /// Focus the input field directly (e.g. from a pointer click).
    pub fn focus_input(&mut self) -> UiAction {
        let had_confirm = self.pending_power_confirm.take().is_some();
        let had_dropdown = self.open_dropdown.take().is_some();
        let was_editing = self.input_mode == InputMode::ManualUsername;
        let pending_user = self.leave_user_pill_edit();
        let focus_changed = self.focus != FocusTarget::Input;
        self.focus = FocusTarget::Input;
        if let Some(action) = pending_user {
            return action;
        }
        if focus_changed || had_confirm || had_dropdown || was_editing {
            UiAction::Redraw
        } else {
            UiAction::None
        }
    }

    /// Activate the user pill: open/close user dropdown, or edit username inline when on
    /// `"Other…"` or when there is no account list.
    pub fn activate_user_pill(&mut self) -> UiAction {
        self.pending_power_confirm = None;
        self.focus = FocusTarget::UserPill;
        if self.user_pill_is_editing() {
            return UiAction::Redraw;
        }
        if self.is_on_other_slot() {
            return self.enter_manual_username();
        }
        if self.user_pill_has_dropdown() {
            return self.toggle_dropdown(DropdownKind::User);
        }
        if self.allow_manual {
            return self.enter_manual_username();
        }
        UiAction::None
    }

    /// Activate the session pill: open/close the session dropdown menu.
    pub fn activate_session_pill(&mut self) -> UiAction {
        self.pending_power_confirm = None;
        let pending_user = self.leave_user_pill_edit();
        if self.sessions.is_empty() {
            return pending_user.unwrap_or(UiAction::None);
        }
        self.focus = FocusTarget::SessionPill;
        let action = self.toggle_dropdown(DropdownKind::Session);
        pending_user.unwrap_or(action)
    }

    /// Toggle the dropdown popup for `kind`.
    pub fn toggle_dropdown(&mut self, kind: DropdownKind) -> UiAction {
        self.hover = None;
        if self.open_dropdown == Some(kind) {
            self.open_dropdown = None;
            return UiAction::Redraw;
        }
        let count = self.dropdown_items(kind).len();
        if count == 0 {
            return UiAction::None;
        }
        self.open_dropdown = Some(kind);
        self.dropdown_highlight = self
            .dropdown_selected_index(kind)
            .unwrap_or(0)
            .min(count.saturating_sub(1));
        self.dropdown_scroll = 0;
        self.focus = match kind {
            DropdownKind::User => FocusTarget::UserPill,
            DropdownKind::Session => FocusTarget::SessionPill,
        };
        UiAction::Redraw
    }

    /// Select item `idx` from an open dropdown and close the popup.
    pub fn select_dropdown_item(&mut self, kind: DropdownKind, idx: usize) -> UiAction {
        self.open_dropdown = None;
        self.dropdown_scroll = 0;
        self.hover = None;
        self.pending_power_confirm = None;
        match kind {
            DropdownKind::Session => {
                if idx >= self.sessions.len() {
                    return UiAction::Redraw;
                }
                self.selected_session = Some(idx);
                self.focus = FocusTarget::Input;
                UiAction::Redraw
            }
            DropdownKind::User => {
                if self.starting_session {
                    return UiAction::Redraw;
                }
                let n_users = if self.show_users { self.users.len() } else { 0 };
                if idx < n_users {
                    let had_active_pam =
                        self.awaiting_prompt_answer || self.auth == AuthState::Validating;
                    let changed = self.selected_user != Some(idx) || self.manual_username.is_some();
                    self.selected_user = Some(idx);
                    self.manual_username = None;
                    self.previous_user_before_manual = None;
                    self.visible_buf.clear();
                    self.input_mode = InputMode::Password;
                    self.focus = FocusTarget::Input;
                    if changed || had_active_pam {
                        self.password.clear();
                        self.clear_at = None;
                        self.pending_eager_prefill = false;
                        self.awaiting_prompt_answer = false;
                        self.clear_transient_banners();
                        self.prompt = None;
                        self.auth = AuthState::Idle;
                        self.auth_idle_at = None;
                        return UiAction::UserChanged {
                            username: self.users[idx].username.clone(),
                        };
                    }
                    UiAction::Redraw
                } else if idx == n_users && self.allow_manual {
                    self.enter_manual_username()
                } else {
                    UiAction::Redraw
                }
            }
        }
    }

    /// Cycle the user selection by `delta` (`+1` forward, `-1` backward).
    /// Includes the `"Other..."` slot when `allow_manual` is enabled.
    pub fn cycle_user(&mut self, delta: i32) -> UiAction {
        if !self.show_user_pill() || self.starting_session {
            return UiAction::None;
        }
        self.pending_power_confirm = None;

        let n_users = if self.show_users { self.users.len() } else { 0 };
        if n_users == 0 {
            if self.user_pill_is_editing() {
                return UiAction::None;
            }
            if self.allow_manual {
                return self.enter_manual_username();
            }
            return UiAction::None;
        }

        let total_slots = n_users + usize::from(self.allow_manual);
        if total_slots <= 1 {
            return UiAction::None;
        }

        let current_slot = self.selected_user.unwrap_or(n_users);
        let step = delta.rem_euclid(total_slots as i32) as usize;
        let next_slot = (current_slot + step) % total_slots;

        let had_active_pam = self.awaiting_prompt_answer || self.auth == AuthState::Validating;

        if next_slot < n_users {
            let changed = self.selected_user != Some(next_slot);
            self.selected_user = Some(next_slot);
            self.manual_username = None;
            self.previous_user_before_manual = None;
            if self.input_mode != InputMode::Password {
                self.visible_buf.clear();
                self.input_mode = InputMode::Password;
            }
            if changed || had_active_pam {
                self.password.clear();
                self.clear_at = None;
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.clear_transient_banners();
                self.prompt = None;
                self.auth = AuthState::Idle;
                self.auth_idle_at = None;
                return UiAction::UserChanged {
                    username: self.users[next_slot].username.clone(),
                };
            }
            UiAction::Redraw
        } else {
            // Landed on the `"Other..."` virtual slot: snapshot the previous real user so Esc
            // can restore it even before Enter is pressed, and cancel any active PAM conversation.
            if self.current_username().is_some() {
                self.previous_user_before_manual =
                    Some((self.selected_user, self.manual_username.clone()));
            }
            self.selected_user = None;
            self.manual_username = None;
            self.password.clear();
            self.visible_buf.clear();
            self.clear_at = None;
            self.clear_transient_banners();
            self.input_mode = InputMode::Password;
            // An eager session may be blocked in PAM without having prompted yet.
            if had_active_pam || self.eager_session {
                self.pending_eager_prefill = false;
                self.awaiting_prompt_answer = false;
                self.prompt = None;
                self.auth = AuthState::Idle;
                self.auth_idle_at = None;
                return UiAction::CancelAuth;
            }
            UiAction::Redraw
        }
    }

    /// Cycle the session selection by `delta` (`+1` forward, `-1` backward).
    pub fn cycle_session(&mut self, delta: i32) -> UiAction {
        let len = self.sessions.len();
        if len == 0 {
            return UiAction::None;
        }
        self.pending_power_confirm = None;
        let current = self.selected_session.unwrap_or(0);
        let step = delta.rem_euclid(len as i32) as usize;
        let next = (current + step) % len;
        self.selected_session = Some(next);
        UiAction::Redraw
    }

    /// Activate power button `idx` (respecting inline 2-press confirm).
    pub fn activate_power_button(&mut self, idx: usize, now: Instant) -> UiAction {
        let Some(&action) = self.power_actions.get(idx) else {
            return UiAction::None;
        };
        self.open_dropdown = None;
        self.hover = None;
        // Drop the user change if this ends a username edit: re-arming an eager session now would
        // bring up a prompt that takes the focus and disarms the confirm.
        let _ = self.leave_user_pill_edit();
        self.focus = FocusTarget::PowerButton(idx);

        let needs_confirm = self.power_confirm.get(idx).copied().unwrap_or(false);
        if !needs_confirm {
            self.pending_power_confirm = None;
            return UiAction::RunPower(action);
        }

        if let Some((armed_idx, deadline)) = self.pending_power_confirm {
            if armed_idx == idx && now < deadline {
                self.pending_power_confirm = None;
                return UiAction::RunPower(action);
            }
        }

        self.pending_power_confirm = Some((idx, now + POWER_CONFIRM_TIMEOUT));
        UiAction::Redraw
    }

    /// Clear any armed inline power confirmation or open dropdown (e.g. pointer click outside
    /// controls).
    pub fn clear_pending_power_confirm(&mut self) -> UiAction {
        let mut changed = self.pending_power_confirm.take().is_some();
        if self.open_dropdown.take().is_some() {
            changed = true;
        }
        if self.input_mode == InputMode::ManualUsername {
            if !self.visible_buf.trim().is_empty() {
                return self.commit_manual_username();
            }
            let restored = self.cancel_manual_username();
            self.focus = FocusTarget::Input;
            if let Some(action) = restored {
                return action;
            }
            changed = true;
        }
        if changed {
            UiAction::Redraw
        } else {
            UiAction::None
        }
    }

    /// Enter `ManualUsername` editing mode inline inside the user pill.
    pub fn enter_manual_username(&mut self) -> UiAction {
        if !self.allow_manual {
            return UiAction::None;
        }
        self.pending_power_confirm = None;
        self.open_dropdown = None;
        // Preserve any snapshot already taken when cycling onto `"Other..."`.
        if self.current_username().is_some() {
            self.previous_user_before_manual =
                Some((self.selected_user, self.manual_username.clone()));
        }
        self.selected_user = None;
        self.password.clear();
        self.clear_at = None;
        self.clear_transient_banners();
        let had_active_pam = self.awaiting_prompt_answer || self.auth == AuthState::Validating;
        self.pending_eager_prefill = false;
        self.awaiting_prompt_answer = false;
        self.prompt = None;
        self.auth = AuthState::Idle;
        self.auth_idle_at = None;
        self.visible_buf = self.manual_username.clone().unwrap_or_default();
        self.input_mode = InputMode::ManualUsername;
        self.focus = FocusTarget::UserPill;
        self.input_state = InputState::Idle;
        // An eager session may be blocked in PAM without having prompted yet.
        if had_active_pam || self.eager_session {
            UiAction::CancelAuth
        } else {
            UiAction::Redraw
        }
    }

    fn commit_manual_username(&mut self) -> UiAction {
        let trimmed = self.visible_buf.trim().to_owned();
        if trimmed.is_empty() {
            return UiAction::None;
        }
        self.selected_user = None;
        self.manual_username = Some(trimmed.clone());
        self.previous_user_before_manual = None;
        self.visible_buf.clear();
        self.password.clear();
        self.input_mode = InputMode::Password;
        self.focus = FocusTarget::Input;
        self.input_state = InputState::Idle;
        self.input_idle_at = None;
        self.clear_at = None;
        UiAction::UserChanged { username: trimmed }
    }

    fn leave_user_pill_edit(&mut self) -> Option<UiAction> {
        if self.input_mode != InputMode::ManualUsername {
            return None;
        }
        if !self.visible_buf.trim().is_empty() {
            let trimmed = self.visible_buf.trim().to_owned();
            self.selected_user = None;
            self.manual_username = Some(trimmed.clone());
            self.previous_user_before_manual = None;
            self.visible_buf.clear();
            self.password.clear();
            self.input_mode = InputMode::Password;
            self.input_state = InputState::Idle;
            self.input_idle_at = None;
            self.clear_at = None;
            Some(UiAction::UserChanged { username: trimmed })
        } else {
            self.cancel_manual_username()
        }
    }

    /// Restore the user from before manual entry. In eager mode returns `UserChanged` for them,
    /// because entering the edit cancelled their session.
    fn cancel_manual_username(&mut self) -> Option<UiAction> {
        if let Some((prev_idx, prev_manual)) = self.previous_user_before_manual.take() {
            self.selected_user = prev_idx;
            self.manual_username = prev_manual;
        }
        self.visible_buf.clear();
        self.input_mode = InputMode::Password;
        let username = self.eager_username()?.to_owned();
        Some(UiAction::UserChanged { username })
    }

    fn is_on_other_slot(&self) -> bool {
        self.allow_manual && self.selected_user.is_none() && self.manual_username.is_none()
    }

    fn focus_power_bar(&mut self) -> UiAction {
        if self.power_actions.is_empty() {
            return UiAction::None;
        }
        let pending_user = self.leave_user_pill_edit();
        self.pending_power_confirm = None;
        self.open_dropdown = None;
        self.focus = match self.focus {
            FocusTarget::PowerButton(i) => {
                FocusTarget::PowerButton((i + 1) % self.power_actions.len())
            }
            _ => FocusTarget::PowerButton(0),
        };
        pending_user.unwrap_or(UiAction::Redraw)
    }

    fn move_focus(&mut self, delta: i32) -> UiAction {
        let targets = self.focus_targets();
        if targets.is_empty() {
            return UiAction::None;
        }
        let pending_user = self.leave_user_pill_edit();
        self.pending_power_confirm = None;
        self.open_dropdown = None;
        let current = targets.iter().position(|&t| t == self.focus).unwrap_or(0);
        let step = delta.rem_euclid(targets.len() as i32) as usize;
        self.focus = targets[(current + step) % targets.len()];
        pending_user.unwrap_or(UiAction::Redraw)
    }

    fn handle_escape(&mut self, now: Instant) -> UiAction {
        // First Escape closes an open dropdown without disturbing password entry.
        if self.open_dropdown.take().is_some() {
            return UiAction::Redraw;
        }

        self.pending_power_confirm = None;
        self.focus = FocusTarget::Input;

        let was_in_flight = self.auth == AuthState::Validating || self.awaiting_prompt_answer;

        let restored = if self.input_mode == InputMode::ManualUsername || self.is_on_other_slot() {
            self.cancel_manual_username()
        } else {
            None
        };

        self.password.clear();
        self.visible_buf.clear();
        self.clear_transient_banners();
        self.input_state = InputState::Clear;
        self.clear_at = None;
        self.input_idle_at = Some(now + INPUT_IDLE_TIMEOUT);

        if was_in_flight {
            self.auth = AuthState::Idle;
            self.auth_idle_at = None;
            self.pending_eager_prefill = false;
            self.awaiting_prompt_answer = false;
            self.prompt = None;
            self.input_mode = InputMode::Password;
            return UiAction::CancelAuth;
        }

        restored.unwrap_or(UiAction::Redraw)
    }

    fn handle_input_key(
        &mut self,
        keysym: Keysym,
        utf8: Option<&str>,
        mods: KeyModifiers,
        now: Instant,
    ) -> UiAction {
        match keysym {
            Keysym::Return | Keysym::KP_Enter => return self.submit_input(),
            Keysym::j | Keysym::m | Keysym::d if mods.ctrl => return self.submit_input(),
            Keysym::BackSpace | Keysym::Delete if mods.ctrl => self.clear_active_buffer(now),
            Keysym::c | Keysym::u | Keysym::a if mods.ctrl => self.clear_active_buffer(now),
            Keysym::BackSpace | Keysym::Delete => self.pop_char(now),
            Keysym::Caps_Lock
            | Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Meta_L
            | Keysym::Meta_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R => {
                self.input_state = InputState::Neutral;
                self.clear_at = Some(now + self.clear_after);
            }
            _ => {
                let Some(text) = utf8.filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                else {
                    return UiAction::None;
                };
                if !self.push_text(text, now) {
                    return UiAction::None;
                }
            }
        }
        self.input_idle_at = Some(now + INPUT_IDLE_TIMEOUT);
        UiAction::Redraw
    }

    fn handle_dropdown_key(&mut self, kind: DropdownKind, keysym: Keysym) -> UiAction {
        let count = self.dropdown_items(kind).len();
        if count == 0 {
            self.open_dropdown = None;
            return UiAction::Redraw;
        }
        self.dropdown_highlight = self.dropdown_highlight.min(count - 1);
        match keysym {
            Keysym::Up | Keysym::Left => {
                self.dropdown_highlight = (self.dropdown_highlight + count - 1) % count;
                UiAction::Redraw
            }
            Keysym::Down | Keysym::Right => {
                self.dropdown_highlight = (self.dropdown_highlight + 1) % count;
                UiAction::Redraw
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                self.select_dropdown_item(kind, self.dropdown_highlight)
            }
            _ => UiAction::None,
        }
    }

    fn handle_user_pill_key(
        &mut self,
        keysym: Keysym,
        utf8: Option<&str>,
        mods: KeyModifiers,
        now: Instant,
    ) -> UiAction {
        if self.input_mode == InputMode::ManualUsername {
            return match keysym {
                Keysym::Return | Keysym::KP_Enter => self.commit_manual_username(),
                Keysym::j | Keysym::m if mods.ctrl => self.commit_manual_username(),
                Keysym::BackSpace | Keysym::Delete if mods.ctrl => {
                    self.visible_buf.clear();
                    UiAction::Redraw
                }
                Keysym::c | Keysym::u | Keysym::a if mods.ctrl => {
                    self.visible_buf.clear();
                    UiAction::Redraw
                }
                Keysym::BackSpace | Keysym::Delete => {
                    self.visible_buf.pop();
                    UiAction::Redraw
                }
                _ => {
                    let Some(text) =
                        utf8.filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                    else {
                        return UiAction::None;
                    };
                    if self.visible_buf.len() + text.len() > MAX_VISIBLE_INPUT_BYTES {
                        return UiAction::None;
                    }
                    self.visible_buf.push_str(text);
                    self.clear_at = Some(now + self.clear_after);
                    UiAction::Redraw
                }
            };
        }

        match keysym {
            Keysym::Left => self.cycle_user(-1),
            Keysym::Right => self.cycle_user(1),
            Keysym::Up | Keysym::Down | Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                self.activate_user_pill()
            }
            Keysym::e | Keysym::E if self.allow_manual => self.enter_manual_username(),
            _ => UiAction::None,
        }
    }

    fn handle_session_pill_key(&mut self, keysym: Keysym) -> UiAction {
        match keysym {
            Keysym::Left => self.cycle_session(-1),
            Keysym::Right => self.cycle_session(1),
            Keysym::Up | Keysym::Down | Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                self.activate_session_pill()
            }
            _ => UiAction::None,
        }
    }

    fn handle_power_key(&mut self, idx: usize, keysym: Keysym, now: Instant) -> UiAction {
        let len = self.power_actions.len();
        if len == 0 {
            return UiAction::None;
        }
        match keysym {
            Keysym::Left | Keysym::Up => {
                self.pending_power_confirm = None;
                self.focus = FocusTarget::PowerButton((idx + len - 1) % len);
                UiAction::Redraw
            }
            Keysym::Right | Keysym::Down => {
                self.pending_power_confirm = None;
                self.focus = FocusTarget::PowerButton((idx + 1) % len);
                UiAction::Redraw
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                self.activate_power_button(idx, now)
            }
            _ => UiAction::None,
        }
    }

    fn submit_input(&mut self) -> UiAction {
        let Some(session) = self.current_session().filter(|s| !s.cmd.is_empty()) else {
            self.error_banner = Some("No Wayland sessions available".to_owned());
            return UiAction::Redraw;
        };
        let (session_cmd, session_env) = (session.cmd.clone(), session.env.clone());

        if self.awaiting_prompt_answer {
            self.awaiting_prompt_answer = false;
            self.pending_eager_prefill = false;
            self.clear_transient_banners();
            self.auth = AuthState::Validating;
            self.input_state = InputState::Idle;
            self.input_idle_at = None;
            self.clear_at = None;
            self.auth_idle_at = None;
            return match self.input_mode {
                InputMode::VisiblePrompt => {
                    let text = std::mem::take(&mut self.visible_buf);
                    self.input_mode = InputMode::Password;
                    UiAction::SubmitAnswer {
                        response: Some(text),
                        secret: None,
                        session_cmd,
                        session_env,
                    }
                }
                InputMode::Password => {
                    let secret = self.password.take();
                    UiAction::SubmitAnswer {
                        response: None,
                        secret: Some(secret),
                        session_cmd,
                        session_env,
                    }
                }
                InputMode::ManualUsername => unreachable!(),
            };
        }

        let Some(username) = self.current_username().map(ToOwned::to_owned) else {
            if self.allow_manual {
                return self.enter_manual_username();
            }
            self.error_banner = Some("No user selected".to_owned());
            return UiAction::Redraw;
        };

        let secret = self.password.take();
        self.clear_transient_banners();
        self.pending_eager_prefill = self.eager_session;
        self.auth = AuthState::Validating;
        self.input_state = InputState::Idle;
        self.input_idle_at = None;
        self.clear_at = None;
        self.auth_idle_at = None;
        UiAction::SubmitPassword {
            username,
            secret,
            session_cmd,
            session_env,
        }
    }

    fn clear_active_buffer(&mut self, _now: Instant) {
        self.clear_transient_banners();
        match self.input_mode {
            InputMode::Password | InputMode::ManualUsername => self.password.clear(),
            InputMode::VisiblePrompt => self.visible_buf.clear(),
        }
        self.input_state = InputState::Clear;
        self.clear_at = None;
    }

    fn pop_char(&mut self, now: Instant) {
        self.clear_transient_banners();
        let empty = match self.input_mode {
            InputMode::Password | InputMode::ManualUsername => {
                self.password.pop_char();
                self.password.is_empty()
            }
            InputMode::VisiblePrompt => {
                self.visible_buf.pop();
                self.visible_buf.is_empty()
            }
        };
        self.keystrokes += 1;
        if empty {
            self.input_state = InputState::Clear;
            self.clear_at = None;
        } else {
            self.input_state = InputState::Backspace;
            self.clear_at = Some(now + self.clear_after);
            self.advance_highlight();
        }
    }

    fn push_text(&mut self, text: &str, now: Instant) -> bool {
        let accepted = match self.input_mode {
            InputMode::Password | InputMode::ManualUsername => self.password.push_str(text),
            InputMode::VisiblePrompt => {
                if self.visible_buf.len() + text.len() <= MAX_VISIBLE_INPUT_BYTES {
                    self.visible_buf.push_str(text);
                    true
                } else {
                    false
                }
            }
        };
        if accepted {
            self.clear_transient_banners();
            self.keystrokes += 1;
            self.input_state = InputState::Letter;
            self.clear_at = Some(now + self.clear_after);
            self.advance_highlight();
        }
        accepted
    }

    fn advance_highlight(&mut self) {
        // xorshift64* for deterministic, dependency-free highlight jumps (1/4 to 3/4 of a turn).
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        let r = ((x.wrapping_mul(0x2545_f491_4f6c_dd1d)) >> 32) as u32;
        self.highlight_start = (self.highlight_start + (r % 1024) + 512) % 2048;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn user(name: &str, display: &str, uid: u32) -> UserEntry {
        UserEntry {
            username: name.into(),
            display_name: display.into(),
            uid,
            home: PathBuf::from(format!("/home/{name}")),
            shell: PathBuf::from("/bin/bash"),
        }
    }

    fn session(id: &str, name: &str, cmd: &str) -> Session {
        Session {
            id: id.into(),
            name: name.into(),
            cmd: vec![cmd.into()],
            env: vec!["XDG_SESSION_TYPE=wayland".into()],
            desktop_names: vec![name.into()],
        }
    }

    fn base_state() -> GreeterState {
        let mut cfg = Config::default();
        cfg.power.confirm = true;
        GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice", 1000), user("bob", "Bob", 1001)],
            vec![
                session("swayward.desktop", "Swayward", "swayward"),
                session("niri.desktop", "Niri", "niri"),
            ],
            vec![
                PowerAction::Suspend,
                PowerAction::Reboot,
                PowerAction::Poweroff,
            ],
            None,
        )
    }

    #[test]
    fn tab_and_shift_tab_traverse_and_wrap() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        assert_eq!(st.focus, FocusTarget::Input);
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::UserPill);
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::SessionPill);
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(0));
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(1));
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(2));
        st.on_key(Keysym::Tab, None, none, now);
        assert_eq!(st.focus, FocusTarget::Input);

        // Shift+Tab (both ISO_Left_Tab and Tab+shift) wraps backward.
        st.on_key(Keysym::ISO_Left_Tab, None, shift, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(2));
        st.on_key(Keysym::Tab, None, shift, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(1));
    }

    #[test]
    fn tab_skips_hidden_controls() {
        let mut cfg = Config::default();
        cfg.user.show_users = false;
        cfg.user.allow_manual = false;
        let mut st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![],
            vec![],
            vec![PowerAction::Reboot],
            None,
        );
        let now = Instant::now();
        assert!(!st.show_user_pill());
        assert!(!st.show_session_pill());
        assert_eq!(st.focus, FocusTarget::Input);

        st.on_key(Keysym::Tab, None, KeyModifiers::default(), now);
        assert_eq!(st.focus, FocusTarget::PowerButton(0));
        st.on_key(Keysym::Tab, None, KeyModifiers::default(), now);
        assert_eq!(st.focus, FocusTarget::Input);
    }

    #[test]
    fn user_and_session_cycling_with_arrows_and_quick_keys() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        assert_eq!(st.current_username(), Some("alice"));
        // Quick key F2 cycles user -> bob -> Other... -> alice.
        match st.on_key(Keysym::F2, None, none, now) {
            UiAction::UserChanged { username } => assert_eq!(username, "bob"),
            other => panic!("expected UserChanged, got {other:?}"),
        }
        // Next F2 lands on "Other..."
        assert!(matches!(
            st.on_key(Keysym::F2, None, none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.user_pill_label(), OTHER_USER_LABEL);
        // Next F2 wraps back to alice.
        match st.on_key(Keysym::F2, None, none, now) {
            UiAction::UserChanged { username } => assert_eq!(username, "alice"),
            other => panic!("expected UserChanged, got {other:?}"),
        }

        // Quick key F3 cycles session.
        assert_eq!(st.session_pill_label(), Some("Swayward"));
        assert!(matches!(
            st.on_key(Keysym::F3, None, none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.session_pill_label(), Some("Niri"));

        // Quick key F10 focuses power bar.
        assert!(matches!(
            st.on_key(Keysym::F10, None, none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.focus, FocusTarget::PowerButton(0));

        // Arrows on SessionPill cycle sessions.
        st.focus = FocusTarget::SessionPill;
        st.on_key(Keysym::Left, None, none, now);
        assert_eq!(st.session_pill_label(), Some("Swayward"));
    }

    #[test]
    fn manual_username_entry_confirm_and_cancel() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        assert_eq!(st.current_username(), Some("alice"));
        st.focus = FocusTarget::UserPill;
        // Press 'e' on UserPill to enter ManualUsername mode inline inside UserPill (ring
        // untouched).
        assert!(matches!(
            st.on_key(Keysym::e, Some("e"), none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.focus, FocusTarget::UserPill);
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert!(st.user_pill_is_editing());
        assert_eq!(st.user_pill_display(), "Username");
        assert_eq!(st.auth_view().visible_text, None);
        assert_eq!(st.auth_view().prompt_override, None);
        assert!(!st.auth_view().focused);

        // Type "charlie" directly into the user pill.
        for ch in "charlie".chars() {
            let s = ch.to_string();
            st.on_key(Keysym::from(ch as u32), Some(&s), none, now);
        }
        assert_eq!(st.user_pill_display(), "charlie|");
        assert_eq!(st.auth_view().visible_text, None);

        // Esc cancels and restores previous user ("alice") and returns focus to the password ring.
        st.on_key(Keysym::Escape, None, none, now);
        assert_eq!(st.input_mode, InputMode::Password);
        assert_eq!(st.focus, FocusTarget::Input);
        assert_eq!(st.current_username(), Some("alice"));

        // Open User dropdown, navigate to "Other...", press Enter -> inline edit in UserPill,
        // type "dave", Enter confirms and focuses the password ring.
        st.focus = FocusTarget::UserPill;
        st.on_key(Keysym::Return, None, none, now); // opens dropdown (highlight = 0: alice)
        assert_eq!(st.open_dropdown, Some(DropdownKind::User));
        st.on_key(Keysym::Down, None, none, now); // bob
        st.on_key(Keysym::Down, None, none, now); // Other...
        st.on_key(Keysym::Return, None, none, now); // enters ManualUsername in UserPill
        assert_eq!(st.open_dropdown, None);
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert_eq!(st.focus, FocusTarget::UserPill);

        for ch in "dave".chars() {
            let s = ch.to_string();
            st.on_key(Keysym::from(ch as u32), Some(&s), none, now);
        }
        match st.on_key(Keysym::Return, None, none, now) {
            UiAction::UserChanged { username } => assert_eq!(username, "dave"),
            other => panic!("expected UserChanged, got {other:?}"),
        }
        assert_eq!(st.input_mode, InputMode::Password);
        assert_eq!(st.focus, FocusTarget::Input);
        assert_eq!(st.current_username(), Some("dave"));
        assert_eq!(st.user_pill_label(), "dave");
        assert_eq!(st.auth_view().visible_text, None);
    }

    #[test]
    fn inline_two_press_power_confirm_and_expiry() {
        let mut st = base_state();
        let t0 = Instant::now();
        let none = KeyModifiers::default();

        st.focus = FocusTarget::PowerButton(1); // Reboot
        assert_eq!(st.power_button_label(1), Some("Reboot"));

        // 1st press arms confirm for 3s.
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, t0),
            UiAction::Redraw
        ));
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        assert_eq!(st.next_deadline(), Some(t0 + POWER_CONFIRM_TIMEOUT));

        // 2nd press within 3s fires RunPower(Reboot).
        let t1 = t0 + Duration::from_secs(1);
        match st.on_key(Keysym::Return, None, none, t1) {
            UiAction::RunPower(PowerAction::Reboot) => {}
            other => panic!("expected RunPower(Reboot), got {other:?}"),
        }
        assert_eq!(st.power_button_label(1), Some("Reboot"));

        // Arm again and let 3s expire via tick().
        st.on_key(Keysym::space, Some(" "), none, t1);
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        assert!(!st.tick(t1 + Duration::from_secs(2)));
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        assert!(st.tick(t1 + POWER_CONFIRM_TIMEOUT));
        assert_eq!(st.power_button_label(1), Some("Reboot"));

        // Arm again and press at/after the deadline WITHOUT calling tick() first:
        // must re-arm rather than firing RunPower.
        let t2 = t1 + Duration::from_secs(10);
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, t2),
            UiAction::Redraw
        ));
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        let t_expired = t2 + POWER_CONFIRM_TIMEOUT;
        assert!(
            matches!(
                st.on_key(Keysym::Return, None, none, t_expired),
                UiAction::Redraw
            ),
            "expired second press without tick() must re-arm, not RunPower"
        );
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        assert_eq!(st.next_deadline(), Some(t_expired + POWER_CONFIRM_TIMEOUT));

        // Clear armed confirm with Esc.
        st.on_key(Keysym::Escape, None, none, t_expired);
        assert_eq!(st.power_button_label(1), Some("Reboot"));
        assert_eq!(st.focus, FocusTarget::Input);
    }

    #[test]
    fn eager_presubmit_ignores_stale_secret_prompt_while_validating() {
        let mut cfg = Config::default();
        cfg.general.eager_session = true;
        let mut st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice", 1000)],
            vec![session("swayward.desktop", "Swayward", "swayward")],
            vec![],
            None,
        );
        let now = Instant::now();
        let none = KeyModifiers::default();

        // User types password and presses Enter before the eager session emits its first Prompt.
        st.on_key(Keysym::p, Some("p"), none, now);
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, now),
            UiAction::SubmitPassword { .. }
        ));
        assert_eq!(st.auth, AuthState::Validating);

        // Stale Secret prompt from StartEager arrives while UI is Validating:
        // prompt text is merged, UI stays Validating (does not flip back to Idle).
        assert!(st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            },
            now,
        ));
        assert_eq!(st.auth, AuthState::Validating);
        assert_eq!(st.prompt.as_deref(), Some("Password:"));

        // A follow-up second Secret prompt (e.g. 2FA PIN) DOES transition to Idle so the user can
        // answer it.
        assert!(st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: true,
                message: "2FA PIN:".into(),
            },
            now,
        ));
        assert_eq!(st.auth, AuthState::Idle);
        assert_eq!(st.prompt.as_deref(), Some("2FA PIN:"));
    }

    fn eager_state() -> GreeterState {
        let mut cfg = Config::default();
        cfg.general.eager_session = true;
        GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice", 1000), user("bob", "Bob", 1001)],
            vec![session("swayward.desktop", "Swayward", "swayward")],
            vec![PowerAction::Reboot],
            None,
        )
    }

    fn secret_prompt(message: &str) -> GreetdEvent {
        GreetdEvent::Prompt {
            secret: true,
            message: message.into(),
        }
    }

    #[test]
    fn auth_failed_keeps_pam_banners_until_activity() {
        let none = KeyModifiers::default();
        for keysym in [Keysym::a, Keysym::Return] {
            let mut st = base_state();
            let now = Instant::now();
            st.on_greetd_event(GreetdEvent::Info("Contact the admin".into()), now);
            st.on_greetd_event(GreetdEvent::ErrorBanner("Account locked".into()), now);
            st.on_greetd_event(GreetdEvent::AuthFailed("auth failed".into()), now);
            assert_eq!(st.auth, AuthState::Invalid);
            assert_eq!(st.status_banner.as_deref(), Some("Contact the admin"));
            assert_eq!(st.error_banner.as_deref(), Some("Account locked"));

            // The failure ring times out; the explanation stays until the user acts.
            st.tick(now + Duration::from_secs(60));
            assert_eq!(st.auth, AuthState::Idle);
            assert_eq!(st.error_banner.as_deref(), Some("Account locked"));

            let text = (keysym == Keysym::a).then_some("a");
            st.on_key(keysym, text, none, now);
            assert_eq!(st.status_banner, None);
            assert_eq!(st.error_banner, None);
        }
    }

    #[test]
    fn prefill_consumed_lets_follow_up_secret_prompt_through() {
        let mut st = eager_state();
        let now = Instant::now();
        let none = KeyModifiers::default();
        st.on_key(Keysym::p, Some("p"), none, now);
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, now),
            UiAction::SubmitPassword { .. }
        ));

        // The worker was idle, so it answers the first prompt itself without a Prompt event.
        st.on_greetd_event(GreetdEvent::PrefillConsumed, now);
        assert_eq!(st.auth, AuthState::Validating);
        st.on_greetd_event(secret_prompt("2FA PIN:"), now);
        assert_eq!(st.auth, AuthState::Idle);

        st.on_key(Keysym::_1, Some("1"), none, now);
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, now),
            UiAction::SubmitAnswer {
                secret: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn first_secret_prompt_keeps_typed_password_and_other_prompts_clear_it() {
        let mut st = eager_state();
        let now = Instant::now();
        let none = KeyModifiers::default();
        st.on_key(Keysym::p, Some("p"), none, now);
        st.on_key(Keysym::w, Some("w"), none, now);

        st.on_greetd_event(secret_prompt("Password:"), now);
        assert_eq!(st.password_len(), 2);

        // A second prompt in the same conversation asks for something else.
        st.on_greetd_event(secret_prompt("PIN:"), now);
        assert_eq!(st.password_len(), 0);

        // A visible prompt never keeps, or shows, a typed password.
        let mut st = eager_state();
        st.on_key(Keysym::p, Some("p"), none, now);
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: false,
                message: "OTP:".into(),
            },
            now,
        );
        assert_eq!(st.password_len(), 0);
        assert_eq!(st.auth_view().visible_text, Some(""));
    }

    #[test]
    fn eager_manual_entry_cancels_and_leaving_it_rearms_restored_user() {
        let now = Instant::now();
        let none = KeyModifiers::default();
        let assert_restored = |action: UiAction, st: &GreeterState| {
            assert!(
                matches!(&action, UiAction::UserChanged { username } if username == "alice"),
                "got {action:?}"
            );
            assert_eq!(st.eager_username(), Some("alice"));
        };

        // No prompt has arrived (fingerprint reader waiting), so nothing looks active to the UI.
        let mut st = eager_state();
        assert_eq!(st.eager_username(), Some("alice"));
        assert!(matches!(st.enter_manual_username(), UiAction::CancelAuth));
        assert_eq!(st.eager_username(), None);
        // A prompt that raced the cancel must not end the edit.
        assert!(!st.on_greetd_event(secret_prompt("Password:"), now));
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        let action = st.on_key(Keysym::Escape, None, none, now);
        assert_restored(action, &st);

        // Every other way to abandon an empty edit re-arms too.
        st.enter_manual_username();
        let action = st.on_key(Keysym::Tab, None, none, now);
        assert_restored(action, &st);
        st.enter_manual_username();
        let action = st.focus_input();
        assert_restored(action, &st);
        st.enter_manual_username();
        let action = st.clear_pending_power_confirm();
        assert_restored(action, &st);

        // Cycling: alice -> bob -> "Other..." -> Esc.
        st.cycle_user(1);
        assert!(matches!(st.cycle_user(1), UiAction::CancelAuth));
        assert_eq!(st.user_pill_label(), OTHER_USER_LABEL);
        assert_eq!(st.eager_username(), None);
        assert!(matches!(
            st.on_key(Keysym::Escape, None, none, now),
            UiAction::UserChanged { username } if username == "bob"
        ));

        // Re-editing a committed manual username keeps it set, but must not arm it mid-edit.
        st.enter_manual_username();
        st.on_key(Keysym::d, Some("d"), none, now);
        st.on_key(Keysym::Return, None, none, now);
        assert_eq!(st.eager_username(), Some("d"));
        st.enter_manual_username();
        assert_eq!(st.manual_username.as_deref(), Some("d"));
        assert_eq!(st.eager_username(), None);
    }

    #[test]
    fn stale_banners_cleared_on_activity_while_config_error_persists() {
        let cfg = Config::default();
        let mut st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice", 1000), user("bob", "Bob", 1001)],
            vec![session("swayward.desktop", "Swayward", "swayward")],
            vec![],
            Some("Config error: bad syntax".into()),
        );
        let now = Instant::now();
        let none = KeyModifiers::default();

        assert_eq!(
            st.effective_error_banner(),
            Some("Config error: bad syntax")
        );

        // PAM Info + ErrorBanner appear.
        st.on_greetd_event(GreetdEvent::Info("Place finger".into()), now);
        st.on_greetd_event(GreetdEvent::ErrorBanner("2 attempts left".into()), now);
        assert_eq!(st.status_banner.as_deref(), Some("Place finger"));
        assert_eq!(st.effective_error_banner(), Some("2 attempts left"));

        // Typing clears transient PAM banners while keeping config_error_banner intact.
        st.on_key(Keysym::a, Some("a"), none, now);
        assert_eq!(st.status_banner, None);
        assert_eq!(st.error_banner, None);
        assert_eq!(
            st.effective_error_banner(),
            Some("Config error: bad syntax")
        );

        // Escape and Cancelled also clear transient banners.
        st.on_greetd_event(GreetdEvent::Info("Retry".into()), now);
        st.on_greetd_event(GreetdEvent::Error("IPC hiccup".into()), now);
        st.on_key(Keysym::Escape, None, none, now);
        assert_eq!(st.status_banner, None);
        assert_eq!(st.error_banner, None);
        assert_eq!(
            st.effective_error_banner(),
            Some("Config error: bad syntax")
        );
    }

    #[test]
    fn auth_view_focus_and_visible_text_modes() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        // Password mode, focused.
        assert!(st.auth_view().focused);
        assert_eq!(st.auth_view().visible_text, None);
        st.on_key(Keysym::a, Some("a"), none, now);
        assert_eq!(st.auth_view().password_len, 1);
        assert_eq!(st.auth_view().visible_text, None);

        // Move focus to UserPill -> focused: false.
        st.on_key(Keysym::Tab, None, none, now);
        assert!(!st.auth_view().focused);

        // Visible PAM prompt -> focused: true, visible_text: Some(...), prompt_override: Some(...)
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: false,
                message: "OTP code:".into(),
            },
            now,
        );
        assert!(st.auth_view().focused);
        assert_eq!(st.auth_view().prompt_override, Some("$PROMPT"));
        assert_eq!(st.resolve_template("$PROMPT", (9, 0)), "OTP code:");
        assert_eq!(st.auth_view().visible_text, Some(""));

        st.on_key(Keysym::_1, Some("1"), none, now);
        st.on_key(Keysym::_2, Some("2"), none, now);
        assert_eq!(st.auth_view().visible_text, Some("12"));

        // Submitting visible prompt emits SubmitAnswer { response: Some("12"), secret: None, .. }.
        match st.on_key(Keysym::Return, None, none, now) {
            UiAction::SubmitAnswer {
                response,
                secret,
                session_cmd,
                ..
            } => {
                assert_eq!(response.as_deref(), Some("12"));
                assert!(secret.is_none());
                assert_eq!(session_cmd, vec!["swayward"]);
            }
            other => panic!("expected SubmitAnswer, got {other:?}"),
        }
        assert_eq!(st.auth, AuthState::Validating);

        // Esc while Validating emits CancelAuth.
        assert!(matches!(
            st.on_key(Keysym::Escape, None, none, now),
            UiAction::CancelAuth
        ));
        assert_eq!(st.auth, AuthState::Idle);
    }

    #[test]
    fn space_types_into_password_and_ctrl_u_clears() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers {
            ctrl: true,
            ..Default::default()
        };

        st.on_key(Keysym::a, Some("a"), none, now);
        st.on_key(Keysym::space, Some(" "), none, now);
        st.on_key(Keysym::b, Some("b"), none, now);
        assert_eq!(st.password_len(), 3);

        st.on_key(Keysym::BackSpace, None, none, now);
        assert_eq!(st.password_len(), 2);

        st.on_key(Keysym::u, None, ctrl, now);
        assert_eq!(st.password_len(), 0);
        assert_eq!(st.input_state, InputState::Clear);
    }

    #[test]
    fn template_resolution_covers_greeter_vars() {
        let mut st = base_state();
        st.prompt = Some("Enter PIN".into());
        st.last_failure = Some("Bad password".into());
        st.failed_attempts = 2;
        st.layout_name = Some("English (US)".into());

        let out = st.resolve_template(
            "$USER|$DISPLAY_NAME|$SESSION|$PROMPT|$FAIL|$ATTEMPTS|$LAYOUT|$TIME",
            (9, 5),
        );
        assert_eq!(
            out,
            "alice|Alice|Swayward|Enter PIN|Bad password|2|English (US)|09:05"
        );
    }

    #[test]
    fn power_confirm_cleared_on_focus_input_and_pam_prompt() {
        let mut st = base_state();
        let now = Instant::now();

        // Arm Reboot confirm on PowerButton(1).
        st.activate_power_button(1, now);
        assert_eq!(st.focus, FocusTarget::PowerButton(1));
        assert!(st.is_power_confirm_pending(1));

        // focus_input() must unconditionally clear pending_power_confirm even when focus changes.
        assert!(matches!(st.focus_input(), UiAction::Redraw));
        assert_eq!(st.focus, FocusTarget::Input);
        assert!(!st.is_power_confirm_pending(1));
        assert!(st.pending_power_confirm.is_none());

        // Arm again and receive an incoming PAM prompt -> must also clear pending_power_confirm.
        st.activate_power_button(1, now);
        assert!(st.is_power_confirm_pending(1));
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            },
            now,
        );
        assert_eq!(st.focus, FocusTarget::Input);
        assert!(!st.is_power_confirm_pending(1));
    }

    #[test]
    fn switching_to_other_or_another_user_cancels_active_pam_prompt() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        // Start a PAM prompt for alice.
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: false,
                message: "OTP:".into(),
            },
            now,
        );
        assert_eq!(st.input_mode, InputMode::VisiblePrompt);

        // Cycle alice -> bob -> Other...
        match st.cycle_user(1) {
            UiAction::UserChanged { username } => assert_eq!(username, "bob"),
            other => panic!("expected UserChanged(bob), got {other:?}"),
        }
        assert_eq!(st.input_mode, InputMode::Password);
        assert!(st.prompt.is_none());

        // Start another PAM prompt on bob, then cycle onto "Other..." -> must emit CancelAuth.
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: false,
                message: "Second factor:".into(),
            },
            now,
        );
        assert!(matches!(st.cycle_user(1), UiAction::CancelAuth));
        assert_eq!(st.user_pill_label(), OTHER_USER_LABEL);
        assert!(st.prompt.is_none());
        assert_eq!(st.input_mode, InputMode::Password);

        // Pressing Enter on Input while on "Other..." must NOT submit bob's PAM answer;
        // it enters ManualUsername instead.
        st.focus = FocusTarget::Input;
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.input_mode, InputMode::ManualUsername);
    }

    #[test]
    fn entering_manual_username_clears_password_and_tick_clears_buffers() {
        let mut st = base_state();
        let t0 = Instant::now();
        let none = KeyModifiers::default();

        // Type a password, then enter manual username mode -> password must be zeroized
        // immediately.
        st.on_key(Keysym::s, Some("s"), none, t0);
        st.on_key(Keysym::e, Some("e"), none, t0);
        assert_eq!(st.password_len(), 2);

        st.enter_manual_username();
        assert_eq!(st.password_len(), 0);
        assert_eq!(st.input_mode, InputMode::ManualUsername);

        // Type in ManualUsername mode and let clear_after expire -> tick() clears visible_buf.
        st.on_key(Keysym::a, Some("a"), none, t0);
        assert_eq!(st.visible_buf, "a");
        assert!(st.tick(t0 + Duration::from_secs(15)));
        assert!(st.visible_buf.is_empty());
    }

    #[test]
    fn escape_from_other_and_manual_mode_restores_previous_user() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        // alice -> bob -> open dropdown -> Other... -> ManualUsername -> Esc => restores bob!
        st.focus = FocusTarget::UserPill;
        st.on_key(Keysym::Right, None, none, now); // bob
        assert_eq!(st.current_username(), Some("bob"));
        st.on_key(Keysym::Return, None, none, now); // open dropdown (highlight = 1: bob)
        st.on_key(Keysym::Down, None, none, now); // highlight = 2: Other...
        st.on_key(Keysym::Return, None, none, now); // ManualUsername
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert_eq!(st.focus, FocusTarget::UserPill);

        st.on_key(Keysym::Escape, None, none, now);
        assert_eq!(st.input_mode, InputMode::Password);
        assert_eq!(st.current_username(), Some("bob"));

        // Also: bob -> Other... via cycling -> Esc => restores bob!
        st.focus = FocusTarget::UserPill;
        st.on_key(Keysym::Right, None, none, now); // Other...
        assert_eq!(st.user_pill_label(), OTHER_USER_LABEL);
        st.on_key(Keysym::Escape, None, none, now);
        assert_eq!(st.current_username(), Some("bob"));
        assert_eq!(st.input_mode, InputMode::Password);
    }

    #[test]
    fn submit_without_session_shows_error_banner_and_does_not_submit() {
        let cfg = Config::default();
        let mut st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice", 1000)],
            vec![],
            vec![],
            None,
        );
        let now = Instant::now();
        let none = KeyModifiers::default();

        st.on_key(Keysym::a, Some("a"), none, now);
        assert!(matches!(
            st.on_key(Keysym::Return, None, none, now),
            UiAction::Redraw
        ));
        assert_eq!(st.auth, AuthState::Idle);
        assert!(st.error_banner.is_some());
        assert_eq!(st.password_len(), 1);
    }

    #[test]
    fn template_and_prompt_override_escape_untrusted_pango_markup_and_vars() {
        let cfg = Config::default();
        let mut st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![user("alice", "Alice <admin> & co", 1000)],
            vec![session("s.desktop", "Sway & <Way>", "sway")],
            vec![],
            None,
        );
        st.prompt = Some("Enter $USER <b>PIN</b> & code".into());
        st.last_failure = Some("<err>&bad".into());

        // prompt_override uses "$PROMPT" placeholder rather than raw PAM text.
        assert_eq!(st.auth_view().prompt_override, Some("$PROMPT"));

        // Resolving "$PROMPT" neither expands "$USER" nor passes raw "<" / "&".
        assert_eq!(
            st.resolve_template("$PROMPT", (12, 0)),
            "Enter $USER &lt;b&gt;PIN&lt;/b&gt; &amp; code"
        );
        // Trusted template markup around untrusted variables stays intact while values are escaped.
        assert_eq!(
            st.resolve_template("<b>$DISPLAY_NAME</b> ($SESSION) $FAIL", (12, 0)),
            "<b>Alice &lt;admin&gt; &amp; co</b> (Sway &amp; &lt;Way&gt;) &lt;err&gt;&amp;bad"
        );
    }

    #[test]
    fn leaving_user_pill_edit_never_leaks_password_into_username() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // Path 1: enter manual username, type "dave", pick a session -> ring focused, mode is
        // Password.
        st.enter_manual_username();
        for ch in "dave".chars() {
            let s = ch.to_string();
            st.on_key(Keysym::from(ch as u32), Some(&s), none, now);
        }
        assert!(matches!(
            st.activate_session_pill(),
            UiAction::UserChanged { ref username } if username == "dave"
        ));
        assert_eq!(st.input_mode, InputMode::Password);
        st.select_dropdown_item(DropdownKind::Session, 1);
        assert_eq!(st.focus, FocusTarget::Input);
        assert_eq!(st.input_mode, InputMode::Password);
        st.on_key(Keysym::p, Some("p"), none, now);
        st.on_key(Keysym::w, Some("w"), none, now);
        assert_eq!(st.password_len(), 2);
        assert_eq!(st.current_username(), Some("dave"));
        assert!(st.visible_buf.is_empty());

        // Path 2: re-edit manual username, clear with Ctrl+U, type "eve", Shift+Tab back to Input
        // -> committed, mode is Password.
        st.enter_manual_username();
        st.on_key(
            Keysym::u,
            None,
            KeyModifiers {
                ctrl: true,
                ..Default::default()
            },
            now,
        );
        for ch in "eve".chars() {
            let s = ch.to_string();
            st.on_key(Keysym::from(ch as u32), Some(&s), none, now);
        }
        assert!(matches!(
            st.on_key(Keysym::Tab, None, shift, now),
            UiAction::UserChanged { ref username } if username == "eve"
        ));
        assert_eq!(st.focus, FocusTarget::Input);
        assert_eq!(st.input_mode, InputMode::Password);
        st.on_key(Keysym::s, Some("s"), none, now);
        assert_eq!(st.password_len(), 1);
        assert!(st.visible_buf.is_empty());

        // Path 3: no users discovered, click ring -> leaves ManualUsername so typing stays secret.
        let mut cfg = Config::default();
        cfg.user.show_users = false;
        cfg.user.allow_manual = true;
        let mut st_empty = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![],
            vec![session("swayward.desktop", "Swayward", "swayward")],
            vec![],
            None,
        );
        assert_eq!(st_empty.focus, FocusTarget::UserPill);
        assert_eq!(st_empty.input_mode, InputMode::ManualUsername);
        st_empty.focus_input();
        assert_eq!(st_empty.focus, FocusTarget::Input);
        assert_eq!(st_empty.input_mode, InputMode::Password);
        st_empty.on_key(Keysym::x, Some("x"), none, now);
        assert_eq!(st_empty.password_len(), 1);
        assert!(st_empty.visible_buf.is_empty());
    }

    #[test]
    fn cancelled_greetd_event_preserves_inline_username_edit() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        // Simulate an active PAM prompt when the user chooses "Other...".
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            },
            now,
        );
        assert!(matches!(st.enter_manual_username(), UiAction::CancelAuth));
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        st.on_key(Keysym::d, Some("d"), none, now);

        // Worker replies Cancelled: must NOT terminate inline username editing or wipe visible_buf.
        st.on_greetd_event(GreetdEvent::Cancelled, now);
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert_eq!(st.visible_buf, "d");
    }

    #[test]
    fn prompt_and_power_button_close_open_dropdown() {
        let mut st = base_state();
        let now = Instant::now();
        let none = KeyModifiers::default();

        // Prompt closes open dropdown so password typing works immediately.
        st.toggle_dropdown(DropdownKind::Session);
        assert_eq!(st.open_dropdown, Some(DropdownKind::Session));
        st.on_greetd_event(
            GreetdEvent::Prompt {
                secret: true,
                message: "Password:".into(),
            },
            now,
        );
        assert_eq!(st.open_dropdown, None);
        st.on_key(Keysym::a, Some("a"), none, now);
        assert_eq!(st.password_len(), 1);

        // Clicking a power button closes an open dropdown.
        st.toggle_dropdown(DropdownKind::Session);
        assert_eq!(st.open_dropdown, Some(DropdownKind::Session));
        st.activate_power_button(1, now);
        assert_eq!(st.open_dropdown, None);
    }
}
