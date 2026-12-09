//! Wayland `.desktop` session discovery.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_WAYLAND_DIRS: &[&str] = &["/usr/share/wayland-sessions"];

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
            if seen.contains(id) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                tracing::debug!("cannot read {}", path.display());
                continue;
            };
            if let Some(s) = parse_desktop(id, &text) {
                seen.insert(id.to_string());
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
    let cmd = tokenize_exec(&exec?);
    if cmd.is_empty() {
        return None;
    }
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

/// Split a `;`-separated list (with `\;` escapes), dropping empty segments.
fn split_list(v: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(n) => cur.push(n),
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
pub fn tokenize_exec(s: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![];
    let mut cur = String::new();
    let mut active = false; // current token exists (even if empty quotes)
    let mut quoted = false;
    let mut it = s.chars().peekable();
    let mut push = |cur: &mut String, active: &mut bool| {
        if *active {
            args.push(std::mem::take(cur));
            *active = false;
        }
    };
    // Field-code stripping happens on unquoted-or-quoted text alike; track
    // whether a token consisted solely of field codes to drop it.
    let mut only_codes = true;
    let mut tokens_meta: Vec<bool> = vec![];
    while let Some(c) = it.next() {
        if quoted {
            match c {
                '"' => quoted = false,
                '\\' => match it.peek().copied() {
                    Some(n @ ('"' | '`' | '$' | '\\')) => {
                        it.next();
                        cur.push(n);
                        only_codes = false;
                    }
                    _ => {
                        cur.push('\\');
                        only_codes = false;
                    }
                },
                '%' => handle_percent(&mut it, &mut cur, &mut only_codes),
                c => {
                    cur.push(c);
                    only_codes = false;
                }
            }
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                active = true;
                only_codes = false;
            }
            ' ' | '\t' => {
                if active {
                    tokens_meta.push(only_codes && cur.is_empty());
                }
                push(&mut cur, &mut active);
                only_codes = true;
            }
            '%' => {
                active = true;
                handle_percent(&mut it, &mut cur, &mut only_codes);
            }
            c => {
                active = true;
                cur.push(c);
                only_codes = false;
            }
        }
    }
    if active {
        tokens_meta.push(only_codes && cur.is_empty());
    }
    push(&mut cur, &mut active);
    args.into_iter()
        .zip(tokens_meta)
        .filter(|(_, drop)| !drop)
        .map(|(a, _)| a)
        .collect()
}

fn handle_percent(
    it: &mut std::iter::Peekable<std::str::Chars>,
    cur: &mut String,
    only_codes: &mut bool,
) {
    // Any other code (f F u U i c k d D n N v m, unknown) is stripped.
    if let Some('%') = it.next() {
        cur.push('%');
        *only_codes = false;
    }
}

fn is_exec_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tokenizes_quotes_and_escapes() {
        assert_eq!(
            tokenize_exec(r#"sh -c "echo \"hi\" \$HOME \\ \`x\`""#),
            v(&["sh", "-c", r#"echo "hi" $HOME \ `x`"#])
        );
        assert_eq!(
            tokenize_exec(r#""/opt/my dir/app" a  b"#),
            v(&["/opt/my dir/app", "a", "b"])
        );
        assert_eq!(tokenize_exec(r#"a "" b"#), v(&["a", "", "b"]));
    }

    #[test]
    fn strips_field_codes() {
        for c in ["f", "F", "u", "U", "i", "c", "k"] {
            assert_eq!(
                tokenize_exec(&format!("app %{c} x")),
                v(&["app", "x"]),
                "%{c}"
            );
        }
        assert_eq!(
            tokenize_exec("app 100%% --x=%f"),
            v(&["app", "100%", "--x="])
        );
        assert_eq!(tokenize_exec("app %%"), v(&["app", "%"]));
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
}
