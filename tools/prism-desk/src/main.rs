//! prism-desk: audio/AI-reactive WGSL wallpaper engine with AW-ELC ambilight.

mod ambilight;
mod audio_shm;
mod cli;
mod shaders;
mod telemetry;
mod wayland_gpu;

use clap::Parser;

fn main() {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,prism_desk=info"),
    )
    .init();
    let args = cli::Cli::parse();
    if !matches!(args.command, cli::Command::Run { .. }) {
        // Exit quietly, rather than panic, when piped into `head` and friends.
        // SAFETY: restoring the default disposition before any threads exist.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    if let Err(e) = cli::dispatch(args) {
        eprintln!("prism-desk: {e:#}");
        std::process::exit(1);
    }
}
