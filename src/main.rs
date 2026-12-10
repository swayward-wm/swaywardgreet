mod app;
mod cli;
mod config;
mod fsutil;
mod greetd;
mod power;
mod scale;
mod sessions;
mod state_file;
mod surface;
mod ui;
mod users;

use std::io;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command};

fn init_logging(cli: &Cli) {
    let default = match (cli.quiet, cli.verbose) {
        (true, _) => "error",
        (_, 0) => "info",
        (_, 1) => "debug",
        _ => "trace",
    };
    // Explicit -v/-q win over RUST_LOG; otherwise RUST_LOG applies.
    let filter = if cli.quiet || cli.verbose > 0 {
        EnvFilter::new(default)
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default))
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Completions never touch the config or logging.
    if let Some(Command::Completions { shell }) = &cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(*shell, &mut cmd, "swaywardgreet", &mut io::stdout());
        return ExitCode::SUCCESS;
    }
    init_logging(&cli);
    match &cli.command {
        Some(Command::Validate) => config::validate::run(&cli.config),
        Some(Command::Sessions) => {
            // Best effort: an unreadable or broken config falls back to the defaults, as in the
            // greeter itself.
            let (config, _) = config::Config::load_or_fallback(&cli.config);
            let custom = app::custom_sessions_from_config(&config.session.custom_sessions);
            let wayland_dirs = config.session.effective_wayland_dirs();
            for s in sessions::discover(&wayland_dirs, &custom) {
                println!("{}\t{}\t{}", s.id, s.name, s.cmd.join(" "));
            }
            ExitCode::SUCCESS
        }
        Some(Command::Users) => {
            for u in users::discover(true) {
                println!("{}\t{}\t{}", u.username, u.display_name, u.uid);
            }
            ExitCode::SUCCESS
        }
        None => app::run(&cli),
        Some(Command::Completions { .. }) => unreachable!(),
    }
}
