//! KDL configuration (`/etc/swaywardgreet/config.kdl`).
//!
//! Shared visual vocabulary, widgets, animations and `include` live in `swayward_ui::config`.
//! The greeter-specific root sections (`general`, `user`, `session`, `power`, `bindings`,
//! `user-selector`, `session-selector`) live here.

// Not every setting has a consumer yet.
#![allow(dead_code)]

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
    /// Create the greetd session as soon as the user is known, instead of on first input.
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
    pub wayland_dirs: Vec<PathBuf>,
    pub custom_sessions: Vec<CustomSession>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            default: None,
            remember_last: true,
            wayland_dirs: vec![PathBuf::from("/usr/share/wayland-sessions")],
            custom_sessions: Vec::new(),
        }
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerConfig {
    pub position: PowerPosition,
    pub actions: Vec<PowerActionKind>,
    pub confirm: bool,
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

/// Look of the user / session pill.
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
        }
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
