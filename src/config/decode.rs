//! Root KDL decoder, using `swayward_ui::config::include` for `include`.
//!
//! Every node mutates the one [`Config`] held in the context, in file order (includes are
//! decoded where they appear), so singleton sections merge field by field with later values
//! winning and widgets append.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use knuffel::ast::SpannedNode;
use knuffel::errors::DecodeError;
use knuffel::traits::{DecodeScalar, ErrorSpan};
use swayward_ui::config::copied::error::{ConfigIncludeError, ConfigParseResult};
use swayward_ui::config::copied::utils::{expect_only_children, parse_arg_node, FloatOrInt};
use swayward_ui::config::include::{decode_include, parse_with_includes};
use swayward_ui::config::widgets::flag;

use super::{Config, CustomSession, PowerActionKind, PowerPosition, SelectorStyle, Widget};

type Ctx<S> = knuffel::decode::Context<S>;

/// Internal root decoder; merges a KDL file into the [`Config`] held in the context.
pub struct ConfigPart;

impl<S: ErrorSpan> knuffel::DecodeChildren<S> for ConfigPart {
    fn decode_children(nodes: &[SpannedNode<S>], ctx: &mut Ctx<S>) -> Result<Self, DecodeError<S>> {
        let config = ctx.get::<Rc<RefCell<Config>>>().unwrap().clone();
        let mut seen = HashSet::new();

        for node in nodes {
            let name = &**node.node_name;

            // Widgets and includes repeat; settings sections appear once per file.
            if matches!(
                name,
                "general"
                    | "user"
                    | "session"
                    | "power"
                    | "bindings"
                    | "animations"
                    | "user-selector"
                    | "session-selector"
            ) && !seen.insert(name)
            {
                ctx.emit_error(DecodeError::unexpected(
                    &node.node_name,
                    "node",
                    format!("duplicate node `{name}`, single node expected"),
                ));
                continue;
            }

            match name {
                "general" => decode_general(node, ctx, &config)?,
                "user" => decode_user(node, ctx, &config)?,
                "session" => decode_session(node, ctx, &config)?,
                "custom-session" => {
                    let s = decode_custom_session(node, ctx)?;
                    config.borrow_mut().session.custom_sessions.push(s);
                }
                "power" => decode_power(node, ctx, &config)?,
                "bindings" => decode_bindings(node, ctx, &config)?,
                "animations" => {
                    let mut cfg = config.borrow_mut();
                    swayward_ui::config::decode_animations(node, ctx, &mut cfg.animations)?;
                }
                "user-selector" => {
                    decode_selector(node, ctx, &mut config.borrow_mut().user_selector)?
                }
                "session-selector" => {
                    decode_selector(node, ctx, &mut config.borrow_mut().session_selector)?
                }
                "background" => {
                    // Inspect the declared literal: decoding resolves it against the file's
                    // directory, after which `screenshot` is just another file name.
                    let screenshot = path_literals(node).any(|p| p == "screenshot");
                    note_tilde_paths(node);
                    let mut w: swayward_ui::config::Background =
                        knuffel::Decode::decode_node(node, ctx)?;
                    if screenshot {
                        w.screenshot = true;
                    }
                    config.borrow_mut().widgets.push(Widget::Background(w));
                }
                "ring-indicator" => {
                    let w = knuffel::Decode::decode_node(node, ctx)?;
                    config.borrow_mut().widgets.push(Widget::RingIndicator(w));
                }
                "shape" => {
                    let w = knuffel::Decode::decode_node(node, ctx)?;
                    config.borrow_mut().widgets.push(Widget::Shape(w));
                }
                "label" => {
                    let w = knuffel::Decode::decode_node(node, ctx)?;
                    config.borrow_mut().widgets.push(Widget::Label(w));
                }
                "image" => {
                    note_tilde_paths(node);
                    let w = knuffel::Decode::decode_node(node, ctx)?;
                    config.borrow_mut().widgets.push(Widget::Image(w));
                }
                "input-field" => {
                    let w = knuffel::Decode::decode_node(node, ctx)?;
                    config.borrow_mut().widgets.push(Widget::InputField(w));
                }
                "include" => {
                    if let Some(knuffel::ast::Literal::String(p)) =
                        node.arguments.first().map(|a| &*a.literal)
                    {
                        note_tilde(p);
                    }
                    decode_include::<ConfigPart, Config, S>(node, ctx)?
                }
                name => unexpected_name(node, name, ctx),
            }
        }

        Ok(Self)
    }
}

thread_local! {
    /// `~` paths seen during the current parse.
    static TILDE_PATHS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn note_tilde(path: &str) {
    if path == "~" || path.starts_with("~/") {
        TILDE_PATHS.with(|t| t.borrow_mut().push(path.to_owned()));
    }
}

/// The string arguments of a node's `path` children, as written.
fn path_literals<S: ErrorSpan>(node: &SpannedNode<S>) -> impl Iterator<Item = &str> {
    node.children()
        .filter(|c| &**c.node_name == "path")
        .filter_map(|c| c.arguments.first())
        .filter_map(|a| match &*a.literal {
            knuffel::ast::Literal::String(s) => Some(&**s),
            _ => None,
        })
}

fn note_tilde_paths<S: ErrorSpan>(node: &SpannedNode<S>) {
    path_literals(node).for_each(note_tilde);
}

fn unexpected_name<S: ErrorSpan>(node: &SpannedNode<S>, name: &str, ctx: &mut Ctx<S>) {
    ctx.emit_error(DecodeError::unexpected(
        node,
        "node",
        format!("unexpected node `{}`", name.escape_default()),
    ));
}

/// All arguments of `node` as `T`s; at least one.
fn args<S: ErrorSpan, T: DecodeScalar<S>>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
) -> Result<Vec<T>, DecodeError<S>> {
    if node.arguments.is_empty() {
        return Err(DecodeError::missing(
            node,
            format!("`{}` needs at least one argument", &**node.node_name),
        ));
    }
    for name in node.properties.keys() {
        ctx.emit_error(DecodeError::unexpected(
            name,
            "property",
            format!("unexpected property `{}`", name.escape_default()),
        ));
    }
    for child in node.children() {
        unexpected_name(child, &child.node_name, ctx);
    }
    node.arguments
        .iter()
        .map(|a| DecodeScalar::decode(a, ctx))
        .collect()
}

fn decode_general<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    config: &RefCell<Config>,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    let mut config = config.borrow_mut();
    let general = &mut config.general;
    for child in node.children() {
        match &**child.node_name {
            "hide-cursor" => general.hide_cursor = flag(child, ctx)?,
            "eager-session" => general.eager_session = flag(child, ctx)?,
            "fail-timeout-ms" => {
                general.fail_timeout_ms = parse_arg_node("fail-timeout-ms", child, ctx)?
            }
            "clear-input-after-ms" => {
                let ms: u32 = parse_arg_node("clear-input-after-ms", child, ctx)?;
                // A short timer empties the buffer while typing.
                if ms < 1000 {
                    ctx.emit_error(DecodeError::conversion(
                        &child.arguments[0].literal,
                        "must be at least 1000 ms, or the password clears while typing",
                    ));
                }
                general.clear_input_after_ms = ms;
            }
            other => unexpected_name(child, other, ctx),
        }
    }
    Ok(())
}

fn decode_user<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    config: &RefCell<Config>,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    let mut config = config.borrow_mut();
    let user = &mut config.user;
    for child in node.children() {
        match &**child.node_name {
            "default" => user.default = Some(parse_arg_node("default", child, ctx)?),
            "remember-last" => user.remember_last = flag(child, ctx)?,
            "show-users" => user.show_users = flag(child, ctx)?,
            "allow-manual" => user.allow_manual = flag(child, ctx)?,
            other => unexpected_name(child, other, ctx),
        }
    }
    Ok(())
}

fn decode_session<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    config: &RefCell<Config>,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    let mut config = config.borrow_mut();
    let session = &mut config.session;
    for child in node.children() {
        match &**child.node_name {
            "default" => session.default = Some(parse_arg_node("default", child, ctx)?),
            "remember-last" => session.remember_last = flag(child, ctx)?,
            "wayland-dirs" => session.wayland_dirs = Some(args::<_, PathBuf>(child, ctx)?),
            "custom-session" => {
                let s = decode_custom_session(child, ctx)?;
                session.custom_sessions.push(s);
            }
            other => unexpected_name(child, other, ctx),
        }
    }
    Ok(())
}

fn decode_custom_session<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
) -> Result<CustomSession, DecodeError<S>> {
    let [id] = &node.arguments[..] else {
        return Err(DecodeError::missing(
            node,
            "custom-session needs exactly one argument: its id",
        ));
    };
    let id: String = DecodeScalar::decode(id, ctx)?;
    let mut name = None;
    let mut exec = Vec::new();
    let mut desktop_names = Vec::new();
    for child in node.children() {
        match &**child.node_name {
            "name" => name = Some(parse_arg_node("name", child, ctx)?),
            "exec" => exec = args::<_, String>(child, ctx)?,
            "desktop-names" => desktop_names = args::<_, String>(child, ctx)?,
            other => unexpected_name(child, other, ctx),
        }
    }
    if exec.first().is_none_or(|e| e.trim().is_empty()) {
        return Err(DecodeError::missing(
            node,
            "custom-session needs `exec` with a non-empty program",
        ));
    }
    Ok(CustomSession {
        name: name.unwrap_or_else(|| id.clone()),
        id,
        exec,
        desktop_names,
    })
}

fn decode_power<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    config: &RefCell<Config>,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    let mut config = config.borrow_mut();
    let power = &mut config.power;
    for child in node.children() {
        match &**child.node_name {
            "position" => {
                power.position = parse_arg_node::<_, PowerPosition>("position", child, ctx)?
            }
            "actions" => power.actions = args::<_, PowerActionKind>(child, ctx)?,
            "confirm" => power.confirm = flag(child, ctx)?,
            "show-labels" => power.show_labels = flag(child, ctx)?,
            "size" => {
                let [w, h] = &child.arguments[..] else {
                    return Err(DecodeError::missing(
                        child,
                        "expected two values: width height",
                    ));
                };
                let w: FloatOrInt<1, 2000> = DecodeScalar::decode(w, ctx)?;
                let h: FloatOrInt<1, 2000> = DecodeScalar::decode(h, ctx)?;
                power.size = (w.0, h.0);
            }
            "padding" => match &child.arguments[..] {
                [both] => {
                    let v: FloatOrInt<0, 1000> = DecodeScalar::decode(both, ctx)?;
                    power.padding = (v.0, v.0);
                }
                [x, y] => {
                    let x: FloatOrInt<0, 1000> = DecodeScalar::decode(x, ctx)?;
                    let y: FloatOrInt<0, 1000> = DecodeScalar::decode(y, ctx)?;
                    power.padding = (x.0, y.0);
                }
                _ => {
                    return Err(DecodeError::missing(
                        child,
                        "expected one value (pad) or two values (horizontal vertical)",
                    ));
                }
            },
            "gap" => power.gap = parse_arg_node::<_, FloatOrInt<0, 1000>>("gap", child, ctx)?.0,
            "margin" => {
                power.margin = parse_arg_node::<_, FloatOrInt<0, 1000>>("margin", child, ctx)?.0
            }
            "rounding" => {
                power.rounding =
                    Some(parse_arg_node::<_, FloatOrInt<0, 1000>>("rounding", child, ctx)?.0)
            }
            "font" => power.font = parse_arg_node("font", child, ctx)?,
            "confirm-font" => power.confirm_font = parse_arg_node("confirm-font", child, ctx)?,
            "color" => power.color = knuffel::Decode::decode_node(child, ctx)?,
            "background" => power.background = knuffel::Decode::decode_node(child, ctx)?,
            "border-color" => power.border_color = knuffel::Decode::decode_node(child, ctx)?,
            "border-size" => {
                power.border_size =
                    parse_arg_node::<_, FloatOrInt<0, 100>>("border-size", child, ctx)?.0
            }
            "hover-color" => power.hover_color = knuffel::Decode::decode_node(child, ctx)?,
            "hover-background" => {
                power.hover_background = Some(knuffel::Decode::decode_node(child, ctx)?)
            }
            "focus-border-color" => {
                power.focus_border_color = knuffel::Decode::decode_node(child, ctx)?
            }
            "confirm-color" => power.confirm_color = knuffel::Decode::decode_node(child, ctx)?,
            "confirm-background" => {
                power.confirm_background = knuffel::Decode::decode_node(child, ctx)?
            }
            "confirm-border-color" => {
                power.confirm_border_color = knuffel::Decode::decode_node(child, ctx)?
            }
            other => {
                let Some(kind) = PowerActionKind::from_name(other) else {
                    unexpected_name(child, other, ctx);
                    continue;
                };
                expect_only_children(child, ctx);
                let ov = power.overrides.entry(kind).or_default();
                for c in child.children() {
                    match &**c.node_name {
                        // One argument is split with simple shell quoting; several are passed as
                        // argv directly. Never run through a shell.
                        "command" => {
                            let mut argv = args::<_, String>(c, ctx)?;
                            if let [one] = &argv[..] {
                                match crate::power::shell_split(one) {
                                    Ok(split) => argv = split,
                                    Err(msg) => {
                                        ctx.emit_error(DecodeError::conversion(
                                            &c.arguments[0].literal,
                                            msg,
                                        ));
                                        continue;
                                    }
                                }
                            }
                            if argv.first().is_none_or(|a| a.trim().is_empty()) {
                                ctx.emit_error(DecodeError::missing(
                                    c,
                                    "`command` needs a non-empty program",
                                ));
                            }
                            ov.command = Some(argv);
                        }
                        "confirm" => ov.confirm = Some(flag(c, ctx)?),
                        "icon" => ov.icon = Some(parse_arg_node("icon", c, ctx)?),
                        "label" => ov.label = Some(parse_arg_node("label", c, ctx)?),
                        "confirm-label" => {
                            ov.confirm_label = Some(parse_arg_node("confirm-label", c, ctx)?)
                        }
                        "accent" => ov.accent = Some(knuffel::Decode::decode_node(c, ctx)?),
                        o => unexpected_name(c, o, ctx),
                    }
                }
            }
        }
    }
    Ok(())
}

fn decode_bindings<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    config: &RefCell<Config>,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    let mut config = config.borrow_mut();
    let b = &mut config.bindings;
    for child in node.children() {
        match &**child.node_name {
            "cycle-user" => b.cycle_user = parse_arg_node("cycle-user", child, ctx)?,
            "cycle-session" => b.cycle_session = parse_arg_node("cycle-session", child, ctx)?,
            "focus-power" => b.focus_power = parse_arg_node("focus-power", child, ctx)?,
            other => unexpected_name(child, other, ctx),
        }
    }
    Ok(())
}

fn decode_selector<S: ErrorSpan>(
    node: &SpannedNode<S>,
    ctx: &mut Ctx<S>,
    style: &mut SelectorStyle,
) -> Result<(), DecodeError<S>> {
    expect_only_children(node, ctx);
    for child in node.children() {
        match &**child.node_name {
            "position" => {
                let [x, y] = &child.arguments[..] else {
                    return Err(DecodeError::missing(child, "expected two values: x y"));
                };
                let x: FloatOrInt<-100000, 100000> = DecodeScalar::decode(x, ctx)?;
                let y: FloatOrInt<-100000, 100000> = DecodeScalar::decode(y, ctx)?;
                style.position = (x.0, y.0);
            }
            "halign" => style.halign = parse_arg_node("halign", child, ctx)?,
            "valign" => style.valign = parse_arg_node("valign", child, ctx)?,
            "font" => style.font = parse_arg_node("font", child, ctx)?,
            "color" => style.color = knuffel::Decode::decode_node(child, ctx)?,
            "background" => style.background = knuffel::Decode::decode_node(child, ctx)?,
            "rounding" => {
                style.rounding = parse_arg_node::<_, FloatOrInt<0, 1000>>("rounding", child, ctx)?.0
            }
            "padding" => {
                style.padding = parse_arg_node::<_, FloatOrInt<0, 1000>>("padding", child, ctx)?.0
            }
            "border-color" => style.border_color = knuffel::Decode::decode_node(child, ctx)?,
            "border-size" => {
                style.border_size =
                    parse_arg_node::<_, FloatOrInt<0, 100>>("border-size", child, ctx)?.0
            }
            "hover-border-color" => {
                style.hover_border_color = knuffel::Decode::decode_node(child, ctx)?
            }
            "focus-border-color" => {
                style.focus_border_color = knuffel::Decode::decode_node(child, ctx)?
            }
            "chevron" => style.chevron = parse_arg_node("chevron", child, ctx)?,
            "chevron-open" => {
                style.chevron_open = Some(parse_arg_node("chevron-open", child, ctx)?)
            }
            "chevron-font" => {
                style.chevron_font = Some(parse_arg_node("chevron-font", child, ctx)?)
            }
            "chevron-color" => {
                style.chevron_color = Some(knuffel::Decode::decode_node(child, ctx)?)
            }
            "menu-background" => {
                style.menu_background = Some(knuffel::Decode::decode_node(child, ctx)?)
            }
            "menu-border-color" => {
                style.menu_border_color = Some(knuffel::Decode::decode_node(child, ctx)?)
            }
            "menu-highlight" => style.menu_highlight = knuffel::Decode::decode_node(child, ctx)?,
            "menu-highlight-color" => {
                style.menu_highlight_color = Some(knuffel::Decode::decode_node(child, ctx)?)
            }
            "menu-rounding" => {
                style.menu_rounding =
                    Some(parse_arg_node::<_, FloatOrInt<0, 1000>>("menu-rounding", child, ctx)?.0)
            }
            "menu-gap" => {
                style.menu_gap = parse_arg_node::<_, FloatOrInt<0, 1000>>("menu-gap", child, ctx)?.0
            }
            "menu-align" => style.menu_align = parse_arg_node("menu-align", child, ctx)?,
            "min-width" => {
                style.min_width =
                    parse_arg_node::<_, FloatOrInt<0, 5000>>("min-width", child, ctx)?.0
            }
            other => unexpected_name(child, other, ctx),
        }
    }
    Ok(())
}

/// A config file starts from the defaults with **no widgets**: a file that defines none gets the
/// default look, any widget replaces the default set entirely.
///
/// Also returns the warnings raised by [`sanitize`] and any `~`-path warnings.
pub fn parse(
    path: &Path,
    text: &str,
) -> (ConfigParseResult<Config, ConfigIncludeError>, Vec<String>) {
    let start = Config {
        widgets: Vec::new(),
        ..Config::default()
    };
    TILDE_PATHS.with(|t| t.borrow_mut().clear());
    let res = parse_with_includes::<ConfigPart, Config>(path, text, start);
    let mut warnings: Vec<String> = TILDE_PATHS
        .with(|t| t.take())
        .into_iter()
        .map(|p| {
            format!(
                "`{p}` expands against the home of whoever runs swaywardgreet (the `greeter` \
                 user at boot, not you); use an absolute path"
            )
        })
        .collect();
    let config = res.config.map(|mut config| {
        if config.widgets.is_empty() {
            config.widgets = Config::default().widgets;
        }
        sanitize(&mut config, &mut warnings);
        config
    });
    for w in &warnings {
        tracing::warn!("{w}");
    }
    (
        ConfigParseResult {
            config,
            includes: res.includes,
        },
        warnings,
    )
}

/// Make `swaywardlock`-only features harmless instead of failing the load: the greeter has no
/// screenshot and never runs a shell command from the config.
fn sanitize(config: &mut Config, warnings: &mut Vec<String>) {
    for widget in &mut config.widgets {
        match widget {
            Widget::Background(bg) => {
                if bg.screenshot {
                    warnings.push(
                        "background: `screenshot` is not supported by swaywardgreet; \
                         using the background color"
                            .into(),
                    );
                    bg.screenshot = false;
                    bg.path = None;
                }
                strip_reload_cmd(&mut bg.reload, "background", warnings);
            }
            Widget::Image(img) => strip_reload_cmd(&mut img.reload, "image", warnings),
            Widget::Label(label) if label.text.starts_with("cmd[") => {
                warnings.push(format!(
                    "label: `cmd[...]` is never executed by swaywardgreet; rendering {:?} as empty",
                    label.text
                ));
                label.text.clear();
            }
            _ => {}
        }
    }
}

fn strip_reload_cmd(reload: &mut swayward_ui::config::ReloadSpec, what: &str, w: &mut Vec<String>) {
    if reload.cmd.take().is_some() {
        reload.base = None;
        w.push(format!(
            "{what}: `reload-cmd` is never executed by swaywardgreet; ignored"
        ));
    }
}
