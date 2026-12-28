mod autoeq;
mod cli;
mod fir;
mod measure;
mod pipewire;
mod plot;
mod profile;
mod sweep;
mod watcher;
mod wav;

use clap::Parser;

fn main() -> std::process::ExitCode {
    // Behave like other Unix tools when piped into `head`.
    // SAFETY: restoring the default disposition before any threads exist.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    match cli::Cli::parse().run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
