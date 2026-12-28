mod bpf_loader;
mod cli;
mod telemetry;
mod topology;
mod tui;

fn main() -> anyhow::Result<()> {
    cli::run()
}
