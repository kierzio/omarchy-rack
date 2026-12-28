use std::process::ExitCode;

use clap::Parser;
use timewarp::cli::{Cli, Command, execute};
use timewarp::sandbox::EXIT_INTERNAL;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let failure = match cli.command {
        Command::Run(_) => EXIT_INTERNAL,
        Command::Diff { .. } => 2,
        _ => 1,
    };
    match execute(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("timewarp: error: {err:#}");
            ExitCode::from(failure)
        }
    }
}
