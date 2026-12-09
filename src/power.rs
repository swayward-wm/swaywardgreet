//! Power actions: suspend, reboot, reboot-to-firmware, poweroff.

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_LIMIT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Suspend,
    Reboot,
    RebootToFirmware,
    Poweroff,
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

    /// Arguments after the `systemctl` / `loginctl` binary.
    fn tail(self) -> &'static [&'static str] {
        match self {
            Self::Suspend => &["suspend"],
            Self::Reboot => &["reboot"],
            Self::RebootToFirmware => &["reboot", "--firmware-setup"],
            Self::Poweroff => &["poweroff"],
        }
    }

    /// Default argv candidates, tried in order until one is found on PATH.
    pub fn default_commands(self) -> Vec<Vec<String>> {
        ["systemctl", "loginctl"]
            .iter()
            .map(|bin| {
                let mut v = vec![bin.to_string(), "--no-ask-password".to_string()];
                v.extend(self.tail().iter().map(|s| s.to_string()));
                v
            })
            .collect()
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
        let argv: Vec<String> = [
            "busctl",
            "--system",
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "CanRebootToFirmwareSetup",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        match run_capture(&argv, Duration::from_secs(2)) {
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

/// Runs a power action. `override_cmd` replaces the default commands.
pub fn execute(
    action: PowerAction,
    override_cmd: Option<&[String]>,
    preview: bool,
    timeout: Duration,
) -> Result<Outcome, String> {
    let candidates = match override_cmd {
        Some(c) if !c.is_empty() => vec![c.to_vec()],
        _ => action.default_commands(),
    };
    if preview {
        let msg = format!("Preview mode: would run {}", candidates[0].join(" "));
        tracing::info!("{msg}");
        return Ok(Outcome::DryRun(msg));
    }
    for argv in &candidates {
        match run_capture(argv, timeout) {
            Ok(_) => return Ok(Outcome::Ran),
            Err(RunError::NotFound) => continue,
            Err(e) => return Err(format!("{}: {e}", action.label())),
        }
    }
    Err(format!(
        "{}: command not found ({})",
        action.label(),
        candidates[0][0]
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

fn read_bounded<R: Read>(mut r: R) -> String {
    let mut buf = Vec::new();
    let _ = (&mut r).take(STDERR_LIMIT as u64).read_to_end(&mut buf);
    // Drain the rest so the child never blocks on a full pipe.
    let _ = io::copy(&mut r, &mut io::sink());
    String::from_utf8_lossy(&buf).trim().to_string()
}

/// Runs argv in its own session/process group with a timeout.
/// Returns the (bounded) stderr on success too, for probes that need output
/// via stdout we use stderr-only here; busctl output is read from stdout below.
fn run_capture(argv: &[String], timeout: Duration) -> Result<String, RunError> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| RunError::Other("empty command".into()))?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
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
    let out_t = child
        .stdout
        .take()
        .map(|s| thread::spawn(|| read_bounded(s)));
    let err_t = child
        .stderr
        .take()
        .map(|s| thread::spawn(|| read_bounded(s)));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                // SAFETY: plain syscall on the group we created via setsid.
                unsafe { libc::killpg(pid, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Other(format!(
                    "timed out after {} ms running {prog}",
                    timeout.as_millis()
                )));
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(RunError::Other(format!("wait failed: {e}"))),
        }
    };
    // Stray group members would keep pipes open; make sure the group is gone.
    // SAFETY: as above.
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    let stdout = out_t.and_then(|t| t.join().ok()).unwrap_or_default();
    let stderr = err_t.and_then(|t| t.join().ok()).unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        let why = if stderr.is_empty() {
            "no error output".to_string()
        } else {
            stderr
        };
        Err(RunError::Other(format!("{prog} failed ({status}): {why}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(c[0][0], "systemctl");
            assert_eq!(c[1][0], "loginctl");
            for argv in &c {
                assert_eq!(argv[1], "--no-ask-password");
            }
        }
        assert_eq!(
            PowerAction::RebootToFirmware.default_commands()[0],
            sv(&[
                "systemctl",
                "--no-ask-password",
                "reboot",
                "--firmware-setup"
            ])
        );
        assert_eq!(
            PowerAction::Poweroff.default_commands()[1],
            sv(&["loginctl", "--no-ask-password", "poweroff"])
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
    fn fallback_chain_skips_enoent() {
        // Drive run_capture the way execute does with a custom candidate list.
        let cands = [sv(&["/nonexistent/swg-xyz"]), sv(&["true"])];
        let mut ran = false;
        for c in &cands {
            match run_capture(c, DEFAULT_TIMEOUT) {
                Err(RunError::NotFound) => continue,
                Ok(_) => {
                    ran = true;
                    break;
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert!(ran);
    }

    #[test]
    fn timeout_kills_process_group() {
        let t = Instant::now();
        let r = execute(
            PowerAction::Suspend,
            Some(&sv(&["sh", "-c", "sleep 10 & sleep 10"])),
            false,
            Duration::from_millis(100),
        );
        assert!(r.unwrap_err().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(3));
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
