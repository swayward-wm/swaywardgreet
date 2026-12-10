//! Wayland `.desktop` session discovery.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Default Wayland session directories: `<dir>/wayland-sessions` for each entry
/// in `$XDG_DATA_DIRS`, followed by `/usr/local/share/wayland-sessions` and
/// `/usr/share/wayland-sessions` (deduplicated, preserving order).
pub fn default_wayland_dirs() -> Vec<PathBuf> {
    default_wayland_dirs_from(std::env::var_os("XDG_DATA_DIRS").as_deref())
}

pub fn default_wayland_dirs_from(xdg_data_dirs: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    if let Some(raw) = xdg_data_dirs {
        for base in std::env::split_paths(raw) {
            if base.as_os_str().is_empty() || !base.is_absolute() {
                continue;
            }
            let dir = base.join("wayland-sessions");
            if seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        }
    }
    for fallback in [
        "/usr/local/share/wayland-sessions",
        "/usr/share/wayland-sessions",
    ] {
        let dir = PathBuf::from(fallback);
        if seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    }
    dirs
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// `.desktop` filename or custom session id.
    pub id: String,
    pub name: String,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub desktop_names: Vec<String>,
}

/// Discover sessions. Custom sessions win over directory entries, earlier
/// directories win over later ones; result is sorted by name then id.
pub fn discover(dirs: &[PathBuf], custom: &[Session]) -> Vec<Session> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in custom {
        if seen.insert(s.id.clone()) {
            out.push(s.clone());
        }
    }
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            tracing::debug!("session dir {} unreadable", dir.display());
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // First sighting claims the id, even if hidden/invalid, so a
            // higher-priority Hidden=true entry masks lower-priority dirs.
            if !seen.insert(id.to_string()) {
                continue;
            }
            let Some(text) = crate::fsutil::read_regular_to_string(&path) else {
                tracing::debug!("cannot read {}", path.display());
                continue;
            };
            if let Some(s) = parse_desktop(id, &text) {
                out.push(s);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Parse a `.desktop` file; `None` if hidden, failed TryExec or unusable.
pub fn parse_desktop(id: &str, text: &str) -> Option<Session> {
    let (mut name, mut exec, mut try_exec, mut names) = (None, None, None, None);
    let (mut hidden, mut no_display) = (false, false);
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim_start();
        match k.trim_end() {
            "Name" => name = Some(unescape_value(v)),
            "Exec" => exec = Some(unescape_value(v)),
            "TryExec" => try_exec = Some(unescape_value(v)),
            "Hidden" => hidden = v == "true",
            "NoDisplay" => no_display = v == "true",
            "DesktopNames" => names = Some(v.to_string()),
            _ => {}
        }
    }
    if hidden || no_display {
        return None;
    }
    if let Some(t) = try_exec.filter(|t| !t.is_empty()) {
        if !try_exec_ok(&t) {
            return None;
        }
    }
    let cmd = tokenize_exec(&exec?)?;
    let desktop_names = split_list(names.as_deref().unwrap_or(""));
    let mut env = vec!["XDG_SESSION_TYPE=wayland".to_string()];
    if let Some(first) = desktop_names.first() {
        env.push(format!("XDG_SESSION_DESKTOP={first}"));
        env.push(format!("XDG_CURRENT_DESKTOP={}", desktop_names.join(":")));
    }
    Some(Session {
        id: id.to_string(),
        name: name
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string()),
        cmd,
        env,
        desktop_names,
    })
}

/// Split a `;`-separated list: `\;` is a literal semicolon, standard string
/// escapes (`\s \n \t \r \\`) are decoded, empty segments dropped.
fn split_list(v: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(';') => cur.push(';'),
                Some('s') => cur.push(' '),
                Some('n') => cur.push('\n'),
                Some('t') => cur.push('\t'),
                Some('r') => cur.push('\r'),
                Some('\\') => cur.push('\\'),
                Some(o) => {
                    cur.push('\\');
                    cur.push(o);
                }
                None => cur.push('\\'),
            },
            ';' => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

/// File-level string value escapes: `\s \n \t \r \\`.
fn unescape_value(v: &str) -> String {
    let mut out = String::new();
    let mut it = v.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.peek().copied() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            _ => {
                out.push('\\');
                continue;
            }
        }
        it.next();
    }
    out
}

/// Tokenize an (already value-unescaped) `Exec` string and strip field codes.
/// Returns `None` for malformed input: unterminated quote, unknown field code
/// or empty `argv[0]`.
pub fn tokenize_exec(s: &str) -> Option<Vec<String>> {
    let mut args: Vec<String> = vec![];
    let mut cur = String::new();
    let mut active = false;
    let mut only_codes = true; // token so far consists solely of field codes
    let mut quoted = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                quoted = !quoted;
                active = true;
                only_codes = false;
            }
            '\\' if quoted => {
                active = true;
                only_codes = false;
                match it.peek().copied() {
                    Some(n @ ('"' | '`' | '$' | '\\')) => {
                        it.next();
                        cur.push(n);
                    }
                    _ => cur.push('\\'),
                }
            }
            ' ' | '\t' if !quoted => {
                if active && !(only_codes && cur.is_empty()) {
                    args.push(std::mem::take(&mut cur));
                }
                cur.clear();
                active = false;
                only_codes = true;
            }
            '%' => {
                active = true;
                match it.next() {
                    Some('%') => {
                        cur.push('%');
                        only_codes = false;
                    }
                    Some('f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k') => {}
                    _ => return None,
                }
            }
            c => {
                active = true;
                only_codes = false;
                cur.push(c);
            }
        }
    }
    if quoted {
        return None;
    }
    if active && !(only_codes && cur.is_empty()) {
        args.push(cur);
    }
    if args.first().is_none_or(|a| a.is_empty()) {
        return None;
    }
    Some(args)
}

fn is_exec_file(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if !fs::metadata(p).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

fn try_exec_ok(t: &str) -> bool {
    if t.starts_with('/') {
        return is_exec_file(Path::new(t));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| is_exec_file(&d.join(t))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(s: &str) -> Vec<String> {
        tokenize_exec(s).unwrap()
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tokenizes_quotes_and_escapes() {
        assert_eq!(
            tok(r#"sh -c "echo \"hi\" \$HOME \\ \`x\`""#),
            v(&["sh", "-c", r#"echo "hi" $HOME \ `x`"#])
        );
        assert_eq!(
            tok(r#""/opt/my dir/app" a  b"#),
            v(&["/opt/my dir/app", "a", "b"])
        );
        assert_eq!(tok(r#"a "" b"#), v(&["a", "", "b"]));
    }

    #[test]
    fn strips_field_codes() {
        for c in ["f", "F", "u", "U", "i", "c", "k"] {
            assert_eq!(tok(&format!("app %{c} x")), v(&["app", "x"]), "%{c}");
        }
        assert_eq!(tok("app 100%% --x=%f"), v(&["app", "100%", "--x="]));
        assert_eq!(tok("app %%"), v(&["app", "%"]));
    }

    const BASE: &str = "[Desktop Entry]\nName=Sway\nExec=sway %U\nDesktopNames=sway;wlroots;\n";

    #[test]
    fn parses_env_and_names() {
        let s = parse_desktop("sway.desktop", BASE).unwrap();
        assert_eq!(s.name, "Sway");
        assert_eq!(s.cmd, v(&["sway"]));
        assert_eq!(s.desktop_names, v(&["sway", "wlroots"]));
        assert_eq!(
            s.env,
            v(&[
                "XDG_SESSION_TYPE=wayland",
                "XDG_SESSION_DESKTOP=sway",
                "XDG_CURRENT_DESKTOP=sway:wlroots"
            ])
        );
    }

    #[test]
    fn no_desktop_names_only_type() {
        let s = parse_desktop(
            "a.desktop",
            "[Desktop Entry]\nName=A\nExec=a\nDesktopNames=;\n",
        )
        .unwrap();
        assert_eq!(s.env, v(&["XDG_SESSION_TYPE=wayland"]));
    }

    #[test]
    fn ignores_other_groups_and_locales() {
        let t = "[Desktop Entry]\nName=A\nName[de]=B\nExec=a\n[Other]\nExec=evil\nHidden=true\n";
        let s = parse_desktop("a.desktop", t).unwrap();
        assert_eq!((s.name.as_str(), s.cmd), ("A", v(&["a"])));
    }

    #[test]
    fn hidden_and_nodisplay_filtered() {
        assert!(parse_desktop("a", &format!("{BASE}Hidden=true\n")).is_none());
        assert!(parse_desktop("a", &format!("{BASE}NoDisplay=true\n")).is_none());
        assert!(parse_desktop("a", &format!("{BASE}Hidden=false\nNoDisplay=false\n")).is_some());
    }

    #[test]
    fn try_exec_checks() {
        assert!(parse_desktop("a", &format!("{BASE}TryExec=/bin/sh\n")).is_some());
        assert!(parse_desktop("a", &format!("{BASE}TryExec=sh\n")).is_some());
        assert!(parse_desktop("a", &format!("{BASE}TryExec=/nonexistent/zzz\n")).is_none());
        assert!(parse_desktop("a", &format!("{BASE}TryExec=zzz-no-such-binary\n")).is_none());
        // exists but not executable
        assert!(parse_desktop("a", &format!("{BASE}TryExec=/etc/passwd\n")).is_none());
        assert!(parse_desktop("a", &format!("{BASE}TryExec=/\n")).is_none());
    }

    #[test]
    fn missing_exec_rejected() {
        assert!(parse_desktop("a", "[Desktop Entry]\nName=A\n").is_none());
    }

    #[test]
    fn discover_dedups_sorts_custom_wins() {
        let base = std::env::temp_dir().join(format!("sg-sess-{}", std::process::id()));
        let (d1, d2) = (base.join("1"), base.join("2"));
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::write(d1.join("z.desktop"), "[Desktop Entry]\nName=Zed\nExec=z1\n").unwrap();
        fs::write(
            d2.join("z.desktop"),
            "[Desktop Entry]\nName=Zed2\nExec=z2\n",
        )
        .unwrap();
        fs::write(d2.join("b.desktop"), "[Desktop Entry]\nName=Bee\nExec=b\n").unwrap();
        fs::write(d2.join("c.desktop"), "[Desktop Entry]\nName=Cee\nExec=c\n").unwrap();
        fs::write(d2.join("note.txt"), "x").unwrap();
        let custom = Session {
            id: "c.desktop".into(),
            name: "Custom".into(),
            cmd: v(&["mine"]),
            env: vec![],
            desktop_names: vec![],
        };
        let got = discover(&[d1, d2, base.join("missing")], &[custom]);
        let names: Vec<_> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Bee", "Custom", "Zed"]);
        assert_eq!(got[2].cmd, v(&["z1"]));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn malformed_exec_rejected() {
        assert!(tokenize_exec("app %Z").is_none());
        assert!(tokenize_exec("app %").is_none());
        assert!(tokenize_exec(r#"app "unterminated"#).is_none());
        assert!(tokenize_exec(r#""" arg"#).is_none());
        assert!(tokenize_exec("%f app").is_some()); // codes stripped, app is argv0
        assert!(tokenize_exec("%f").is_none());
        assert!(tokenize_exec("").is_none());
        assert!(parse_desktop("a", "[Desktop Entry]\nName=A\nExec=app %Z\n").is_none());
        assert!(parse_desktop("a", "[Desktop Entry]\nName=A\nExec=\"x\n").is_none());
    }

    #[test]
    fn try_exec_uses_real_access() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("sg-tryexec-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let f = d.join("bin");
        fs::write(&f, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_exec_file(&f));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_exec_file(&f));
        // exec bit set for another user only: mode bits say yes, access() says no
        // (unless we are root, for whom access(X_OK) honours any x bit).
        fs::set_permissions(&f, fs::Permissions::from_mode(0o001)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(!is_exec_file(&f));
        }
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn desktop_names_escapes() {
        let t = "[Desktop Entry]\nName=A\nExec=a\nDesktopNames=a\\;b;c\\sd;;e\\\\f;\n";
        let s = parse_desktop("a", t).unwrap();
        assert_eq!(s.desktop_names, v(&["a;b", "c d", "e\\f"]));
        assert!(s
            .env
            .contains(&"XDG_CURRENT_DESKTOP=a;b:c d:e\\f".to_string()));
    }

    #[test]
    fn hidden_high_priority_masks_lower_dirs() {
        let base = std::env::temp_dir().join(format!("sg-mask-{}", std::process::id()));
        let (d1, d2) = (base.join("1"), base.join("2"));
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::write(
            d1.join("x.desktop"),
            "[Desktop Entry]\nName=X\nExec=x\nHidden=true\n",
        )
        .unwrap();
        fs::write(d2.join("x.desktop"), "[Desktop Entry]\nName=X\nExec=x\n").unwrap();
        fs::write(d2.join("y.desktop"), "[Desktop Entry]\nName=Y\nExec=y\n").unwrap();
        let got = discover(&[d1, d2], &[]);
        assert_eq!(
            got.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["y.desktop"]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn fifo_desktop_does_not_block_and_symlink_works() {
        use std::os::unix::ffi::OsStrExt;
        let d = std::env::temp_dir().join(format!("sg-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let c = std::ffi::CString::new(d.join("f.desktop").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        fs::write(d.join("real"), "[Desktop Entry]\nName=R\nExec=r\n").unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("r.desktop")).unwrap();
        let got = discover(std::slice::from_ref(&d), &[]);
        assert_eq!(
            got.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["r.desktop"]
        );
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn default_wayland_dirs_respects_xdg_data_dirs_and_dedups() {
        let none = default_wayland_dirs_from(None);
        assert_eq!(
            none,
            vec![
                PathBuf::from("/usr/local/share/wayland-sessions"),
                PathBuf::from("/usr/share/wayland-sessions"),
            ]
        );

        let empty = default_wayland_dirs_from(Some(OsStr::new("")));
        assert_eq!(empty, none);

        let nixos = default_wayland_dirs_from(Some(OsStr::new(
            "/nix/store/abc-desktops/share::relative/share:/run/current-system/sw/share:/usr/share:/nix/store/abc-desktops/share",
        )));
        assert_eq!(
            nixos,
            vec![
                PathBuf::from("/nix/store/abc-desktops/share/wayland-sessions"),
                PathBuf::from("/run/current-system/sw/share/wayland-sessions"),
                PathBuf::from("/usr/share/wayland-sessions"),
                PathBuf::from("/usr/local/share/wayland-sessions"),
            ]
        );
    }
}
