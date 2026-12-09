//! Power actions: suspend, reboot, reboot-to-firmware, poweroff.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{io, thread};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_LIMIT: usize = 4096;
const READ_BUDGET_CHUNKS: usize = 8;

/// One candidate way to perform an action: argv steps run in order.
pub type Steps = Vec<Vec<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Suspend,
    Reboot,
    RebootToFirmware,
    Poweroff,
}

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

impl PowerAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Suspend => "Suspend",
            Self::Reboot => "Reboot",
            Self::RebootToFirmware => "UEFI / BIOS",
            Self::Poweroff => "Power off",
        }
    }

    pub fn confirm_label(self) -> &'static str {
        match self {
            Self::Suspend => "Suspend?",
            Self::Reboot => "Reboot?",
            Self::RebootToFirmware => "UEFI / BIOS?",
            Self::Poweroff => "Power off?",
        }
    }

    fn tail(self) -> &'static [&'static str] {
        match self {
            Self::Suspend => &["suspend"],
            Self::Reboot => &["reboot"],
            Self::RebootToFirmware => &["reboot", "--firmware-setup"],
            Self::Poweroff => &["poweroff"],
        }
    }

    fn busctl(args: &[&str]) -> Vec<String> {
        let mut v = sv(&[
            "busctl",
            "--system",
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        ]);
        v.extend(args.iter().map(|s| s.to_string()));
        v
    }

    /// Candidates tried in order while the first step's binary is missing:
    /// `systemctl`, then logind over `busctl` (systemd's `loginctl` has no
    /// power verbs), then `loginctl` (elogind).
    pub fn default_commands(self) -> Vec<Steps> {
        let with_bin = |bin: &str| {
            let mut v = sv(&[bin, "--no-ask-password"]);
            v.extend(self.tail().iter().map(|s| s.to_string()));
            v
        };
        let bus = match self {
            Self::Suspend => vec![Self::busctl(&["Suspend", "b", "false"])],
            Self::Reboot => vec![Self::busctl(&["Reboot", "b", "false"])],
            Self::Poweroff => vec![Self::busctl(&["PowerOff", "b", "false"])],
            Self::RebootToFirmware => vec![
                Self::busctl(&["SetRebootToFirmwareSetup", "b", "true"]),
                Self::busctl(&["Reboot", "b", "false"]),
            ],
        };
        vec![vec![with_bin("systemctl")], bus, vec![with_bin("loginctl")]]
    }
}

/// Probes for firmware-reboot support; injectable for tests.
pub trait FirmwareProbe {
    fn efi_present(&self) -> bool;
    fn logind_can_reboot_to_firmware(&self) -> bool;
}

/// Real probe: `/sys/firmware/efi` and logind via `busctl`.
pub struct SystemProbe;

impl FirmwareProbe for SystemProbe {
    fn efi_present(&self) -> bool {
        Path::new("/sys/firmware/efi").exists()
    }

    fn logind_can_reboot_to_firmware(&self) -> bool {
        let argv = PowerAction::busctl(&["CanRebootToFirmwareSetup"]);
        match run_capture(&argv, Duration::from_secs(2), true) {
            Ok(out) => parse_can_answer(&out),
            Err(_) => false,
        }
    }
}

/// Parses busctl output like `s "yes"`; only a literal "yes" counts.
pub fn parse_can_answer(out: &str) -> bool {
    out.trim().trim_start_matches("s ").trim().trim_matches('"') == "yes"
}

/// Whether the firmware-reboot button should be shown.
pub fn firmware_reboot_visible(probe: &dyn FirmwareProbe, has_command_override: bool) -> bool {
    has_command_override || (probe.efi_present() && probe.logind_can_reboot_to_firmware())
}

/// Splits a command string with simple shell quoting (' " and backslash).
pub fn shell_split(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut active = false;
    let mut quote: Option<char> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => match chars.next() {
                Some(n) => cur.push(n),
                None => return Err("trailing backslash in command".into()),
            },
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                active = true;
            }
            (None, c) if c.is_whitespace() => {
                if active || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    active = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in command".into());
    }
    if active || !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// Outcome of [`execute`].
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Ran,
    /// Preview mode: nothing was executed; message is for the banner.
    DryRun(String),
}

/// Runs a power action. `override_cmd` replaces the default commands; an
/// empty override is an error, never a silent fallback.
pub fn execute(
    action: PowerAction,
    override_cmd: Option<&[String]>,
    preview: bool,
    timeout: Duration,
) -> Result<Outcome, String> {
    let candidates: Vec<Steps> = match override_cmd {
        Some(c) if c.is_empty() || c[0].trim().is_empty() => {
            return Err(format!("{}: empty command override", action.label()));
        }
        Some(c) => vec![vec![c.to_vec()]],
        None => action.default_commands(),
    };
    if preview {
        let msg = format!(
            "Preview mode: would run {}",
            candidates[0]
                .iter()
                .map(|a| a.join(" "))
                .collect::<Vec<_>>()
                .join(" && ")
        );
        // e2e sync marker (tests/e2e/test_greeter.py); keep in sync.
        tracing::info!("{msg}");
        return Ok(Outcome::DryRun(msg));
    }
    'cand: for steps in &candidates {
        for (i, argv) in steps.iter().enumerate() {
            match run_capture(argv, timeout, false) {
                Ok(_) => {}
                Err(RunError::NotFound) if i == 0 => continue 'cand,
                Err(e) => return Err(format!("{}: {e}", action.label())),
            }
        }
        return Ok(Outcome::Ran);
    }
    Err(format!(
        "{}: command not found ({})",
        action.label(),
        candidates[0][0][0]
    ))
}

#[derive(Debug)]
enum RunError {
    NotFound,
    Other(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "command not found"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

/// A non-blocking pipe read end with a bounded capture buffer.
struct Pipe {
    fd: Option<OwnedFd>,
    buf: Vec<u8>,
}

impl Pipe {
    fn new(fd: Option<OwnedFd>) -> Self {
        if let Some(fd) = &fd {
            // SAFETY: plain fcntl on a valid fd we own.
            unsafe {
                let fl = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        Self {
            fd,
            buf: Vec::new(),
        }
    }

    /// Reads everything currently available; closes the pipe on EOF/error.
    fn read_ready(&mut self) {
        let Some(fd) = &self.fd else { return };
        let mut chunk = [0u8; 1024];
        // Bounded work per call so a flooding writer can't starve the
        // caller's deadline check.
        for _ in 0..READ_BUDGET_CHUNKS {
            // SAFETY: chunk is a valid writable buffer of the given length.
            let n = unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
            if n > 0 {
                let room = STDERR_LIMIT.saturating_sub(self.buf.len());
                self.buf.extend_from_slice(&chunk[..(n as usize).min(room)]);
            } else if n == 0 {
                self.fd = None;
                return;
            } else {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    if e.kind() != io::ErrorKind::WouldBlock {
                        self.fd = None;
                    }
                    return;
                }
            }
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf).trim().to_string()
    }
}

/// Waits up to `ms` for any open pipe to become readable, then reads them.
fn pump(pipes: [&mut Pipe; 2], ms: i32) {
    let [a, b] = pipes;
    let mut fds: Vec<libc::pollfd> = [&*a, &*b]
        .iter()
        .filter_map(|p| p.fd.as_ref())
        .map(|f| libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if fds.is_empty() {
        if ms > 0 {
            thread::sleep(Duration::from_millis(ms as u64));
        }
    } else {
        // SAFETY: fds is a valid array of pollfd.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    }
    a.read_ready();
    b.read_ready();
}

/// True once the child has exited, WITHOUT reaping it (the pid/pgid stays
/// reserved until `wait`, so `killpg` can't hit a recycled id).
fn exited_nowait(pid: libc::pid_t) -> bool {
    // SAFETY: zeroed siginfo is a valid out-parameter for waitid.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        r == 0 && info.si_pid() != 0
    }
}

/// Runs argv in its own session/process group with a deadline. Never blocks
/// past the deadline, even if a detached grandchild holds the pipes: stderr
/// (and stdout when `want_stdout`) are polled non-blockingly and closed on
/// return. Returns captured stdout (empty unless `want_stdout`).
fn run_capture(argv: &[String], timeout: Duration, want_stdout: bool) -> Result<String, RunError> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| RunError::Other("empty command".into()))?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(if want_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            RunError::NotFound
        } else {
            RunError::Other(format!("failed to start {prog}: {e}"))
        }
    })?;
    let pid = child.id() as libc::pid_t;
    let mut out = Pipe::new(child.stdout.take().map(OwnedFd::from));
    let mut err = Pipe::new(child.stderr.take().map(OwnedFd::from));
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        pump([&mut out, &mut err], left.as_millis().min(20) as i32);
        if exited_nowait(pid) {
            break;
        }
        if left.is_zero() {
            // Leader not yet reaped, so the pgid is still ours.
            // SAFETY: plain syscall on the group we created via setsid.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            let _ = child.wait();
            return Err(RunError::Other(format!(
                "timed out after {} ms running {prog}",
                timeout.as_millis()
            )));
        }
    }
    // Leader is a zombie (unreaped): kill stray group members, then reap.
    // SAFETY: as above.
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    let status = child
        .wait()
        .map_err(|e| RunError::Other(format!("wait failed: {e}")))?;
    // Take whatever is already buffered; never wait for EOF.
    pump([&mut out, &mut err], 0);
    drop((out.fd.take(), err.fd.take()));
    if status.success() {
        Ok(out.text())
    } else {
        let why = match err.text() {
            s if s.is_empty() => "no error output".to_string(),
            s => s,
        };
        Err(RunError::Other(format!("{prog} failed ({status}): {why}")))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "swg-power-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn process_alive(pid: libc::pid_t) -> bool {
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 only checks process existence.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some((_, after)) = stat.rsplit_once(')') {
                if after.trim_start().starts_with('Z') {
                    return false;
                }
            }
        }
        true
    }

    fn wait_until_dead(pid: libc::pid_t, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !process_alive(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        !process_alive(pid)
    }

    fn read_pid_file(path: &Path) -> libc::pid_t {
        std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read pid file {}: {e}", path.display()))
            .trim()
            .parse::<libc::pid_t>()
            .expect("valid pid")
    }

    /// Ensures a spawned helper process is killed even if a test assertion panics.
    struct PidGuard(Option<libc::pid_t>);

    impl PidGuard {
        fn new(pid: libc::pid_t) -> Self {
            Self(Some(pid))
        }

        fn kill_and_wait(&mut self) -> bool {
            if let Some(pid) = self.0.take() {
                // SAFETY: sending SIGKILL to a test helper PID we spawned.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                wait_until_dead(pid, Duration::from_secs(2))
            } else {
                true
            }
        }
    }

    impl Drop for PidGuard {
        fn drop(&mut self) {
            let _ = self.kill_and_wait();
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct P(bool, bool);
    impl FirmwareProbe for P {
        fn efi_present(&self) -> bool {
            self.0
        }
        fn logind_can_reboot_to_firmware(&self) -> bool {
            self.1
        }
    }

    fn sv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn labels() {
        assert_eq!(PowerAction::RebootToFirmware.label(), "UEFI / BIOS");
        assert_eq!(PowerAction::Poweroff.label(), "Power off");
        assert_eq!(PowerAction::Suspend.confirm_label(), "Suspend?");
        assert_eq!(PowerAction::Reboot.confirm_label(), "Reboot?");
        assert_eq!(
            PowerAction::RebootToFirmware.confirm_label(),
            "UEFI / BIOS?"
        );
        assert_eq!(PowerAction::Poweroff.confirm_label(), "Power off?");
    }

    #[test]
    fn firmware_gating() {
        for efi in [false, true] {
            for logind in [false, true] {
                assert_eq!(
                    firmware_reboot_visible(&P(efi, logind), false),
                    efi && logind
                );
                assert!(firmware_reboot_visible(&P(efi, logind), true));
            }
        }
    }

    #[test]
    fn parse_answers() {
        assert!(parse_can_answer("s \"yes\"\n"));
        assert!(!parse_can_answer("s \"no\"\n"));
        assert!(!parse_can_answer("s \"challenge\"\n"));
        assert!(!parse_can_answer("s \"na\""));
        assert!(!parse_can_answer(""));
    }

    #[test]
    fn default_commands() {
        for a in [
            PowerAction::Suspend,
            PowerAction::Reboot,
            PowerAction::RebootToFirmware,
            PowerAction::Poweroff,
        ] {
            let c = a.default_commands();
            assert_eq!(c.len(), 3);
            assert_eq!(c[0][0][0], "systemctl");
            assert_eq!(c[1][0][0], "busctl");
            assert_eq!(c[2][0][0], "loginctl");
            assert_eq!(c[0][0][1], "--no-ask-password");
            assert_eq!(c[2][0][1], "--no-ask-password");
        }
        assert_eq!(
            PowerAction::RebootToFirmware.default_commands()[0][0],
            sv(&[
                "systemctl",
                "--no-ask-password",
                "reboot",
                "--firmware-setup"
            ])
        );
        assert_eq!(
            PowerAction::Poweroff.default_commands()[2][0],
            sv(&["loginctl", "--no-ask-password", "poweroff"])
        );
        // systemd loginctl has no power verbs: busctl is the middle fallback.
        let bus = &PowerAction::Poweroff.default_commands()[1];
        assert_eq!(bus.len(), 1);
        assert_eq!(bus[0][6..], sv(&["PowerOff", "b", "false"])[..]);
        let fw = &PowerAction::RebootToFirmware.default_commands()[1];
        assert_eq!(fw.len(), 2);
        assert_eq!(
            fw[0][6..],
            sv(&["SetRebootToFirmwareSetup", "b", "true"])[..]
        );
        assert_eq!(fw[1][6..], sv(&["Reboot", "b", "false"])[..]);
    }

    #[test]
    fn empty_override_is_error() {
        for c in [sv(&[]), sv(&[""]), sv(&["  ", "x"])] {
            let r = execute(PowerAction::Reboot, Some(&c), false, DEFAULT_TIMEOUT);
            assert!(r.unwrap_err().contains("empty command override"));
            let r = execute(PowerAction::Reboot, Some(&c), true, DEFAULT_TIMEOUT);
            assert!(r.is_err());
        }
    }

    #[test]
    fn detached_grandchild_holding_stderr_does_not_hang() {
        let dir = TempDir::new("detached");
        // Success path: setsid'd grandchild escapes killpg, signals readiness by writing its PID,
        // and keeps stderr open while sleeping.
        let pid_ok = dir.0.join("ok.pid");
        let script = format!(
            "setsid sh -c 'echo $$ > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"; exec sleep 30' </dev/null >/dev/null & \
             i=0; while [ ! -f \"{0}\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; \
             [ -f \"{0}\" ] || exit 99; \
             exit 0",
            pid_ok.display()
        );
        let t = Instant::now();
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["sh", "-c", &script])),
            false,
            Duration::from_secs(2),
        );
        let pid = read_pid_file(&pid_ok);
        let mut guard = PidGuard::new(pid);
        assert_eq!(r, Ok(Outcome::Ran));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(
            process_alive(pid),
            "detached grandchild should still be alive after leader exit"
        );
        assert!(guard.kill_and_wait(), "failed to clean up detached helper");

        // Failure path: stderr already written is still reported without hanging on detached
        // writer.
        let pid_err = dir.0.join("err.pid");
        let script = format!(
            "echo boom >&2; \
             setsid sh -c 'echo $$ > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"; exec sleep 30' </dev/null >/dev/null & \
             i=0; while [ ! -f \"{0}\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; \
             [ -f \"{0}\" ] || exit 99; \
             exit 2",
            pid_err.display()
        );
        let t = Instant::now();
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["sh", "-c", &script])),
            false,
            Duration::from_secs(2),
        );
        let pid = read_pid_file(&pid_err);
        let mut guard = PidGuard::new(pid);
        assert!(r.unwrap_err().contains("boom"));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(
            process_alive(pid),
            "detached grandchild should still be alive after failing leader exit"
        );
        assert!(guard.kill_and_wait(), "failed to clean up detached helper");
    }

    #[test]
    fn normal_exit_kills_leftover_group_members() {
        // Same-group background child acknowledges startup via PID file and must be killed when
        // the leader exits normally.
        let dir = TempDir::new("grp-normal");
        let pid_file = dir.0.join("child.pid");
        let script = format!(
            "sh -c 'echo $$ > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"; exec sleep 30' & \
             i=0; while [ ! -f \"{0}\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; \
             [ -f \"{0}\" ] || exit 99; \
             exit 0",
            pid_file.display()
        );
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["sh", "-c", &script])),
            false,
            DEFAULT_TIMEOUT,
        );
        let pid = read_pid_file(&pid_file);
        let _guard = PidGuard::new(pid);
        assert_eq!(r, Ok(Outcome::Ran));
        assert!(
            wait_until_dead(pid, Duration::from_secs(2)),
            "background group member (pid {pid}) survived normal leader exit"
        );
    }

    #[test]
    fn split() {
        assert_eq!(
            shell_split("a  'b c' \"d\\\"e\" f\\ g").unwrap(),
            sv(&["a", "b c", "d\"e", "f g"])
        );
        assert!(shell_split("a 'b").is_err());
    }

    #[test]
    fn override_runs_and_fallback_on_enoent() {
        // Override that succeeds.
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["true"])),
            false,
            DEFAULT_TIMEOUT,
        );
        assert_eq!(r, Ok(Outcome::Ran));
        // Missing override binary: clear error, no fallback to defaults.
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["/nonexistent/swg-xyz"])),
            false,
            DEFAULT_TIMEOUT,
        );
        assert!(r.unwrap_err().contains("not found"));
    }

    #[test]
    fn run_capture_reports_not_found_and_stdout() {
        let r = run_capture(&sv(&["/nonexistent/swg-xyz"]), DEFAULT_TIMEOUT, false);
        assert!(matches!(r, Err(RunError::NotFound)));
        let r = run_capture(&sv(&["echo", "hi"]), DEFAULT_TIMEOUT, true).unwrap();
        assert_eq!(r, "hi");
    }

    #[test]
    fn fallback_order_and_policy_denial() {
        if let Ok(mode) = std::env::var("SWAYWARDGREET_TEST_POWER_FALLBACK") {
            let log_path = PathBuf::from(std::env::var("SWAYWARDGREET_TEST_POWER_LOG").unwrap());
            match mode.as_str() {
                "missing_first" => {
                    let r = execute(PowerAction::Reboot, None, false, DEFAULT_TIMEOUT);
                    assert_eq!(r, Ok(Outcome::Ran));
                    let log = std::fs::read_to_string(&log_path).unwrap();
                    assert_eq!(log, "busctl\n");
                }
                "policy_denial" => {
                    let r = execute(PowerAction::Reboot, None, false, DEFAULT_TIMEOUT);
                    let err = r.unwrap_err();
                    assert!(err.contains("Access denied"), "{err}");
                    let log = std::fs::read_to_string(&log_path).unwrap();
                    assert_eq!(log, "systemctl\n");
                }
                "firmware_step2_fail" => {
                    let r = execute(PowerAction::RebootToFirmware, None, false, DEFAULT_TIMEOUT);
                    let err = r.unwrap_err();
                    assert!(err.contains("reboot denied"), "{err}");
                    let log = std::fs::read_to_string(&log_path).unwrap();
                    assert_eq!(log, "busctl:SetRebootToFirmwareSetup\nbusctl:Reboot\n");
                }
                other => panic!("unexpected mode: {other}"),
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let run_case = |mode: &str, setup: &dyn Fn(&Path, &Path)| {
            let dir = TempDir::new(mode);
            let bin = dir.0.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let log = dir.0.join("calls.log");
            setup(&bin, &log);
            let out = Command::new(&exe)
                .args([
                    "--exact",
                    "power::tests::fallback_order_and_policy_denial",
                    "--test-threads=1",
                ])
                .env("PATH", &bin)
                .env("SWAYWARDGREET_TEST_POWER_FALLBACK", mode)
                .env("SWAYWARDGREET_TEST_POWER_LOG", &log)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // 1. Missing first binary (systemctl absent) falls back to busctl and stops.
        run_case("missing_first", &|bin, log| {
            write_script(
                bin,
                "busctl",
                &format!("#!/bin/sh\necho busctl >> \"{}\"\nexit 0\n", log.display()),
            );
            write_script(
                bin,
                "loginctl",
                &format!(
                    "#!/bin/sh\necho loginctl >> \"{}\"\nexit 0\n",
                    log.display()
                ),
            );
        });

        // 2. Non-ENOENT failure (policy denial) does NOT fall through to busctl or loginctl.
        run_case("policy_denial", &|bin, log| {
            write_script(
                bin,
                "systemctl",
                &format!(
                    "#!/bin/sh\necho systemctl >> \"{}\"\necho 'Access denied' >&2\nexit 1\n",
                    log.display()
                ),
            );
            write_script(
                bin,
                "busctl",
                &format!("#!/bin/sh\necho busctl >> \"{}\"\nexit 0\n", log.display()),
            );
            write_script(
                bin,
                "loginctl",
                &format!(
                    "#!/bin/sh\necho loginctl >> \"{}\"\nexit 0\n",
                    log.display()
                ),
            );
        });

        // 3. Firmware reboot: step 1 succeeds, step 2 fails -> never invokes loginctl.
        run_case("firmware_step2_fail", &|bin, log| {
            write_script(
                bin,
                "busctl",
                &format!(
                    "#!/bin/sh\n\
                     for a in \"$@\"; do\n\
                       if [ \"$a\" = \"SetRebootToFirmwareSetup\" ]; then\n\
                         echo busctl:SetRebootToFirmwareSetup >> \"{0}\"\n\
                         exit 0\n\
                       fi\n\
                       if [ \"$a\" = \"Reboot\" ]; then\n\
                         echo busctl:Reboot >> \"{0}\"\n\
                         echo 'reboot denied' >&2\n\
                         exit 1\n\
                       fi\n\
                     done\n\
                     exit 2\n",
                    log.display()
                ),
            );
            write_script(
                bin,
                "loginctl",
                &format!(
                    "#!/bin/sh\necho loginctl >> \"{}\"\nexit 0\n",
                    log.display()
                ),
            );
        });
    }

    #[test]
    fn timeout_kills_process_group() {
        let dir = TempDir::new("grp-timeout");
        let pid_file = dir.0.join("child.pid");
        let script = format!(
            "sh -c 'echo $$ > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"; exec sleep 30' & \
             i=0; while [ ! -f \"{0}\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; \
             exec sleep 30",
            pid_file.display()
        );
        let t = Instant::now();
        let r = execute(
            PowerAction::Suspend,
            Some(&sv(&["sh", "-c", &script])),
            false,
            Duration::from_millis(250),
        );
        let pid = read_pid_file(&pid_file);
        let _guard = PidGuard::new(pid);
        assert!(r.unwrap_err().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(
            wait_until_dead(pid, Duration::from_secs(2)),
            "background group member (pid {pid}) survived timeout killpg"
        );
    }

    #[test]
    fn nonzero_exit_captures_stderr() {
        let r = execute(
            PowerAction::Poweroff,
            Some(&sv(&["sh", "-c", "echo 'denied by polkit' >&2; exit 3"])),
            false,
            DEFAULT_TIMEOUT,
        );
        let e = r.unwrap_err();
        assert!(e.contains("denied by polkit"), "{e}");
        assert!(e.contains("Power off"), "{e}");
    }

    #[test]
    fn endless_stderr_flood_still_times_out() {
        let t = Instant::now();
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["sh", "-c", "yes >&2"])),
            false,
            Duration::from_millis(200),
        );
        assert!(r.unwrap_err().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn noisy_stderr_is_bounded() {
        let r = execute(
            PowerAction::Reboot,
            Some(&sv(&["sh", "-c", "yes x | head -c 2000000 >&2; exit 1"])),
            false,
            DEFAULT_TIMEOUT,
        );
        assert!(r.unwrap_err().len() < STDERR_LIMIT + 200);
    }

    #[test]
    fn preview_never_executes() {
        let dir = std::env::temp_dir().join(format!("swg-power-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("ran");
        let cmd = sv(&["touch", sentinel.to_str().unwrap()]);
        let r = execute(PowerAction::Reboot, Some(&cmd), true, DEFAULT_TIMEOUT).unwrap();
        assert!(matches!(&r, Outcome::DryRun(m) if m.starts_with("Preview mode: would run touch")));
        let r = execute(PowerAction::Reboot, None, true, DEFAULT_TIMEOUT).unwrap();
        assert_eq!(
            r,
            Outcome::DryRun("Preview mode: would run systemctl --no-ask-password reboot".into())
        );
        assert!(!sentinel.exists());
        // Sanity: the same command really creates it when not previewing.
        execute(PowerAction::Reboot, Some(&cmd), false, DEFAULT_TIMEOUT).unwrap();
        assert!(sentinel.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
