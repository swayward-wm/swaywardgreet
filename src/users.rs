//! NSS user discovery.

use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub const DEFAULT_UID_RANGE: (u32, u32) = (1000, 60000);
const LOGIN_DEFS: &str = "/etc/login.defs";

/// Serialises the process-global `getpwent` iterator.
static PW_LOCK: Mutex<()> = Mutex::new(());
/// Number of completed `endpwent` teardowns (observable by tests).
static PW_ENDS: AtomicUsize = AtomicUsize::new(0);

/// Calls `setpwent` on creation and `endpwent` on drop (also on unwind).
struct PwGuard;

impl PwGuard {
    fn new() -> Self {
        // SAFETY: only called while PW_LOCK is held.
        unsafe { libc::setpwent() };
        PwGuard
    }
}

impl Drop for PwGuard {
    fn drop(&mut self) {
        // SAFETY: the guard is dropped before PW_LOCK is released.
        unsafe { libc::endpwent() };
        PW_ENDS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Run `f` holding the NSS iteration lock with a teardown guard.
fn with_pw_iteration<R>(f: impl FnOnce() -> R) -> R {
    let _lock = PW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _guard = PwGuard::new(); // declared after the lock: dropped first
    f()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserEntry {
    pub username: String,
    pub display_name: String,
    pub uid: u32,
    pub home: PathBuf,
    pub shell: PathBuf,
}

/// Parse `UID_MIN` / `UID_MAX` from login.defs text, falling back to defaults.
pub fn parse_login_defs(text: &str) -> (u32, u32) {
    let (mut min, mut max) = DEFAULT_UID_RANGE;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut it = line.split_whitespace();
        match (it.next(), it.next().and_then(|v| v.parse::<u32>().ok())) {
            (Some("UID_MIN"), Some(v)) => min = v,
            (Some("UID_MAX"), Some(v)) => max = v,
            _ => {}
        }
    }
    (min, max)
}

pub fn read_login_defs(path: &Path) -> (u32, u32) {
    std::fs::read_to_string(path).map_or(DEFAULT_UID_RANGE, |t| parse_login_defs(&t))
}

pub fn display_name_from_gecos(gecos: &str, username: &str) -> String {
    let first = gecos.split(',').next().unwrap_or("").trim();
    if first.is_empty() { username } else { first }.to_string()
}

fn is_login_shell(shell: &Path) -> bool {
    !matches!(
        shell.file_name().and_then(|n| n.to_str()),
        Some("nologin" | "false")
    )
}

/// Pure filter: UID range, login shell, `show_users`. Sorted by uid then name.
pub fn filter_users(
    entries: Vec<UserEntry>,
    uid_min: u32,
    uid_max: u32,
    show_users: bool,
) -> Vec<UserEntry> {
    if !show_users {
        return vec![];
    }
    let mut out: Vec<_> = entries
        .into_iter()
        .filter(|e| (uid_min..=uid_max).contains(&e.uid) && is_login_shell(&e.shell))
        .collect();
    out.sort_by(|a, b| a.uid.cmp(&b.uid).then_with(|| a.username.cmp(&b.username)));
    out
}

/// Enumerate every NSS account (unfiltered).
pub fn enumerate_all() -> Vec<UserEntry> {
    with_pw_iteration(|| {
        let mut out = vec![];
        // SAFETY: access to the passwd iterator is serialised by PW_LOCK; every
        // string is copied before the next getpwent call invalidates the buffer.
        unsafe {
            loop {
                let p = libc::getpwent();
                if p.is_null() {
                    break;
                }
                let p = &*p;
                let s = |c: *const libc::c_char| {
                    if c.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(c).to_string_lossy().into_owned()
                    }
                };
                let username = s(p.pw_name);
                let display_name = display_name_from_gecos(&s(p.pw_gecos), &username);
                out.push(UserEntry {
                    username,
                    display_name,
                    uid: p.pw_uid,
                    home: PathBuf::from(s(p.pw_dir)),
                    shell: PathBuf::from(s(p.pw_shell)),
                });
            }
        }
        out
    })
}

/// Discover login users using `/etc/login.defs` UID bounds.
pub fn discover(show_users: bool) -> Vec<UserEntry> {
    if !show_users {
        return vec![];
    }
    let (min, max) = read_login_defs(Path::new(LOGIN_DEFS));
    filter_users(enumerate_all(), min, max, show_users)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(name: &str, uid: u32, shell: &str) -> UserEntry {
        UserEntry {
            username: name.into(),
            display_name: name.into(),
            uid,
            home: PathBuf::from("/home").join(name),
            shell: shell.into(),
        }
    }

    #[test]
    fn login_defs_parsing() {
        let t = "# c\nUID_MIN\t\t 500\nUID_MAX 2000 # tail\nSYS_UID_MIN 1\n";
        assert_eq!(parse_login_defs(t), (500, 2000));
        assert_eq!(parse_login_defs("UID_MIN 1000\n"), (1000, 60000));
        assert_eq!(parse_login_defs("UID_MIN junk\n"), (1000, 60000));
        assert_eq!(parse_login_defs(""), (1000, 60000));
        assert_eq!(
            read_login_defs(Path::new("/nonexistent/login.defs")),
            (1000, 60000)
        );
    }

    #[test]
    fn filters_shells_and_range() {
        let entries = vec![
            u("a", 1001, "/bin/bash"),
            u("b", 1002, "/sbin/nologin"),
            u("c", 1003, "/run/current-system/sw/bin/nologin"),
            u("d", 1004, "/bin/false"),
            u("e", 1005, "/usr/bin/nologin"),
            u("root", 0, "/bin/bash"),
            u("nobody", 65534, "/bin/bash"),
            u("f", 1000, "/bin/zsh"),
            u("g", 60000, "/bin/zsh"),
        ];
        let got: Vec<_> = filter_users(entries, 1000, 60000, true)
            .into_iter()
            .map(|e| e.username)
            .collect();
        assert_eq!(got, ["f", "a", "g"]);
    }

    #[test]
    fn show_users_false_hides_all() {
        assert!(filter_users(vec![u("a", 1001, "/bin/sh")], 1000, 60000, false).is_empty());
        assert!(discover(false).is_empty());
    }

    #[test]
    fn gecos_display_name() {
        assert_eq!(display_name_from_gecos("Ada L,Room 1,,", "ada"), "Ada L");
        assert_eq!(display_name_from_gecos(",Room", "ada"), "ada");
        assert_eq!(display_name_from_gecos("", "ada"), "ada");
    }

    #[test]
    fn nss_enumeration_runs_concurrently() {
        let hs: Vec<_> = (0..4).map(|_| std::thread::spawn(enumerate_all)).collect();
        let r: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(r.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn endpwent_runs_on_unwind() {
        let before = PW_ENDS.load(Ordering::SeqCst);
        let r = std::panic::catch_unwind(|| with_pw_iteration(|| panic!("boom")));
        assert!(r.is_err());
        assert!(PW_ENDS.load(Ordering::SeqCst) > before);
        // lock is usable again afterwards
        let _ = enumerate_all();
    }
}
