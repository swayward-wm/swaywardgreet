use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU32, Ordering};

use super::validate::{unreadable_reason_below, validate, validate_below, Principal};
use super::*;

/// A fresh scratch directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "swaywardgreet-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let p = self.0.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        // Restore access so removal works after permission tests.
        if let Ok(rd) = std::fs::read_dir(&self.0) {
            for e in rd.flatten() {
                let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(0o755));
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn parse(text: &str) -> Parsed {
    Config::parse(Path::new("/nonexistent/config.kdl"), text)
        .0
        .unwrap_or_else(|e| {
            panic!(
                "{}",
                LoadError::Parse {
                    path: "x".into(),
                    err: Box::new(e)
                }
                .banner()
            )
        })
}

fn parse_err(text: &str) -> bool {
    Config::parse(Path::new("/nonexistent/config.kdl"), text)
        .0
        .is_err()
}

fn backgrounds(c: &Config) -> Vec<&Background> {
    c.widgets
        .iter()
        .filter_map(|w| match w {
            Widget::Background(b) => Some(b),
            _ => None,
        })
        .collect()
}

#[test]
fn defaults() {
    let c = Config::default();
    assert_eq!(parse("").config, c);
    assert!(!c.general.hide_cursor && !c.general.eager_session);
    assert_eq!(c.general.fail_timeout_ms, 3000);
    assert_eq!(c.general.clear_input_after_ms, 10_000);
    assert!(c.user.remember_last && c.user.show_users && c.user.allow_manual);
    assert_eq!(c.user.default, None);
    assert_eq!(c.session.wayland_dirs, None);
    assert_eq!(c.power.position, PowerPosition::BottomRight);
    assert_eq!(c.power.actions.len(), 4);
    assert!(!c.power.confirm);
    assert_eq!(c.bindings.cycle_user, "F2");
    assert_eq!(c.bindings.cycle_session, "F3");
    assert_eq!(c.bindings.focus_power, "F10");
    assert!(matches!(c.widgets[0], Widget::Background(_)));
    assert!(matches!(c.widgets[1], Widget::Label(_)));
    assert!(matches!(c.widgets[2], Widget::InputField(_)));
}

const SPEC_EXAMPLE: &str = r#"
general {
    hide-cursor false
    eager-session false
    fail-timeout-ms 3000
}
user {
    default "martintrojer"
    remember-last true
    show-users true
    allow-manual true
}
session {
    default "swayward"
    remember-last true
    wayland-dirs "/usr/share/wayland-sessions"
}
power {
    position "bottom-right"
    actions "suspend" "reboot" "reboot-to-firmware" "poweroff"
    confirm false
    reboot-to-firmware { command "systemctl --no-ask-password reboot --firmware-setup"; }
}
user-selector {
    position 0 -180
    halign "center"
    valign "center"
    font "Sans 13"
}
session-selector {
    position 0 -220
    halign "center"
    valign "center"
    font "Sans 13"
}
"#;

#[test]
fn spec_example() {
    let c = parse(SPEC_EXAMPLE).config;
    assert_eq!(c.user.default.as_deref(), Some("martintrojer"));
    assert_eq!(c.session.default.as_deref(), Some("swayward"));
    assert_eq!(c.user_selector, SelectorStyle::user());
    assert_eq!(c.session_selector, SelectorStyle::session());
    let ov = &c.power.overrides[&PowerActionKind::RebootToFirmware];
    assert_eq!(
        ov.command.as_deref().unwrap(),
        [
            "systemctl",
            "--no-ask-password",
            "reboot",
            "--firmware-setup"
        ]
    );
    // Everything else is the default (the widget set included).
    let mut expected = Config::default();
    expected.user.default = c.user.default.clone();
    expected.session.default = c.session.default.clone();
    expected.session.wayland_dirs = Some(vec![PathBuf::from("/usr/share/wayland-sessions")]);
    expected.power.overrides = c.power.overrides.clone();
    assert_eq!(c, expected);
}

#[test]
fn every_field_decodes() {
    let c = parse(
        r##"
        general { hide-cursor; eager-session true; fail-timeout-ms 500; clear-input-after-ms 2000; }
        user { default "a"; remember-last false; show-users false; allow-manual false; }
        session {
            wayland-dirs "/a" "/b"
            custom-session "x" { name "X"; exec "foo" "--bar"; desktop-names "A" "B"; }
        }
        custom-session "y" { exec "baz"; }
        power {
            position "top-left"
            actions "poweroff" "suspend"
            confirm true
            show-labels true
            size 96 64
            padding 18 10
            gap 12
            margin 32
            rounding 16
            font "Sans 24"
            confirm-font "Sans Bold 16"
            color "#eeeeee"
            background "#222222cc"
            border-color "#444444"
            border-size 2
            hover-color "#000000"
            hover-background "#abcdef"
            focus-border-color "#112233"
            confirm-color "#ffffff"
            confirm-background "#aa0000"
            confirm-border-color "#ff5555"
            reboot {
                command "a" "b c"
                confirm false
                icon "R"
                label "Restart"
                confirm-label "Restart now?"
                accent "#336699"
            }
        }
        bindings { cycle-user "F5"; cycle-session "F6"; focus-power "F7"; }
        user-selector {
            position 10 -20; halign "left"; valign "top"; font "Mono 9"
            color "#ff0000"; background "#00000080"; rounding 4; padding 2
            border-color "#123456"; border-size 3
            hover-border-color "#654321"; focus-border-color "#fedcba"
            chevron ""; chevron-open "^"; chevron-font "Mono 8"; chevron-color "#aabbcc"
            menu-background "#111111ee"; menu-border-color "#222222"
            menu-highlight "#33445580"; menu-highlight-color "#ffffff"
            menu-rounding 10; menu-gap 8; menu-align "left"; min-width 220
        }
        "##,
    )
    .config;
    assert!(c.general.hide_cursor && c.general.eager_session);
    assert_eq!(c.general.fail_timeout_ms, 500);
    assert_eq!(c.general.clear_input_after_ms, 2000);
    assert!(!c.user.remember_last && !c.user.show_users && !c.user.allow_manual);
    assert_eq!(
        c.session.wayland_dirs,
        Some(vec![PathBuf::from("/a"), PathBuf::from("/b")])
    );
    assert!(c.power.show_labels);
    assert_eq!(c.power.size, (96.0, 64.0));
    assert_eq!(c.power.padding, (18.0, 10.0));
    assert_eq!(c.power.gap, 12.0);
    assert_eq!(c.power.margin, 32.0);
    assert_eq!(c.power.rounding, Some(16.0));
    assert_eq!(c.power.font, "Sans 24");
    assert_eq!(c.power.confirm_font, "Sans Bold 16");
    assert_eq!(c.power.border_size, 2.0);
    assert_eq!(c.power.icon_for(PowerActionKind::Reboot), "R");
    assert_eq!(c.power.label_for(PowerActionKind::Reboot), "Restart");
    assert_eq!(
        c.power.confirm_label_for(PowerActionKind::Reboot),
        "Restart now?"
    );
    assert_eq!(
        c.power.accent_for(PowerActionKind::Reboot),
        Color::from_rgba8_unpremul(0x33, 0x66, 0x99, 0xff)
    );
    assert_eq!(
        c.power.accent_for(PowerActionKind::Suspend),
        Color::from_rgba8_unpremul(0xab, 0xcd, 0xef, 0xff)
    );
    assert_eq!(c.user_selector.border_size, 3.0);
    assert_eq!(c.user_selector.chevron, "");
    assert_eq!(c.user_selector.chevron_open.as_deref(), Some("^"));
    assert_eq!(c.user_selector.chevron_font.as_deref(), Some("Mono 8"));
    assert_eq!(c.user_selector.menu_rounding, Some(10.0));
    assert_eq!(c.user_selector.menu_gap, 8.0);
    assert_eq!(c.user_selector.menu_align, TextAlign::Left);
    assert_eq!(c.user_selector.min_width, 220.0);
    assert_eq!(
        c.session.custom_sessions,
        vec![
            CustomSession {
                id: "x".into(),
                name: "X".into(),
                exec: vec!["foo".into(), "--bar".into()],
                desktop_names: vec!["A".into(), "B".into()],
            },
            CustomSession {
                id: "y".into(),
                name: "y".into(),
                exec: vec!["baz".into()],
                desktop_names: vec![],
            },
        ]
    );
    assert_eq!(c.power.position, PowerPosition::TopLeft);
    assert_eq!(
        c.power.actions,
        [PowerActionKind::Poweroff, PowerActionKind::Suspend]
    );
    assert!(c.power.confirm);
    assert!(!c.power.confirm_for(PowerActionKind::Reboot));
    assert!(c.power.confirm_for(PowerActionKind::Poweroff));
    assert_eq!(
        c.power.overrides[&PowerActionKind::Reboot]
            .command
            .as_deref()
            .unwrap(),
        ["a", "b c"]
    );
    assert_eq!(c.bindings.focus_power, "F7");
    assert_eq!(c.user_selector.position, (10., -20.));
    assert_eq!(c.user_selector.halign, HAlign::Left);
    assert_eq!(c.user_selector.valign, VAlign::Top);
    assert_eq!(c.user_selector.rounding, 4.);
    assert_eq!(c.user_selector.padding, 2.);
    assert_eq!(c.user_selector.font, "Mono 9");
}

#[test]
fn strict_errors() {
    for bad in [
        "bogus-node",
        "auth { pam off; }",
        "general { fail-timeout-ms \"x\"; }",
        "general { hide-cursro true; }",
        "general { clear-input-after-ms 10; }",
        "general {}\ngeneral {}",
        "power { position \"middle\"; }",
        "power { actions \"explode\"; }",
        "power { hibernate { confirm true; } }",
        "session { custom-session \"x\" { name \"X\"; } }",
        "user-selector { colour \"#fff\"; }",
    ] {
        assert!(parse_err(bad), "should fail: {bad}");
    }
}

#[test]
fn include_and_relative_paths() {
    let d = Dir::new();
    d.write("assets/wall.png", "");
    d.write("assets/me.png", "");
    d.write(
        "shared/look.kdl",
        r##"
        background { path "../assets/wall.png"; color "#112233"; }
        image { path "../assets/me.png"; }
        "##,
    );
    let main = d.write(
        "config.kdl",
        r##"
        include "shared/look.kdl"
        include "missing.kdl" optional=true
        user { default "me"; }
        "##,
    );
    let parsed = Config::load(&main).unwrap();
    assert_eq!(parsed.config.user.default.as_deref(), Some("me"));
    assert_eq!(parsed.config.widgets.len(), 2);
    let bg = backgrounds(&parsed.config)[0];
    assert_eq!(
        bg.path.as_deref(),
        Some(d.0.join("shared/../assets/wall.png").as_path())
    );
    let Widget::Image(img) = &parsed.config.widgets[1] else {
        panic!()
    };
    assert_eq!(img.path, d.0.join("shared/../assets/me.png"));
    assert_eq!(parsed.includes[0], main);
    assert_eq!(parsed.includes.len(), 3); // main, look, and the optional miss
}

#[test]
fn include_merges_singletons_and_appends_widgets() {
    let d = Dir::new();
    d.write(
        "a.kdl",
        r##"
        general { hide-cursor true; fail-timeout-ms 1111; }
        user { default "alice"; allow-manual false; }
        power { confirm true; reboot { confirm false; }; }
        bindings { cycle-user "F5"; }
        animations { off; }
        user-selector { font "A 1"; rounding 1; }
        label { text "one"; }
        shape { size 10 10; }
        "##,
    );
    d.write(
        "b.kdl",
        r##"
        general { fail-timeout-ms 2222; }
        user { default "bob"; }
        power { suspend { confirm true; }; }
        user-selector { rounding 9; }
        label { text "two"; }
        "##,
    );
    let main = d.write(
        "config.kdl",
        r##"
        include "a.kdl"
        include "b.kdl"
        label { text "three"; }
        general { clear-input-after-ms 5000; }
        "##,
    );
    let c = Config::load(&main).unwrap().config;
    // Later wins, per field; untouched fields survive.
    assert!(c.general.hide_cursor);
    assert_eq!(c.general.fail_timeout_ms, 2222);
    assert_eq!(c.general.clear_input_after_ms, 5000);
    assert_eq!(c.user.default.as_deref(), Some("bob"));
    assert!(!c.user.allow_manual);
    assert!(c.power.confirm);
    assert_eq!(
        c.power.overrides[&PowerActionKind::Reboot].confirm,
        Some(false)
    );
    assert_eq!(
        c.power.overrides[&PowerActionKind::Suspend].confirm,
        Some(true)
    );
    assert_eq!(c.bindings.cycle_user, "F5");
    assert_eq!(c.bindings.cycle_session, "F3");
    assert!(c.animations.off);
    assert_eq!(c.user_selector.font, "A 1");
    assert_eq!(c.user_selector.rounding, 9.);
    // Widgets append in order and replace the default set.
    let texts: Vec<_> = c
        .widgets
        .iter()
        .map(|w| match w {
            Widget::Label(l) => l.text.as_str(),
            Widget::Shape(_) => "shape",
            _ => "?",
        })
        .collect();
    assert_eq!(texts, ["one", "shape", "two", "three"]);
}

#[test]
fn included_typos_are_errors() {
    let d = Dir::new();
    d.write("look.kdl", "labl { text \"x\"; }");
    let main = d.write("config.kdl", "include \"look.kdl\"");
    assert!(matches!(Config::load(&main), Err(LoadError::Parse { .. })));
}

#[test]
fn screenshot_falls_back_to_color() {
    let p = parse(
        r##"
        background { screenshot; path "bg.png"; color "#102030"; }
        background { path "screenshot"; color "#405060"; }
        "##,
    );
    assert_eq!(p.warnings.len(), 2, "{:?}", p.warnings);
    for (bg, rgb) in backgrounds(&p.config)
        .into_iter()
        .zip([[0x10, 0x20, 0x30], [0x40, 0x50, 0x60]])
    {
        assert!(!bg.screenshot);
        assert_eq!(bg.path, None);
        assert_eq!(
            bg.color,
            Color::from_rgba8_unpremul(rgb[0], rgb[1], rgb[2], 255)
        );
    }
}

#[test]
fn cmd_labels_render_empty_and_reload_cmd_is_dropped() {
    let p = parse(
        r##"
        label { text "cmd[update:1000] date"; }
        label { text "hello $USER"; }
        background { path "x.png"; reload-cmd "echo /tmp/y.png"; }
        "##,
    );
    let texts: Vec<_> = p
        .config
        .widgets
        .iter()
        .filter_map(|w| match w {
            Widget::Label(l) => Some(l.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["", "hello $USER"]);
    assert_eq!(backgrounds(&p.config)[0].reload.cmd, None);
    assert_eq!(p.warnings.len(), 2, "{:?}", p.warnings);
}

#[test]
fn broken_config_falls_back_with_banner() {
    let d = Dir::new();
    let ok = d.write("ok.kdl", "user { default \"x\"; }");
    let (c, banner) = Config::load_or_fallback(&ok);
    assert_eq!(c.user.default.as_deref(), Some("x"));
    assert_eq!(banner, None);

    let bad = d.write("bad.kdl", "general { fail-timeout-ms \"soon\"; }\n");
    let (c, banner) = Config::load_or_fallback(&bad);
    assert_eq!(c, Config::default());
    let banner = banner.unwrap();
    assert!(banner.contains("bad.kdl"), "{banner}");
    assert!(!banner.contains('\x1b'), "{banner}");

    let broken_include = d.write("inc.kdl", "include \"nope.kdl\"");
    let (c, banner) = Config::load_or_fallback(&broken_include);
    assert_eq!(c, Config::default());
    assert!(banner.is_some());

    // A missing file is just the default look.
    let (c, banner) = Config::load_or_fallback(&d.0.join("absent.kdl"));
    assert_eq!((c, banner), (Config::default(), None));
}

#[test]
fn readability_checks_modes() {
    let d = Dir::new();
    let me = std::fs::metadata(&d.0).unwrap();
    let _ = me;
    let stranger = Principal::nobody();
    let f = d.write("pub/file.kdl", "");
    std::fs::set_permissions(d.0.join("pub"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    // The scratch dir itself comes from the umask; make it traversable.
    std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(unreadable_reason_below(&f, &stranger, Some(&d.0)), None);

    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(unreadable_reason_below(&f, &stranger, Some(&d.0))
        .unwrap()
        .contains("not readable"));

    // 0700 directory (like a home directory) hides an otherwise world-readable file.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(d.0.join("pub"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let why = unreadable_reason_below(&f, &stranger, Some(&d.0)).unwrap();
    assert!(
        why.contains("not searchable") && why.contains("private"),
        "{why}"
    );

    // The owner (and a group member, with a group-readable file) still can.
    let owner = Principal {
        name: "me".into(),
        uid: std::fs::metadata(&f).unwrap().uid_(),
        gids: vec![],
    };
    assert_eq!(unreadable_reason_below(&f, &owner, Some(&d.0)), None);
    assert!(
        unreadable_reason_below(&d.0.join("nope"), &stranger, Some(&d.0))
            .unwrap()
            .contains("resolved")
    );
}

trait UidExt {
    fn uid_(&self) -> u32;
}
impl UidExt for std::fs::Metadata {
    fn uid_(&self) -> u32 {
        std::os::unix::fs::MetadataExt::uid(self)
    }
}

#[test]
fn validate_warns_about_private_includes_and_assets() {
    let d = Dir::new();
    std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    d.write("home/look.kdl", "background { path \"wall.png\"; }");
    d.write("home/wall.png", "");
    let main = d.write("config.kdl", "include \"home/look.kdl\"");
    let stranger = Principal::nobody();

    let out = validate_below(&main, &stranger, Some(&d.0));
    assert!(out.is_ok());
    assert_eq!(out.files.len(), 2);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);

    std::fs::set_permissions(d.0.join("home"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = validate_below(&main, &stranger, Some(&d.0));
    assert!(out.is_ok());
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(out.warnings[0].contains("look.kdl"));
    assert!(out.warnings[1].contains("wall.png") && out.warnings[1].contains("wallpaper"));
    std::fs::set_permissions(d.0.join("home"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn validate_fails_on_parse_error_and_missing_file() {
    let d = Dir::new();
    let bad = d.write("bad.kdl", "nonsense");
    let out = validate(&bad, &Principal::nobody());
    assert!(!out.is_ok());
    assert!(out.error.unwrap().contains("bad.kdl"));
    assert!(!validate(&d.0.join("absent.kdl"), &Principal::nobody()).is_ok());
}

#[test]
fn walk_catches_private_dirs_via_dotdot_and_symlinks() {
    let d = Dir::new();
    std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    let f = d.write("open/file.kdl", "");
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    d.write("private/x", "");
    let open = d.0.join("open");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(d.0.join("private"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let stranger = Principal::nobody();
    let check = |p: &Path| unreadable_reason_below(p, &stranger, Some(&d.0));

    assert_eq!(check(&f), None);
    // `..` through a private directory: the canonical target is fine, the walk is not.
    let via_dotdot = d.0.join("private/../open/file.kdl");
    assert!(check(&via_dotdot).unwrap().contains("not searchable"));
    // A symlink whose target sits in the private directory.
    std::os::unix::fs::symlink(d.0.join("private"), d.0.join("link")).unwrap();
    let via_link = d.0.join("link/../open/file.kdl");
    assert!(check(&via_link).unwrap().contains("not searchable"));
    // A harmless relative symlink still works.
    std::os::unix::fs::symlink("open/file.kdl", d.0.join("ok-link")).unwrap();
    assert_eq!(check(&d.0.join("ok-link")), None);
    std::fs::set_permissions(d.0.join("private"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn screenshot_is_matched_on_the_declared_literal() {
    let d = Dir::new();
    // A sibling file called `screenshot` must not stop the fallback...
    d.write("screenshot", "");
    let main = d.write(
        "config.kdl",
        "background { path \"screenshot\"; color \"#010203\"; }",
    );
    let p = Config::load(&main).unwrap();
    assert_eq!(backgrounds(&p.config)[0].path, None);
    assert_eq!(p.warnings.len(), 1);
    // ...and a real path whose file name is `screenshot` is kept.
    let p = parse("background { path \"/does-not-exist/screenshot\"; }");
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    assert_eq!(
        backgrounds(&p.config)[0].path.as_deref(),
        Some(Path::new("/does-not-exist/screenshot"))
    );
}

#[test]
fn tilde_paths_are_flagged() {
    let p = parse(
        "include \"~/nope.kdl\" optional=true\nbackground { path \"~/w.png\"; }\nimage { path \"~/a.png\"; }",
    );
    assert_eq!(p.warnings.len(), 3, "{:?}", p.warnings);
    assert!(p.warnings.iter().all(|w| w.contains("greeter")));
    // Not sticky across parses.
    assert!(parse("").warnings.is_empty());
    let d = Dir::new();
    let main = d.write("config.kdl", "background { path \"~/w.png\"; }");
    let out = validate(&main, &Principal::nobody());
    assert!(out.warnings.iter().any(|w| w.contains("~/w.png")));
}

#[test]
fn empty_executables_are_rejected() {
    for bad in [
        "custom-session \"x\" { exec \"\"; }",
        "custom-session \"x\" { exec \"  \" \"a\"; }",
        "session { custom-session \"x\" { exec \"\"; } }",
        "power { reboot { command \"\"; } }",
        "power { reboot { command \"  \"; } }",
        "power { reboot { command \"\" \"a\"; } }",
    ] {
        assert!(parse_err(bad), "should fail: {bad}");
    }
    assert!(!parse_err("custom-session \"x\" { exec \"a\"; }"));
}

#[test]
fn power_single_string_command_uses_shell_quoting() {
    let c = parse(r#"power { reboot { command "sh -c 'echo hello world'"; }; }"#).config;
    assert_eq!(
        c.power.overrides[&PowerActionKind::Reboot]
            .command
            .as_deref()
            .unwrap(),
        ["sh", "-c", "echo hello world"]
    );
    assert!(parse_err(
        r#"power { reboot { command "sh -c 'unterminated"; }; }"#
    ));
}
