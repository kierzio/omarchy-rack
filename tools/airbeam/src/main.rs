mod cli;

use airbeam::{camera, mesh, pairing, raop, status};
use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command, PairArgs, DEFAULT_NAME};
use std::future::Future;

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Pair(args) => pair(args),
        Command::Status { json } => status::run(json),
        Command::Up { name } => block_on(up(name)),
        Command::Airplay(a) => block_on(raop::run(airplay_options(a))),
        Command::Camera(a) => block_on(camera::run(camera::Options {
            port: a.port,
            v4l2: a.v4l2,
            v4l2_size: a.v4l2_size,
            tls_cert: a.tls_cert.zip(a.tls_key),
        })),
        Command::Mesh(a) => block_on(mesh::run(mesh::Options {
            port: a.port,
            name: a.name,
            peers: a.peers,
            clipboard: !a.no_clipboard,
            mdns: !a.no_mdns,
            one_shot: match (a.notify, a.ping) {
                (Some(title), _) => Some(mesh::Message::Notification { title, body: a.body }),
                (None, true) => Some(mesh::Message::Ping),
                _ => None,
            },
        })),
    }
}

fn airplay_options(a: cli::AirplayArgs) -> raop::Options {
    raop::Options {
        name: a.name,
        port: a.port,
        rsa_key: a.rsa_key,
        et: a.et,
        output: a.output,
        mdns: !a.no_mdns,
    }
}

/// Runs a service until it finishes or SIGINT/SIGTERM arrives. Returning drops
/// the service future, which unregisters mDNS records and kills child processes.
fn block_on(service: impl Future<Output = Result<()>>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting async runtime")?;
    let result = runtime.block_on(async {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        tokio::select! {
            r = service => r,
            _ = term.recv() => Ok(()),
            _ = int.recv() => Ok(()),
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

async fn up(name: String) -> Result<()> {
    // Create the key before the services start so they cannot race to do it.
    pairing::load_or_create()?;
    let airplay = raop::run(raop::Options {
        name: name.clone(),
        port: 5000,
        rsa_key: None,
        et: "0,1".into(),
        output: None,
        mdns: true,
    });
    let camera = camera::run(camera::Options {
        port: 5960,
        v4l2: None,
        v4l2_size: "1280x720".into(),
        tls_cert: None,
    });
    let mesh = mesh::run(mesh::Options {
        port: 5961,
        name: if name.is_empty() { DEFAULT_NAME.into() } else { name },
        peers: Vec::new(),
        clipboard: true,
        mdns: true,
        one_shot: None,
    });
    tokio::try_join!(airplay, camera, mesh)?;
    Ok(())
}

fn pair(args: PairArgs) -> Result<()> {
    if let Some(token) = args.set {
        let token = if token == "-" {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            line
        } else {
            token
        };
        let key = pairing::Key::from_hex(&token)?;
        pairing::save(&pairing::key_path()?, &key)?;
        println!("Pairing token saved (fingerprint {}).", key.fingerprint());
    } else if args.rotate {
        let key = pairing::Key::generate()?;
        pairing::save(&pairing::key_path()?, &key)?;
        println!("{}", key.to_hex());
        eprintln!("Rotated. Restart running services and re-pair other devices.");
    } else {
        // --print is also the default action.
        println!("{}", pairing::load_or_create()?.to_hex());
    }
    Ok(())
}
