//! End-to-end checks of the built binary with an isolated configuration.

use std::process::Command;

use hivemind::gguf::fixture::{Meta, write};

fn hivemind(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hivemind"))
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("PATH", "")
        .output()
        .unwrap()
}

#[test]
fn help_lists_every_subcommand() {
    let home = tempfile::tempdir().unwrap();
    let out = hivemind(home.path(), &["--help"]);
    let text = String::from_utf8_lossy(&out.stdout);
    for cmd in [
        "status", "scan", "plan", "worker", "serve", "init-mac", "--json",
    ] {
        assert!(text.contains(cmd), "missing {cmd}");
    }
}

#[test]
fn plan_json_for_a_split_ple_model() {
    let home = tempfile::tempdir().unwrap();
    let first = home.path().join("t-00001-of-00002.gguf");
    write(
        &first,
        &[("general.architecture", Meta::Str("t"))],
        &[("blk.0.ffn_up_exps.weight", 320)],
    )
    .unwrap();
    write(
        &home.path().join("t-00002-of-00002.gguf"),
        &[],
        &[("per_layer_token_embd.weight", 640)],
    )
    .unwrap();
    // A private discovery port keeps the test from seeing real workers.
    let config = home.path().join("c.toml");
    std::fs::write(
        &config,
        "discovery_port = 47999\nmulticast_addr = \"0.0.0.0\"\navahi = false\n",
    )
    .unwrap();
    let out = hivemind(
        home.path(),
        &[
            "plan",
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--model",
            first.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["plan"]["model"]["shards"].as_array().unwrap().len(), 2);
    assert!(
        v["plan"]["override_tensor"]
            .as_str()
            .unwrap()
            .contains("per_layer_token_embd=CPU")
    );
}

#[test]
fn errors_are_json_when_asked() {
    let home = tempfile::tempdir().unwrap();
    let out = hivemind(
        home.path(),
        &["--json", "plan", "--model", "/nonexistent.gguf"],
    );
    assert!(!out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["error"].as_str().unwrap().contains("not found"));
}
