//! The three built-in providers raced against protocol-faithful fakes: an
//! OpenAI-compatible SSE server, an Ollama NDJSON server and a `claude` binary.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;

use common::{Arena, agent, text};
use serde_json::{Value, json};

fn respond(mut stream: &TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Turn 1 writes files with tools; turn 2 checks the results and finishes.
fn reply_for(messages: &[Value], who: &str) -> String {
    if messages.len() <= 2 {
        json!({"thought": "write it", "actions": [
            {"tool": "write_file", "path": "../escape.txt", "content": "nope"},
            {"tool": "write_file", "path": "answer.txt", "content": format!("{who}\n")},
            {"tool": "run", "command": "echo ran > ran.txt"},
        ]})
        .to_string()
    } else {
        let results = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(results.contains("ERROR: path"), "{results}");
        format!(
            "```json\n{}\n```",
            json!({"actions": [{"tool": "done", "summary": who}]})
        )
    }
}

fn serve(stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        if header.trim().is_empty() {
            break;
        }
        if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let messages = body["messages"].as_array().cloned().unwrap_or_default();

    if request.starts_with("GET /api/tags") {
        respond(&stream, "200 OK", r#"{"models":[{"name":"tiny:1b"}]}"#);
    } else if request.starts_with("POST /v1/chat/completions") {
        // Like servers without structured output support.
        if body.get("response_format").is_some() {
            respond(&stream, "400 Bad Request", r#"{"error":"unsupported"}"#);
            return;
        }
        let content = reply_for(&messages, "openai");
        let (a, b) = content.split_at(content.len() / 2);
        let mut sse = String::new();
        for part in [
            json!({"choices": [{"delta": {"reasoning_content": "hmm\n"}}]}),
            json!({"choices": [{"delta": {"content": a}}]}),
            json!({"choices": [{"delta": {"content": b}}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}),
        ] {
            sse.push_str(&format!("data: {part}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        respond(&stream, "200 OK", &sse);
    } else if request.starts_with("POST /api/chat") {
        assert_eq!(body["model"], "tiny:1b");
        let content = reply_for(&messages, "ollama");
        let lines = format!(
            "{}\n{}",
            json!({"message": {"role": "assistant", "content": content}, "done": false}),
            json!({"done": true, "prompt_eval_count": 50, "eval_count": 10}),
        );
        respond(&stream, "200 OK", &lines);
    } else {
        respond(&stream, "404 Not Found", "{}");
    }
}

fn bubblewrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-all", "true"])
        .output()
        .is_ok_and(|o| o.status.success())
}

const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$*" in *"--output-format stream-json"*"--verbose"*) ;; *) echo "bad args: $*" >&2; exit 1;; esac
prompt=$(cat)
printf 'claude\n' > answer.txt
printf '%s' "$prompt" > prompt.txt
echo '{"type":"system","subtype":"init","model":"claude-fake"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"answer.txt"}}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"wrote it","num_turns":2,"total_cost_usd":0.0123,"usage":{"input_tokens":5,"output_tokens":6}}'
"#;

#[test]
fn all_providers_work_inside_their_worktrees() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });

    let arena = Arena::new();
    let claude = arena.scratch.join("claude");
    std::fs::write(&claude, FAKE_CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    arena.write(
        "arena.toml",
        &format!(
            r#"
[agents.claude]
type = "claude"
bin = "{}"
[agents.qwen4]
type = "openai"
base_url = "{url}/v1"
model = "qwen4"
[agents.ollama]
type = "ollama"
base_url = "{url}"
[agents.down]
type = "openai"
base_url = "http://127.0.0.1:1/v1"
model = "none"
"#,
            claude.display()
        ),
    );
    arena.commit_all("initial");

    let task = "--write your name to answer.txt";
    let out = arena.run(&[
        "race",
        &format!("--task={task}"),
        "--agents",
        "claude,qwen4,ollama,down",
        "--no-tui",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let record = arena.record();

    for (name, expected) in [
        ("claude", "claude"),
        ("qwen4", "openai"),
        ("ollama", "ollama"),
    ] {
        let a = agent(&record, name);
        assert_eq!(a["completed"], true, "{name}: {a}\n{}", text(&out));
        let worktree = std::path::Path::new(a["worktree"].as_str().unwrap());
        let answer = std::fs::read_to_string(worktree.join("answer.txt")).unwrap();
        assert_eq!(answer.trim(), expected);
        assert!(!worktree.parent().unwrap().join("escape.txt").exists());
        // The HTTP providers also ran a shell command in the sandbox.
        if name != "claude" && bubblewrap_works() {
            assert!(worktree.join("ran.txt").exists(), "{name}");
        }
    }

    let claude = agent(&record, "claude");
    assert_eq!(claude["stats"]["cost_usd"], 0.0123);
    assert_eq!(claude["stats"]["tool_calls"], 1);
    assert_eq!(claude["summary"], "wrote it");
    let prompt = std::path::Path::new(claude["worktree"].as_str().unwrap()).join("prompt.txt");
    assert_eq!(std::fs::read_to_string(prompt).unwrap(), task);

    let qwen = agent(&record, "qwen4");
    assert_eq!(qwen["stats"]["input_tokens"], 200);
    assert_eq!(qwen["stats"]["turns"], 2);
    assert_eq!(agent(&record, "ollama")["stats"]["output_tokens"], 20);
    assert_eq!(agent(&record, "ollama")["stats"]["model"], "tiny:1b");

    let down = agent(&record, "down");
    assert_eq!(down["phase"], "Failed");
    assert!(
        down["error"].as_str().unwrap().contains("cannot reach"),
        "{down}"
    );

    assert!(arena.run(&["clean"]).status.success());
    arena.assert_no_arena_leftovers();
}
