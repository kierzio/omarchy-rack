use clap::Parser;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match ghost_display::cli::run(ghost_display::cli::Cli::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ghost-display: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
