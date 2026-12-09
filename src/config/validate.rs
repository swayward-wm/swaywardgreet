//! `swaywardgreet validate`: parse the config and check the unprivileged `greeter` user can read
//! everything it names.

use std::collections::VecDeque;
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::{Config, LoadError, Widget};

/// Who the greeter runs as, for permission checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    pub uid: u32,
    pub gids: Vec<u32>,
}

impl Principal {
    /// The `greeter` user from NSS; `None` if it does not exist.
    pub fn lookup(name: &str) -> Option<Self> {
        let cname = CString::new(name).ok()?;
        // SAFETY: single-threaded CLI use; the result is copied out immediately.
        let (uid, gid) = unsafe {
            let pw = libc::getpwnam(cname.as_ptr());
            if pw.is_null() {
                return None;
            }
            ((*pw).pw_uid, (*pw).pw_gid)
        };
        let mut n: libc::c_int = 32;
        let mut groups: Vec<libc::gid_t> = vec![0; n as usize];
        loop {
            // SAFETY: `groups` has room for `n` entries.
            let rc = unsafe {
                libc::getgrouplist(cname.as_ptr(), gid as _, groups.as_mut_ptr() as _, &mut n)
            };
            if rc >= 0 {
                groups.truncate(n as usize);
                break;
            }
            groups.resize(n.max(1) as usize * 2, 0);
            n = groups.len() as libc::c_int;
        }
        let mut gids: Vec<u32> = groups.into_iter().collect();
        if !gids.contains(&gid) {
            gids.push(gid);
        }
        Some(Self {
            name: name.to_owned(),
            uid,
            gids,
        })
    }

    /// Stand-in when there is no `greeter` user: only world permissions count.
    pub fn nobody() -> Self {
        Self {
            name: "an unprivileged user".into(),
            uid: u32::MAX - 1,
            gids: Vec::new(),
        }
    }

    /// The permission triple (rwx bits) that applies to this principal.
    fn class(&self, meta: &std::fs::Metadata) -> u32 {
        let mode = meta.mode();
        if self.uid == meta.uid() {
            (mode >> 6) & 7
        } else if self.gids.contains(&meta.gid()) {
            (mode >> 3) & 7
        } else {
            mode & 7
        }
    }
}

/// Why `principal` cannot read `path`, or `None` if it can (classic mode bits; ACLs are not
/// consulted).
pub fn unreadable_reason(path: &Path, principal: &Principal) -> Option<String> {
    unreadable_reason_below(path, principal, None)
}

/// Like [`unreadable_reason`], but directories at or above `root` are not checked (tests run in a
/// scratch directory whose own ancestors we do not control).
pub(super) fn unreadable_reason_below(
    path: &Path,
    principal: &Principal,
    root: Option<&Path>,
) -> Option<String> {
    if principal.uid == 0 {
        return None;
    }
    let root = root.and_then(|r| std::fs::canonicalize(r).ok());
    let search = |dir: &Path| -> Option<String> {
        // Directories above the test root are not ours to judge.
        if root.as_deref().is_some_and(|r| r.starts_with(dir)) && root.as_deref() != Some(dir) {
            return None;
        }
        let meta = match std::fs::metadata(dir) {
            Ok(m) => m,
            Err(err) => return Some(format!("cannot be resolved: {dir:?}: {err}")),
        };
        (principal.class(&meta) & 0o1 == 0).then(|| {
            let hint = if meta.mode() & 0o077 == 0 {
                " (a private directory; move the file to e.g. /etc/swayward/)"
            } else {
                ""
            };
            format!(
                "directory {dir:?} (mode {:04o}) is not searchable by {}{hint}",
                meta.mode() & 0o7777,
                principal.name
            )
        })
    };

    // Walk the path as written, one component at a time, as the kernel would for the greeter:
    // every directory entered (including through `..` and symlinks) needs search permission.
    let Ok(abs) = std::path::absolute(path) else {
        return Some("cannot be made absolute".into());
    };
    let mut queue: VecDeque<PathBuf> = abs.components().map(|c| c.as_os_str().into()).collect();
    let mut cur = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = queue.pop_front() {
        match Path::new(&part).components().next() {
            Some(Component::RootDir) => cur = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                if let Some(why) = search(&cur) {
                    return Some(why);
                }
                cur.pop();
            }
            Some(Component::Normal(name)) => {
                if let Some(why) = search(&cur) {
                    return Some(why);
                }
                let next = cur.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(m) if m.file_type().is_symlink() => {
                        links += 1;
                        if links > 40 {
                            return Some("too many levels of symbolic links".into());
                        }
                        let Ok(target) = std::fs::read_link(&next) else {
                            return Some(format!("cannot read symlink {next:?}"));
                        };
                        for c in target.components().rev() {
                            queue.push_front(c.as_os_str().into());
                        }
                    }
                    Ok(_) => cur = next,
                    Err(err) => return Some(format!("cannot be resolved: {err}")),
                }
            }
            _ => {}
        }
    }
    match std::fs::metadata(&cur) {
        Ok(meta) if principal.class(&meta) & 0o4 == 0 => Some(format!(
            "mode {:04o} is not readable by {}",
            meta.mode() & 0o7777,
            principal.name
        )),
        Ok(_) => None,
        Err(err) => Some(format!("cannot be read: {err}")),
    }
}

/// Everything `validate` found.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Parse failure, rendered; the config is unusable.
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub files: Vec<PathBuf>,
}

impl Outcome {
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }
}

/// Parse `path` with all includes, then check readability of every file and asset by `principal`.
pub fn validate(path: &Path, principal: &Principal) -> Outcome {
    validate_below(path, principal, None)
}

pub(super) fn validate_below(path: &Path, principal: &Principal, root: Option<&Path>) -> Outcome {
    let mut out = Outcome::default();
    let parsed = match Config::load(path) {
        Ok(p) => p,
        Err(err @ LoadError::Read { .. } | err @ LoadError::Parse { .. }) => {
            out.error = Some(err.banner());
            return out;
        }
    };
    out.warnings = parsed.warnings;
    let check = |what: &str, p: &Path, out: &mut Outcome| {
        if let Some(why) = unreadable_reason_below(p, principal, root) {
            out.warnings.push(format!(
                "{what} {p:?} is not readable by {}: {why}",
                principal.name
            ));
        }
    };
    // An absent file here is an `include ... optional=true` that was skipped.
    for file in parsed.includes.iter().filter(|f| f.exists()) {
        check("config file", file, &mut out);
    }
    for widget in &parsed.config.widgets {
        match widget {
            Widget::Background(bg) => {
                if let Some(p) = &bg.path {
                    check("wallpaper", p, &mut out);
                }
            }
            Widget::Image(img) => check("image", &img.path, &mut out),
            _ => {}
        }
    }
    out.files = parsed.includes;
    out
}

/// CLI entry point: prints findings, returns the exit code.
pub fn run(path: &Path) -> std::process::ExitCode {
    let principal = Principal::lookup("greeter").unwrap_or_else(|| {
        eprintln!("warning: no `greeter` user found; checking world-readability only");
        Principal::nobody()
    });
    let out = validate(path, &principal);
    for w in &out.warnings {
        eprintln!("warning: {w}");
    }
    if let Some(err) = &out.error {
        eprintln!("{err}");
        return std::process::ExitCode::FAILURE;
    }
    println!("{}: ok ({} file(s) read)", path.display(), out.files.len());
    std::process::ExitCode::SUCCESS
}
