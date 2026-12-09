use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellRole {
    Layer,
    Xdg,
}

#[derive(Debug, Parser)]
#[command(
    name = "swaywardgreet",
    version,
    about = "greetd greeter for the swayward-wm family"
)]
pub struct Cli {
    /// Config file path.
    #[arg(
        short,
        long,
        global = true,
        env = "SWAYWARDGREET_CONFIG",
        default_value = "/etc/swaywardgreet/config.kdl"
    )]
    pub config: PathBuf,

    /// Writable directory for state.kdl.
    #[arg(long, default_value = "/var/cache/swaywardgreet")]
    pub state_dir: PathBuf,

    /// Wayland display to connect to.
    #[arg(long)]
    pub display: Option<String>,

    /// Force the surface role.
    #[arg(long, value_enum)]
    pub shell: Option<ShellRole>,

    /// Draw in a window with a mock greetd backend and dry-run power actions.
    #[arg(long)]
    pub preview: bool,

    /// Output name to emulate under --preview.
    #[arg(long)]
    pub preview_output: Option<String>,

    /// Skip the fade-in animation.
    #[arg(long)]
    pub no_fade_in: bool,

    /// More logging.
    #[arg(short, long, action = clap::ArgAction::Count, conflicts_with = "quiet")]
    pub verbose: u8,

    /// Less logging.
    #[arg(short, long)]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Parse the config (and includes) and report problems.
    Validate,
    /// List discovered sessions.
    Sessions,
    /// List discovered users.
    Users,
    /// Print shell completions.
    Completions { shell: Shell },
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("swaywardgreet").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults() {
        let cli = parse(&[]);
        assert!(cli.command.is_none());
        assert_eq!(cli.state_dir, PathBuf::from("/var/cache/swaywardgreet"));
        assert!(!cli.preview && !cli.no_fade_in && !cli.quiet);
        assert_eq!(cli.verbose, 0);
    }

    #[test]
    fn flags() {
        let cli = parse(&[
            "-c",
            "/tmp/a.kdl",
            "--state-dir",
            "/tmp/s",
            "--display",
            "wayland-9",
            "--shell",
            "xdg",
            "--preview",
            "--preview-output",
            "DP-1",
            "--no-fade-in",
            "-v",
        ]);
        assert_eq!(cli.config, PathBuf::from("/tmp/a.kdl"));
        assert_eq!(cli.state_dir, PathBuf::from("/tmp/s"));
        assert_eq!(cli.display.as_deref(), Some("wayland-9"));
        assert_eq!(cli.shell, Some(ShellRole::Xdg));
        assert!(cli.preview && cli.no_fade_in);
        assert_eq!(cli.preview_output.as_deref(), Some("DP-1"));
        assert_eq!(cli.verbose, 1);
        assert_eq!(parse(&["--shell", "layer"]).shell, Some(ShellRole::Layer));
        assert!(parse(&["-q"]).quiet);
        assert!(Cli::try_parse_from(["swaywardgreet", "-q", "-v"]).is_err());
    }

    #[test]
    fn config_env_and_default() {
        // Run env-var precedence checks in isolated subprocesses so the test runner's
        // process environment is never mutated in parallel.
        if let Ok(mode) = std::env::var("SWAYWARDGREET_TEST_CLI_ENV_MODE") {
            match mode.as_str() {
                "unset" => assert_eq!(
                    parse(&[]).config,
                    PathBuf::from("/etc/swaywardgreet/config.kdl")
                ),
                "set" => {
                    assert_eq!(parse(&[]).config, PathBuf::from("/tmp/env.kdl"));
                    assert_eq!(
                        parse(&["-c", "/tmp/x.kdl"]).config,
                        PathBuf::from("/tmp/x.kdl")
                    );
                }
                other => panic!("unexpected mode: {other}"),
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        for (mode, env_val) in [("unset", None), ("set", Some("/tmp/env.kdl"))] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "cli::tests::config_env_and_default",
                "--test-threads=1",
            ])
            .env("SWAYWARDGREET_TEST_CLI_ENV_MODE", mode)
            .env_remove("SWAYWARDGREET_CONFIG");
            if let Some(v) = env_val {
                cmd.env("SWAYWARDGREET_CONFIG", v);
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "subprocess mode={mode} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
    }

    #[test]
    fn subcommands() {
        assert!(matches!(
            parse(&["validate"]).command,
            Some(Command::Validate)
        ));
        let cli = parse(&["validate", "-c", "/tmp/v.kdl"]);
        assert!(matches!(cli.command, Some(Command::Validate)));
        assert_eq!(cli.config, PathBuf::from("/tmp/v.kdl"));
        assert!(matches!(
            parse(&["sessions"]).command,
            Some(Command::Sessions)
        ));
        assert!(matches!(parse(&["users"]).command, Some(Command::Users)));
        assert!(matches!(
            parse(&["completions", "bash"]).command,
            Some(Command::Completions { shell: Shell::Bash })
        ));
        assert!(Cli::try_parse_from(["swaywardgreet", "completions"]).is_err());
    }
}
