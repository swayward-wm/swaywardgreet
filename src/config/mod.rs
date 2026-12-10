//! KDL configuration (`/etc/swaywardgreet/config.kdl`).
//!
//! Shared visual vocabulary, widgets, animations and `include` live in `swayward_ui::config`.
//! The greeter-specific root sections (`general`, `user`, `session`, `custom-session`, `power`,
//! `bindings`, `user-selector`, `session-selector`) live here.

mod decode;
pub mod validate;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use swayward_ui::config::*;

#[cfg(test)]
mod tests;

/// The fully merged configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub general: General,
    pub user: UserConfig,
    pub session: SessionConfig,
    pub power: PowerConfig,
    pub bindings: BindingsConfig,
    pub animations: Animations,
    pub user_selector: SelectorStyle,
    pub session_selector: SelectorStyle,
    /// Widgets in file order; the renderer sorts by z-index, keeping this order for ties.
    pub widgets: Vec<Widget>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: General::default(),
            user: UserConfig::default(),
            session: SessionConfig::default(),
            power: PowerConfig::default(),
            bindings: BindingsConfig::default(),
            animations: Animations::default(),
            user_selector: SelectorStyle::user(),
            session_selector: SelectorStyle::session(),
            widgets: default_widgets(),
        }
    }
}

/// Wallpaper colour, a clock and the password field.
fn default_widgets() -> Vec<Widget> {
    let clock = Label {
        text: "$TIME".into(),
        font: "Sans Bold 48".into(),
        common: Common {
            position: (Length::Px(0.), Length::Px(120.)),
            ..Label::default().common
        },
        ..Label::default()
    };
    vec![
        Widget::Background(Background::default()),
        Widget::Label(clock),
        Widget::InputField(InputField::default()),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct General {
    pub hide_cursor: bool,
    /// Create the greetd session as soon as the user is known, instead of on first submit.
    pub eager_session: bool,
    /// How long the failed-login state shows.
    pub fail_timeout_ms: u32,
    /// Clear a stale password after this long without input.
    pub clear_input_after_ms: u32,
}

impl Default for General {
    fn default() -> Self {
        Self {
            hide_cursor: false,
            eager_session: false,
            fail_timeout_ms: 3000,
            clear_input_after_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserConfig {
    pub default: Option<String>,
    pub remember_last: bool,
    pub show_users: bool,
    pub allow_manual: bool,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            default: None,
            remember_last: true,
            show_users: true,
            allow_manual: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    pub default: Option<String>,
    pub remember_last: bool,
    /// Explicit override for session directories; `None` discovers from `$XDG_DATA_DIRS`
    /// plus `/usr/local/share/wayland-sessions` and `/usr/share/wayland-sessions`.
    pub wayland_dirs: Option<Vec<PathBuf>>,
    pub custom_sessions: Vec<CustomSession>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            default: None,
            remember_last: true,
            wayland_dirs: None,
            custom_sessions: Vec::new(),
        }
    }
}

impl SessionConfig {
    pub fn effective_wayland_dirs(&self) -> Vec<PathBuf> {
        self.wayland_dirs
            .clone()
            .unwrap_or_else(crate::sessions::default_wayland_dirs)
    }
}

/// `custom-session "id" { name "Name"; exec "cmd" "arg"; desktop-names "A" "B" }`.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomSession {
    pub id: String,
    pub name: String,
    pub exec: Vec<String>,
    pub desktop_names: Vec<String>,
}

#[derive(knuffel::DecodeScalar, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerActionKind {
    Suspend,
    Reboot,
    RebootToFirmware,
    Poweroff,
}

impl PowerActionKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Suspend => "suspend",
            Self::Reboot => "reboot",
            Self::RebootToFirmware => "reboot-to-firmware",
            Self::Poweroff => "poweroff",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [
            Self::Suspend,
            Self::Reboot,
            Self::RebootToFirmware,
            Self::Poweroff,
        ]
        .into_iter()
        .find(|k| k.name() == name)
    }
}

#[derive(knuffel::DecodeScalar, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerPosition {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PowerActionOverride {
    /// argv; never run through a shell.
    pub command: Option<Vec<String>>,
    pub confirm: Option<bool>,
    /// Glyph / icon shown when `show-labels` is false.
    pub icon: Option<String>,
    /// Caption shown when `show-labels` is true.
    pub label: Option<String>,
    /// Caption shown while armed for confirmation.
    pub confirm_label: Option<String>,
    /// Accent fill colour on hover/focus (when `power.hover-background` is unset).
    pub accent: Option<Color>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerConfig {
    pub position: PowerPosition,
    pub actions: Vec<PowerActionKind>,
    pub confirm: bool,
    /// Show text captions (`label`) instead of icon glyphs (`icon`).
    pub show_labels: bool,
    /// Button `(width, height)` in logical px (exact for glyph buttons; minimum for
    /// labels/confirm).
    pub size: (f64, f64),
    /// Horizontal and vertical padding inside caption / confirm buttons (logical px).
    pub padding: (f64, f64),
    /// Horizontal gap between adjacent power buttons (logical px).
    pub gap: f64,
    /// Margin between the power bar and viewport edges (logical px).
    pub margin: f64,
    /// Corner radius in logical px; `None` uses a full pill (`height / 2`).
    pub rounding: Option<f64>,
    /// Pango font for idle icon glyphs or labels.
    pub font: String,
    /// Pango font for the confirmation caption.
    pub confirm_font: String,
    /// Idle foreground colour.
    pub color: Color,
    /// Idle background fill.
    pub background: Color,
    /// Idle border colour.
    pub border_color: Color,
    /// Idle border width (logical px).
    pub border_size: f64,
    /// Foreground colour on hover / focus.
    pub hover_color: Color,
    /// Optional uniform hover/focus background; `None` uses each action's accent colour.
    pub hover_background: Option<Color>,
    /// Border colour when keyboard-focused.
    pub focus_border_color: Color,
    /// Foreground colour while armed for confirmation.
    pub confirm_color: Color,
    /// Background fill while armed for confirmation.
    pub confirm_background: Color,
    /// Border colour while armed for confirmation.
    pub confirm_border_color: Color,
    pub overrides: HashMap<PowerActionKind, PowerActionOverride>,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            position: PowerPosition::BottomRight,
            actions: vec![
                PowerActionKind::Suspend,
                PowerActionKind::Reboot,
                PowerActionKind::RebootToFirmware,
                PowerActionKind::Poweroff,
            ],
            confirm: false,
            show_labels: false,
            size: (56.0, 40.0),
            padding: (14.0, 7.0),
            gap: 8.0,
            margin: 24.0,
            rounding: None,
            font: "Sans 18".into(),
            confirm_font: "Sans Medium 12".into(),
            color: Color::from_rgba8_unpremul(0xcd, 0xd6, 0xf4, 0xff),
            background: Color::from_rgba8_unpremul(0x31, 0x32, 0x44, 0xc7),
            border_color: Color::from_rgba8_unpremul(0x6c, 0x70, 0x86, 0xe6),
            border_size: 1.0,
            hover_color: Color::from_rgba8_unpremul(0x11, 0x11, 0x1b, 0xff),
            hover_background: None,
            focus_border_color: Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0xff),
            confirm_color: Color::from_rgba8_unpremul(0x11, 0x11, 0x1b, 0xff),
            confirm_background: Color::from_rgba8_unpremul(0xc9, 0x2a, 0x2a, 0xcc),
            confirm_border_color: Color::from_rgba8_unpremul(0xff, 0x87, 0x87, 0xff),
            overrides: HashMap::new(),
        }
    }
}

impl PowerConfig {
    /// Whether `action` needs a second press, honouring its override.
    pub fn confirm_for(&self, action: PowerActionKind) -> bool {
        self.overrides
            .get(&action)
            .and_then(|o| o.confirm)
            .unwrap_or(self.confirm)
    }

    pub fn icon_for(&self, action: PowerActionKind) -> &str {
        if let Some(icon) = self.overrides.get(&action).and_then(|o| o.icon.as_deref()) {
            return icon;
        }
        match action {
            PowerActionKind::Suspend => "☾",
            PowerActionKind::Reboot => "↻",
            PowerActionKind::RebootToFirmware => "⚙",
            PowerActionKind::Poweroff => "⏻",
        }
    }

    pub fn label_for(&self, action: PowerActionKind) -> &str {
        if let Some(label) = self.overrides.get(&action).and_then(|o| o.label.as_deref()) {
            return label;
        }
        crate::ui::state::power_action_from_kind(action).label()
    }

    pub fn confirm_label_for(&self, action: PowerActionKind) -> &str {
        if let Some(label) = self
            .overrides
            .get(&action)
            .and_then(|o| o.confirm_label.as_deref())
        {
            return label;
        }
        crate::ui::state::power_action_from_kind(action).confirm_label()
    }

    pub fn accent_for(&self, action: PowerActionKind) -> Color {
        if let Some(c) = self.overrides.get(&action).and_then(|o| o.accent) {
            return c;
        }
        if let Some(c) = self.hover_background {
            return c;
        }
        match action {
            PowerActionKind::Poweroff => Color::from_rgba8_unpremul(0xf3, 0x8b, 0xa8, 0xff),
            PowerActionKind::Reboot => Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0xff),
            PowerActionKind::RebootToFirmware => Color::from_rgba8_unpremul(0x74, 0xc7, 0xec, 0xff),
            PowerActionKind::Suspend => Color::from_rgba8_unpremul(0xcb, 0xa6, 0xf7, 0xff),
        }
    }

    /// Idle display text for a button (padded glyph when `show_labels` is false so glyphs whose
    /// ink overhangs their advance width are not clipped; caption when `show_labels` is true).
    pub fn idle_display_text(&self, action: PowerActionKind) -> String {
        if self.show_labels {
            self.label_for(action).to_owned()
        } else {
            format!(" {} ", self.icon_for(action))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BindingsConfig {
    pub cycle_user: String,
    pub cycle_session: String,
    pub focus_power: String,
}

impl Default for BindingsConfig {
    fn default() -> Self {
        Self {
            cycle_user: "F2".into(),
            cycle_session: "F3".into(),
            focus_power: "F10".into(),
        }
    }
}

/// Look of the user / session pill and its dropdown menu.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectorStyle {
    pub position: (f64, f64),
    pub halign: HAlign,
    pub valign: VAlign,
    pub font: String,
    pub color: Color,
    pub background: Color,
    pub rounding: f64,
    pub padding: f64,
    pub border_color: Color,
    pub border_size: f64,
    pub hover_border_color: Color,
    pub focus_border_color: Color,
    /// Trailing dropdown chevron glyph; empty string hides the chevron.
    pub chevron: String,
    /// Optional glyph when the dropdown is open; `None` flips `"▾"` to `"▴"` or reuses `chevron`.
    pub chevron_open: Option<String>,
    /// Optional Pango font for the chevron; `None` derives from `font`.
    pub chevron_font: Option<String>,
    /// Optional colour for the chevron; `None` uses `color` at 80% alpha.
    pub chevron_color: Option<Color>,
    /// Dropdown popup background; `None` uses `background` with alpha raised to at least 0.92.
    pub menu_background: Option<Color>,
    /// Dropdown popup border colour; `None` uses `border_color`.
    pub menu_border_color: Option<Color>,
    /// Highlight fill for the hovered / active dropdown item.
    pub menu_highlight: Color,
    /// Foreground colour for the hovered / active dropdown item; `None` uses `color`.
    pub menu_highlight_color: Option<Color>,
    /// Dropdown popup corner radius; `None` uses `rounding.min(16.0)`.
    pub menu_rounding: Option<f64>,
    /// Logical px gap between the pill and its dropdown popup.
    pub menu_gap: f64,
    /// Horizontal text alignment inside dropdown menu items (`left`, `center`, `right`).
    pub menu_align: TextAlign,
    /// Minimum pill width in logical px (useful for uniform side-by-side layouts).
    pub min_width: f64,
}

impl SelectorStyle {
    fn base(y: f64) -> Self {
        Self {
            position: (0., y),
            halign: HAlign::Center,
            valign: VAlign::Center,
            font: "Sans 13".into(),
            color: Color::from_rgba8_unpremul(0xff, 0xff, 0xff, 0xff),
            background: Color::from_rgba8_unpremul(0, 0, 0, 0x59),
            rounding: 12.,
            padding: 8.,
            border_color: Color::from_rgba8_unpremul(0x6c, 0x70, 0x86, 0xe6),
            border_size: 1.0,
            hover_border_color: Color::from_rgba8_unpremul(0xba, 0xc2, 0xde, 0xf0),
            focus_border_color: Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0xff),
            chevron: "▾".into(),
            chevron_open: None,
            chevron_font: None,
            chevron_color: None,
            menu_background: None,
            menu_border_color: None,
            menu_highlight: Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0x45),
            menu_highlight_color: None,
            menu_rounding: None,
            menu_gap: 6.0,
            menu_align: TextAlign::Center,
            min_width: 112.0,
        }
    }

    pub fn effective_chevron(&self, open: bool) -> &str {
        if self.chevron.is_empty() {
            return "";
        }
        if open {
            if let Some(ref c) = self.chevron_open {
                return c.as_str();
            }
            if self.chevron == "▾" {
                return "▴";
            }
        }
        &self.chevron
    }

    pub fn effective_chevron_color(&self) -> Color {
        if let Some(c) = self.chevron_color {
            return c;
        }
        let mut c = self.color;
        c.a *= 0.8;
        c
    }

    pub fn effective_menu_background(&self) -> Color {
        if let Some(c) = self.menu_background {
            return c;
        }
        let mut c = self.background;
        c.a = c.a.max(0.92);
        c
    }

    pub fn effective_menu_border_color(&self) -> Color {
        self.menu_border_color.unwrap_or(self.border_color)
    }

    pub fn effective_menu_highlight_color(&self) -> Color {
        self.menu_highlight_color.unwrap_or(self.color)
    }

    pub fn effective_menu_rounding(&self) -> f64 {
        self.menu_rounding
            .unwrap_or_else(|| self.rounding.min(16.0))
    }

    pub fn user() -> Self {
        Self::base(-180.)
    }

    pub fn session() -> Self {
        Self::base(-220.)
    }
}

/// A successful parse: the config, every file read and the compatibility warnings raised.
#[derive(Debug)]
pub struct Parsed {
    pub config: Config,
    pub includes: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl Config {
    /// Parse `text` as if read from `path` (relative paths and includes resolve against it).
    ///
    /// Returns the includes read even on failure.
    pub fn parse(path: &Path, text: &str) -> (Result<Parsed, ConfigIncludeError>, Vec<PathBuf>) {
        let (res, warnings) = decode::parse(path, text);
        let includes = res.includes.clone();
        let parsed = res.config.map(|config| Parsed {
            config,
            includes: res.includes,
            warnings,
        });
        (parsed, includes)
    }

    /// Read and parse `path`.
    pub fn load(path: &Path) -> Result<Parsed, LoadError> {
        let text = std::fs::read_to_string(path).map_err(|err| LoadError::Read {
            path: path.to_owned(),
            err,
        })?;
        let (res, _) = Self::parse(path, &text);
        let mut parsed = res.map_err(|err| LoadError::Parse {
            path: path.to_owned(),
            err: Box::new(err),
        })?;
        parsed.includes.insert(0, path.to_owned());
        Ok(parsed)
    }

    /// Load `path`; on any failure return the built-in defaults plus a banner for the UI, so the
    /// user can still log in and fix the file. A missing file is not an error: the greeter works
    /// out of the box.
    pub fn load_or_fallback(path: &Path) -> (Self, Option<String>) {
        match Self::load(path) {
            Ok(parsed) => (parsed.config, None),
            Err(LoadError::Read { err, .. }) if err.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("no config at {path:?}; using the built-in defaults");
                (Self::default(), None)
            }
            Err(err) => {
                let banner = err.banner();
                tracing::error!("{banner}");
                (Self::default(), Some(banner))
            }
        }
    }
}

#[derive(Debug)]
pub enum LoadError {
    Read {
        path: PathBuf,
        err: std::io::Error,
    },
    Parse {
        path: PathBuf,
        err: Box<ConfigIncludeError>,
    },
}

impl LoadError {
    /// Plain-text, multi-line description (no colour, no box drawing).
    pub fn banner(&self) -> String {
        match self {
            Self::Read { path, err } => format!("Config error: cannot read {path:?}: {err}"),
            Self::Parse { path, err } => {
                let mut out = String::new();
                let handler =
                    miette::GraphicalReportHandler::new_themed(miette::GraphicalTheme::none())
                        .with_width(100);
                if handler.render_report(&mut out, &**err).is_err() || out.trim().is_empty() {
                    out = err.to_string();
                }
                format!("Config error in {path:?}:\n{}", out.trim_end())
            }
        }
    }
}
