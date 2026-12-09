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
            c if c.is_control() => o.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[derive(knuffel::Decode, Default)]
struct Doc {
    #[knuffel(child, unwrap(argument))]
    last_user: Option<String>,
    #[knuffel(child, unwrap(argument))]
    last_session: Option<String>,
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

    /// Parse; malformed documents yield the default (logged).
    pub fn from_kdl(text: &str) -> Self {
        match knuffel::parse::<Doc>(FILE_NAME, text) {
            Ok(d) => Self {
                last_user: d.last_user.filter(|s| !s.is_empty()),
                last_session: d.last_session.filter(|s| !s.is_empty()),
            },
            Err(e) => {
                tracing::warn!("ignoring malformed {FILE_NAME}: {}", miette::Report::new(e));
                Self::default()
            }
        }
    }
}

/// Load state; missing or unreadable file yields the default.
pub fn load(state_dir: &Path) -> PersistedState {
    match crate::fsutil::read_regular_to_string(&state_dir.join(FILE_NAME)) {
        Some(t) => PersistedState::from_kdl(&t),
        None => {
            tracing::debug!("no state loaded from {}", state_dir.display());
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
    try_save_with(dir, state, |_| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        dir.join(format!(
            ".{FILE_NAME}.{:x}{:x}{n:x}",
            std::process::id(),
            nanos
        ))
    })
}

fn try_save_with(
    dir: &Path,
    state: &PersistedState,
    mut next_tmp: impl FnMut(usize) -> std::path::PathBuf,
) -> std::io::Result<()> {
    if !dir.is_dir() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let data = state.to_kdl();
    let mut last_err = None;
    for attempt in 0..16 {
        let tmp = next_tmp(attempt);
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

/// Resolve the initial user: configured default if present, else persisted
/// `last-user` if present, else first discovered. `None` if the list is empty.
pub fn resolve_user<'a>(
    default: Option<&str>,
    state: &PersistedState,
    users: &'a [UserEntry],
) -> Option<&'a UserEntry> {
    [default, state.last_user.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|n| users.iter().find(|u| u.username == n))
        .or_else(|| users.first())
}

/// Resolve the initial session by id with the same precedence. Matches either the full session id
/// (e.g. `swayward.desktop` or a custom-session id) or the bare `.desktop` stem (`swayward`), with
/// exact matches taking precedence over stem matches.
pub fn resolve_session<'a>(
    default: Option<&str>,
    state: &PersistedState,
    sessions: &'a [Session],
) -> Option<&'a Session> {
    [default, state.last_session.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|n| {
            sessions.iter().find(|s| s.id == n).or_else(|| {
                sessions
                    .iter()
                    .find(|s| s.id.strip_suffix(".desktop") == Some(n))
            })
        })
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
            PersistedState::from_kdl("last-user \"x\"\nunknown 1\n").last_user,
            None // unknown nodes make the document invalid: fall back to default
        );
        assert_eq!(PersistedState::from_kdl(""), PersistedState::default());
    }

    #[test]
    fn existing_temp_name_not_clobbered() {
        let d = tmp("excl");
        fs::create_dir_all(&d).unwrap();
        let colliding = d.join(".state.kdl.colliding");
        let fresh = d.join(".state.kdl.fresh");
        fs::write(&colliding, "preserve-me").unwrap();

        let mut attempts = 0;
        let state = st("alice", "swayward.desktop");
        try_save_with(&d, &state, |attempt| {
            attempts += 1;
            if attempt == 0 {
                colliding.clone()
            } else {
                fresh.clone()
            }
        })
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(fs::read_to_string(&colliding).unwrap(), "preserve-me");
        assert!(!fresh.exists());
        assert_eq!(load(&d), state);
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
            resolve_session(Some("s2"), &state, &sessions).unwrap().id,
            "s2.desktop"
        );
        // Exact match takes precedence over `.desktop` stem match.
        let custom_and_desktop = [sess("s2.desktop"), sess("s2")];
        assert_eq!(
            resolve_session(Some("s2"), &state, &custom_and_desktop)
                .unwrap()
                .id,
            "s2"
        );
        assert_eq!(
            resolve_session(None, &state, &sessions).unwrap().id,
            "s1.desktop"
        );
        assert_eq!(
            resolve_session(Some("s2.desktop"), &st("a", "s1.desktop"), &sessions)
                .unwrap()
                .id,
            "s2.desktop"
        );
    }

    #[test]
    fn kdl_parsed_with_knuffel() {
        let t =
            "/* block\ncomment */\nlast-user \"a\\\"b\"; last-session \"s\\u{41}.desktop\"\n// c\n";
        let p = PersistedState::from_kdl(t);
        assert_eq!(p.last_user.as_deref(), Some("a\"b"));
        assert_eq!(p.last_session.as_deref(), Some("sA.desktop"));
        // control chars survive a round trip
        let s = st("a\u{1}b\nc", "x");
        assert_eq!(PersistedState::from_kdl(&s.to_kdl()), s);
        assert_eq!(
            PersistedState::from_kdl("last-user {{{ broken"),
            PersistedState::default()
        );
    }

    #[test]
    fn fifo_state_file_does_not_block() {
        use std::os::unix::ffi::OsStrExt;
        let d = tmp("fifo");
        fs::create_dir_all(&d).unwrap();
        let c = std::ffi::CString::new(d.join(FILE_NAME).as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(load(&d), PersistedState::default());
        fs::remove_dir_all(d).unwrap();
    }
}
