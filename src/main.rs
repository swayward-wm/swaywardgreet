mod cli;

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
    let what = match &cli.command {
        Some(Command::Validate) => "validate",
        Some(Command::Sessions) => "sessions",
        Some(Command::Users) => "users",
        _ => "run",
    };
    tracing::error!("swaywardgreet {what}: not yet implemented");
    ExitCode::FAILURE
}
