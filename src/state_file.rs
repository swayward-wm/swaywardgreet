//! Atomic `state.kdl` persistence (last user + last session id only).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sessions::Session;
use crate::users::UserEntry;

pub const FILE_NAME: &str = "state.kdl";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersistedState {
    pub last_user: Option<String>,
    pub last_session: Option<String>,
}

fn quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn unquote(s: &str) -> Option<String> {
    let s = s.trim().strip_prefix('"')?;
    let mut out = String::new();
    let mut it = s.chars();
    loop {
        match it.next()? {
            '"' => return Some(out),
            '\\' => out.push(match it.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c => c,
            }),
            c => out.push(c),
        }
    }
}

impl PersistedState {
    pub fn to_kdl(&self) -> String {
        let mut s = String::new();
        if let Some(u) = &self.last_user {
            s += &format!("last-user {}\n", quote(u));
        }
        if let Some(x) = &self.last_session {
            s += &format!("last-session {}\n", quote(x));
        }
        s
    }

    pub fn from_kdl(text: &str) -> Self {
        let mut st = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("last-user ") {
                st.last_user = unquote(v).filter(|s| !s.is_empty());
            } else if let Some(v) = line.strip_prefix("last-session ") {
                st.last_session = unquote(v).filter(|s| !s.is_empty());
            }
        }
        st
    }
}

/// Load state; missing or unreadable file yields the default.
pub fn load(state_dir: &Path) -> PersistedState {
    match fs::read_to_string(state_dir.join(FILE_NAME)) {
        Ok(t) => PersistedState::from_kdl(&t),
        Err(e) => {
            tracing::debug!("no state loaded from {}: {e}", state_dir.display());
            PersistedState::default()
        }
    }
}

/// Save state atomically. Never fails the caller: problems are logged and
/// `false` is returned.
pub fn save(state_dir: &Path, state: &PersistedState) -> bool {
    match try_save(state_dir, state) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("state persistence disabled ({}): {e}", state_dir.display());
            false
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn try_save(dir: &Path, state: &PersistedState) -> std::io::Result<()> {
    if !dir.is_dir() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let data = state.to_kdl();
    let mut last_err = None;
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".{FILE_NAME}.{:x}{:x}{n:x}",
            std::process::id(),
            nanos
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(mut f) => {
                let r = f
                    .write_all(data.as_bytes())
                    .and_then(|()| f.sync_all())
                    .and_then(|()| fs::rename(&tmp, dir.join(FILE_NAME)));
                if r.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
                return r;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("temp file exhausted")))
}

/// Resolve the initial user: persisted if still present, else config default
/// if present, else first discovered. `None` if the list is empty.
pub fn resolve_user<'a>(
    default: Option<&str>,
    state: &PersistedState,
    users: &'a [UserEntry],
) -> Option<&'a UserEntry> {
    [state.last_user.as_deref(), default]
        .into_iter()
        .flatten()
        .find_map(|n| users.iter().find(|u| u.username == n))
        .or_else(|| users.first())
}

/// Resolve the initial session by id with the same fallback order.
pub fn resolve_session<'a>(
    default: Option<&str>,
    state: &PersistedState,
    sessions: &'a [Session],
) -> Option<&'a Session> {
    [state.last_session.as_deref(), default]
        .into_iter()
        .flatten()
        .find_map(|n| sessions.iter().find(|s| s.id == n))
        .or_else(|| sessions.first())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("sg-state-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    fn st(u: &str, s: &str) -> PersistedState {
        PersistedState {
            last_user: Some(u.into()),
            last_session: Some(s.into()),
        }
    }

    #[test]
    fn round_trip_and_perms() {
        let d = tmp("rt");
        let s = st("al\"ice\\", "sway.desktop");
        assert!(save(&d, &s)); // creates dir
        assert_eq!(
            fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(d.join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(load(&d), s);
        // overwrite leaves no temp files
        assert!(save(&d, &st("bob", "x.desktop")));
        assert_eq!(load(&d), st("bob", "x.desktop"));
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn kdl_has_only_two_keys() {
        let k = st("a", "b.desktop").to_kdl();
        assert_eq!(k, "last-user \"a\"\nlast-session \"b.desktop\"\n");
        assert_eq!(
            PersistedState::from_kdl("garbage\nlast-user \"x\"\n")
                .last_user
                .as_deref(),
            Some("x")
        );
        assert_eq!(PersistedState::from_kdl(""), PersistedState::default());
    }

    #[test]
    fn existing_temp_name_not_clobbered() {
        // create_new semantics: a pre-existing file at the temp path is an error.
        let d = tmp("excl");
        fs::create_dir_all(&d).unwrap();
        let p = d.join("t");
        fs::write(&p, "x").unwrap();
        let e = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn unwritable_dir_degrades() {
        let d = tmp("ro");
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o500)).unwrap();
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            assert!(!save(&d, &st("a", "b")));
            assert!(!save(&d.join("sub"), &st("a", "b")));
        }
        assert_eq!(load(&d), PersistedState::default());
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(d).unwrap();
        assert!(!save(Path::new("/proc/nonexistent/x"), &st("a", "b")));
    }

    fn user(n: &str) -> UserEntry {
        UserEntry {
            username: n.into(),
            display_name: n.into(),
            uid: 1000,
            home: "/h".into(),
            shell: "/bin/sh".into(),
        }
    }
    fn sess(id: &str) -> Session {
        Session {
            id: id.into(),
            name: id.into(),
            cmd: vec!["x".into()],
            env: vec![],
            desktop_names: vec![],
        }
    }

    #[test]
    fn stale_fallbacks() {
        let users = [user("a"), user("b")];
        let sessions = [sess("s1.desktop"), sess("s2.desktop")];
        let state = st("gone", "gone.desktop");
        assert_eq!(
            resolve_user(Some("b"), &state, &users).unwrap().username,
            "b"
        );
        assert_eq!(
            resolve_user(Some("zz"), &state, &users).unwrap().username,
            "a"
        );
        assert_eq!(
            resolve_user(None, &st("b", ""), &users).unwrap().username,
            "b"
        );
        assert!(resolve_user(None, &state, &[]).is_none());
        assert_eq!(
            resolve_session(Some("s2.desktop"), &state, &sessions)
                .unwrap()
                .id,
            "s2.desktop"
        );
        assert_eq!(
            resolve_session(None, &state, &sessions).unwrap().id,
            "s1.desktop"
        );
        assert_eq!(
            resolve_session(Some("s2.desktop"), &st("a", "s1.desktop"), &sessions)
                .unwrap()
                .id,
            "s1.desktop"
        );
    }
}
