//! Asynchronous agent runners: Claude Code, OpenAI-compatible chat servers,
//! Ollama and arbitrary command templates.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{AgentKind, AgentSpec, CommandTemplate, ToolLoopOptions};
use crate::tools::{Action, Shell, ToolBox};
use crate::util::{Cancel, Pipe, run_streaming, sanitize, truncate};

const MAX_HISTORY_CHARS: usize = 160_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Phase {
    #[default]
    Pending,
    Running,
    Verifying,
    Done,
    Failed,
    Cancelled,
}

impl Phase {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "GRID",
            Self::Running => "RACING",
            Self::Verifying => "SCRUTINEERING",
            Self::Done => "FINISHED",
            Self::Failed => "DNF",
            Self::Cancelled => "RETIRED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Info,
    Text,
    Think,
    Tool,
    Output,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct AgentStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub turns: u64,
    pub tool_calls: u64,
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Event {
    Phase {
        agent: usize,
        phase: Phase,
    },
    Log {
        agent: usize,
        kind: LogKind,
        line: String,
    },
    Stats {
        agent: usize,
        stats: AgentStats,
    },
    Finished {
        agent: usize,
        record: Box<crate::race::AgentRecord>,
    },
}

/// Where one agent reports progress: the UI channel and its log file.
#[derive(Clone)]
pub struct Sink {
    agent: usize,
    tx: Option<UnboundedSender<Event>>,
    file: Arc<Mutex<Option<std::fs::File>>>,
    stats: Arc<Mutex<AgentStats>>,
}

impl Sink {
    pub fn new(agent: usize, tx: Option<UnboundedSender<Event>>, log: Option<&Path>) -> Self {
        Self {
            agent,
            tx,
            file: Arc::new(Mutex::new(log.and_then(|p| std::fs::File::create(p).ok()))),
            stats: Arc::default(),
        }
    }

    pub fn send(&self, event: Event) {
        if let Some(tx) = &self.tx {
            // The UI going away must not stop the race.
            let _ = tx.send(event);
        }
    }

    pub fn phase(&self, phase: Phase) {
        self.send(Event::Phase {
            agent: self.agent,
            phase,
        });
    }

    pub fn log(&self, kind: LogKind, text: &str) {
        for raw in text.lines() {
            let line = sanitize(raw);
            if line.trim().is_empty() {
                continue;
            }
            if let Some(file) = self
                .file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                let _ = writeln!(file, "{line}");
            }
            self.send(Event::Log {
                agent: self.agent,
                kind,
                line: truncate(&line, 2000),
            });
        }
    }

    pub fn update_stats(&self, f: impl FnOnce(&mut AgentStats)) {
        let stats = {
            let mut guard = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
            f(&mut guard);
            guard.clone()
        };
        self.send(Event::Stats {
            agent: self.agent,
            stats,
        });
    }

    pub fn stats(&self) -> AgentStats {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn finished(&self, record: crate::race::AgentRecord) {
        self.send(Event::Finished {
            agent: self.agent,
            record: Box::new(record),
        });
    }
}

/// Turns a token stream into whole log lines.
struct LineBuffer {
    kind: LogKind,
    buf: String,
}

impl LineBuffer {
    fn new(kind: LogKind) -> Self {
        Self {
            kind,
            buf: String::new(),
        }
    }

    fn push(&mut self, delta: &str, sink: &Sink) {
        self.buf.push_str(delta);
        while let Some(i) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=i).collect();
            sink.log(self.kind, &line);
        }
        if self.buf.len() > 160 {
            self.flush(sink);
        }
    }

    fn flush(&mut self, sink: &Sink) {
        if !self.buf.is_empty() {
            sink.log(self.kind, &std::mem::take(&mut self.buf));
        }
    }
}

pub struct AgentJob {
    pub spec: AgentSpec,
    pub prompt: String,
    pub workdir: PathBuf,
    pub git_dir: PathBuf,
    pub timeout: Duration,
    pub cancel: Cancel,
    pub sink: Sink,
}

#[derive(Debug, Default)]
pub struct AgentOutcome {
    /// The agent reported that it completed its work.
    pub completed: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    pub summary: Option<String>,
}

/// Run one agent to completion, timeout or cancellation. Never fails: every
/// problem is reported in the outcome.
pub async fn run_agent(job: AgentJob) -> AgentOutcome {
    let result = match &job.spec.kind {
        AgentKind::Claude {
            model,
            bin,
            extra_args,
        } => run_claude(&job, bin, model, extra_args).await,
        AgentKind::Command { command } => run_command(&job, command).await,
        AgentKind::Openai {
            base_url,
            model,
            api_key_env,
            tool_loop,
        } => {
            let key = api_key_env.as_ref().and_then(|v| std::env::var(v).ok());
            let backend = Backend::openai(base_url, model, key, tool_loop.temperature);
            run_chat(&job, backend, tool_loop).await
        }
        AgentKind::Ollama {
            base_url,
            model,
            tool_loop,
        } => match Backend::ollama(base_url, model, tool_loop.temperature).await {
            Ok(backend) => run_chat(&job, backend, tool_loop).await,
            Err(e) => Err(e),
        },
    };
    let cancelled = job.cancel.is_cancelled();
    match result {
        Ok(summary) => AgentOutcome {
            completed: !cancelled,
            cancelled,
            error: None,
            summary,
        },
        Err(err) => {
            let error = format!("{err:#}");
            job.sink.log(LogKind::Error, &error);
            AgentOutcome {
                completed: false,
                cancelled,
                error: Some(error),
                summary: None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Claude Code

/// Incremental parser for `claude --output-format stream-json`.
pub struct ClaudeStream {
    text: LineBuffer,
    saw_deltas: bool,
    pub result: Option<std::result::Result<String, String>>,
}

impl Default for ClaudeStream {
    fn default() -> Self {
        Self {
            text: LineBuffer::new(LogKind::Text),
            saw_deltas: false,
            result: None,
        }
    }
}

fn tool_summary(name: &str, input: &Value) -> String {
    let detail = ["file_path", "command", "pattern", "path", "description"]
        .iter()
        .find_map(|k| input[k].as_str())
        .unwrap_or_default();
    truncate(&format!("▶ {name} {}", detail.replace('\n', " ")), 200)
}

impl ClaudeStream {
    pub fn feed(&mut self, line: &str, sink: &Sink) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            sink.log(LogKind::Output, line);
            return;
        };
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => {
                if let Some(model) = v["model"].as_str() {
                    sink.log(LogKind::Info, &format!("session started on {model}"));
                    sink.update_stats(|s| s.model = Some(model.to_string()));
                }
            }
            Some("stream_event") => {
                let delta = &v["event"]["delta"];
                if delta["type"] == "text_delta"
                    && let Some(t) = delta["text"].as_str()
                {
                    self.saw_deltas = true;
                    self.text.push(t, sink);
                }
                if v["event"]["type"] == "content_block_stop" {
                    self.text.flush(sink);
                }
            }
            Some("assistant") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") if !self.saw_deltas => {
                            sink.log(LogKind::Text, block["text"].as_str().unwrap_or_default());
                        }
                        Some("tool_use") => {
                            self.text.flush(sink);
                            let name = block["name"].as_str().unwrap_or("tool");
                            sink.log(LogKind::Tool, &tool_summary(name, &block["input"]));
                            sink.update_stats(|s| s.tool_calls += 1);
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" && block["is_error"] == true {
                        let text = block["content"].as_str().unwrap_or("tool failed");
                        sink.log(LogKind::Error, &truncate(text, 300));
                    }
                }
            }
            Some("result") => {
                self.text.flush(sink);
                let usage = &v["usage"];
                let n = |k: &str| usage[k].as_u64().unwrap_or(0);
                sink.update_stats(|s| {
                    s.input_tokens = n("input_tokens")
                        + n("cache_creation_input_tokens")
                        + n("cache_read_input_tokens");
                    s.output_tokens = n("output_tokens");
                    s.cost_usd = v["total_cost_usd"].as_f64();
                    s.turns = v["num_turns"].as_u64().unwrap_or(0);
                });
                let text = v["result"].as_str().unwrap_or_default().to_string();
                let subtype = v["subtype"].as_str().unwrap_or("success");
                self.result = Some(if v["is_error"] == true || subtype != "success" {
                    Err(format!(
                        "claude reported {subtype}: {}",
                        truncate(&text, 400)
                    ))
                } else {
                    Ok(text)
                });
            }
            _ => {}
        }
    }
}

async fn run_claude(
    job: &AgentJob,
    bin: &str,
    model: &str,
    extra: &[String],
) -> Result<Option<String>> {
    let mut cmd = Command::new(bin);
    // stream-json requires --verbose in print mode. The prompt goes on stdin so
    // that a task beginning with `-` is never read as a flag.
    cmd.args([
        "-p",
        "--model",
        model,
        "--dangerously-skip-permissions",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
    ])
    .args(extra)
    .current_dir(&job.workdir);

    let mut stream = ClaudeStream::default();
    let mut last_stderr = String::new();
    let outcome = run_streaming(
        cmd,
        Some(job.prompt.clone()),
        job.timeout,
        job.cancel.clone(),
        |pipe, line| match pipe {
            Pipe::Stdout => stream.feed(line, &job.sink),
            Pipe::Stderr => {
                last_stderr = line.to_string();
                job.sink.log(LogKind::Error, line);
            }
        },
    )
    .await?;
    stream.text.flush(&job.sink);
    match stream.result {
        Some(Ok(text)) if outcome.success() => Ok(Some(text)),
        Some(Err(e)) => Err(anyhow!(e)),
        _ => Err(anyhow!(
            "claude did not finish ({}) {last_stderr}",
            outcome.describe()
        )),
    }
}

// ---------------------------------------------------------------------------
// Command templates

/// Replace `{prompt}` / `{workdir}` in a shell string with quoted references to
/// environment variables, so their contents are never parsed as shell syntax.
pub fn shell_template(template: &str) -> String {
    let mut out = String::new();
    let (mut single, mut double, mut escaped) = (false, false, false);
    let mut rest = template;
    'outer: while !rest.is_empty() {
        for (placeholder, var) in [("{prompt}", "ARENA_PROMPT"), ("{workdir}", "ARENA_WORKDIR")] {
            // `${prompt}` is the user's own shell variable, not a placeholder.
            if !out.ends_with('$')
                && let Some(tail) = rest.strip_prefix(placeholder)
            {
                if single {
                    out.push_str(&format!("'\"${{{var}}}\"'"));
                } else if double {
                    out.push_str(&format!("${{{var}}}"));
                } else {
                    out.push_str(&format!("\"${{{var}}}\""));
                }
                escaped = false;
                rest = tail;
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        rest = &rest[c.len_utf8()..];
        out.push(c);
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !single => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            _ => {}
        }
    }
    out
}

async fn run_command(job: &AgentJob, template: &CommandTemplate) -> Result<Option<String>> {
    let workdir = job.workdir.to_string_lossy().into_owned();
    let mut cmd = match template {
        CommandTemplate::Shell(text) => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(shell_template(text));
            c
        }
        CommandTemplate::Argv(argv) => {
            let mut parts = argv.iter().map(|a| {
                // Substitute in one pass so a prompt containing "{workdir}"
                // stays literal.
                a.split("{prompt}")
                    .map(|p| p.replace("{workdir}", &workdir))
                    .collect::<Vec<_>>()
                    .join(&job.prompt)
            });
            let program = parts.next().context("command list is empty")?;
            let mut c = Command::new(program);
            c.args(parts);
            c
        }
    };
    cmd.current_dir(&job.workdir)
        .env("ARENA_PROMPT", &job.prompt)
        .env("ARENA_WORKDIR", &workdir)
        .env("ARENA_AGENT", &job.spec.name);

    let outcome = run_streaming(cmd, None, job.timeout, job.cancel.clone(), |_, line| {
        job.sink.log(LogKind::Output, line)
    })
    .await?;
    if !outcome.success() {
        bail!("command failed: {}", outcome.describe());
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// HTTP chat models with a JSON tool loop

enum Api {
    OpenAi { key: Option<String> },
    Ollama,
}

struct Backend {
    api: Api,
    client: reqwest::Client,
    base: String,
    model: String,
    temperature: f32,
    /// Cleared if the server rejects structured output requests.
    json_mode: bool,
}

#[derive(Default)]
struct Reply {
    content: String,
    input_tokens: u64,
    output_tokens: u64,
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
}

impl Backend {
    fn openai(base: &str, model: &str, key: Option<String>, temperature: f32) -> Self {
        Self {
            api: Api::OpenAi { key },
            client: http_client(),
            base: base.trim_end_matches('/').to_string(),
            model: model.to_string(),
            temperature,
            json_mode: true,
        }
    }

    async fn ollama(base: &str, model: &str, temperature: f32) -> Result<Self> {
        let client = http_client();
        let base = base.trim_end_matches('/').to_string();
        let model = if model.is_empty() {
            let tags: Value = client
                .get(format!("{base}/api/tags"))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .with_context(|| format!("cannot reach Ollama at {base}"))?
                .error_for_status()?
                .json()
                .await?;
            tags["models"][0]["name"]
                .as_str()
                .context("Ollama has no models installed; run `ollama pull <model>`")?
                .to_string()
        } else {
            model.to_string()
        };
        Ok(Self {
            api: Api::Ollama,
            client,
            base,
            model,
            temperature,
            json_mode: true,
        })
    }

    fn request(&self, messages: &[Value]) -> reqwest::RequestBuilder {
        match &self.api {
            Api::OpenAi { key } => {
                let mut body = json!({
                    "model": self.model,
                    "messages": messages,
                    "temperature": self.temperature,
                    "stream": true,
                    "stream_options": {"include_usage": true},
                });
                if self.json_mode {
                    body["response_format"] = json!({"type": "json_object"});
                }
                let req = self
                    .client
                    .post(format!("{}/chat/completions", self.base))
                    .json(&body);
                match key {
                    Some(k) => req.bearer_auth(k),
                    None => req,
                }
            }
            Api::Ollama => {
                let mut body = json!({
                    "model": self.model,
                    "messages": messages,
                    "stream": true,
                    "options": {"temperature": self.temperature},
                });
                if self.json_mode {
                    body["format"] = json!("json");
                }
                self.client
                    .post(format!("{}/api/chat", self.base))
                    .json(&body)
            }
        }
    }

    async fn chat(&mut self, messages: &[Value], sink: &Sink) -> Result<Reply> {
        let mut response = self
            .request(messages)
            .send()
            .await
            .with_context(|| format!("cannot reach model server at {}", self.base))?;
        if response.status() == reqwest::StatusCode::BAD_REQUEST && self.json_mode {
            self.json_mode = false;
            response = self.request(messages).send().await?;
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("model server returned {status}: {}", truncate(&body, 400));
        }

        let mut reply = Reply::default();
        let mut text = LineBuffer::new(LogKind::Text);
        let mut think = LineBuffer::new(LogKind::Think);
        let mut pending = Vec::new();
        loop {
            let chunk = response.chunk().await.context("reading model stream")?;
            let done = chunk.is_none();
            pending.extend_from_slice(chunk.as_deref().unwrap_or_default());
            // Consume complete lines; at end of stream consume the remainder.
            while let Some(end) = pending
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| i + 1)
                .or_else(|| (done && !pending.is_empty()).then_some(pending.len()))
            {
                let line: Vec<u8> = pending.drain(..end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                let payload = line.strip_prefix("data:").map_or(line, str::trim);
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    consume_chunk(&v, &mut reply, &mut text, &mut think, sink)?;
                }
            }
            if done {
                break;
            }
        }
        think.flush(sink);
        text.flush(sink);
        if reply.content.is_empty() {
            bail!("model returned an empty reply");
        }
        Ok(reply)
    }
}

/// Accepts OpenAI stream deltas, OpenAI whole responses and Ollama chunks.
fn consume_chunk(
    v: &Value,
    reply: &mut Reply,
    text: &mut LineBuffer,
    think: &mut LineBuffer,
    sink: &Sink,
) -> Result<()> {
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        bail!("model server error: {}", truncate(&err.to_string(), 400));
    }
    let choice = &v["choices"][0];
    for message in [&choice["delta"], &choice["message"], &v["message"]] {
        for key in ["reasoning_content", "thinking", "reasoning"] {
            if let Some(t) = message[key].as_str() {
                think.push(t, sink);
            }
        }
        if let Some(t) = message["content"].as_str() {
            reply.content.push_str(t);
            text.push(t, sink);
        }
    }
    let usage = &v["usage"];
    if usage.is_object() {
        reply.input_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        reply.output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
    }
    if let Some(n) = v["prompt_eval_count"].as_u64() {
        reply.input_tokens = n;
    }
    if let Some(n) = v["eval_count"].as_u64() {
        reply.output_tokens = n;
    }
    Ok(())
}

/// Find the first balanced JSON object in model output, ignoring reasoning
/// blocks and markdown fences.
pub fn extract_json(text: &str) -> Option<Value> {
    let text = text.rsplit_once("</think>").map_or(text, |(_, tail)| tail);
    for (start, _) in text.match_indices('{') {
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        if let Some(Ok(v)) = stream.next()
            && (v.get("actions").is_some() || v.get("tool").is_some())
        {
            return Some(v);
        }
    }
    None
}

/// Parse a reply into actions; also accepts a bare action or `args` nesting.
pub fn parse_actions(text: &str) -> Result<Vec<Action>> {
    let value = extract_json(text).context("no JSON object with `actions` found")?;
    let list = match value.get("actions") {
        Some(Value::Array(a)) => a.clone(),
        Some(_) => bail!("`actions` must be an array"),
        None => vec![value],
    };
    if list.is_empty() {
        bail!("`actions` is empty; use the `done` tool when finished");
    }
    list.into_iter()
        .map(|mut item| {
            if let Some(Value::Object(args)) = item.get("args").cloned()
                && let Some(obj) = item.as_object_mut()
            {
                obj.extend(args);
            }
            serde_json::from_value::<Action>(item).context("invalid action")
        })
        .collect()
}

fn system_prompt(shell: &Shell) -> String {
    let run = match shell {
        Shell::Disabled(_) => "",
        _ => {
            "\n  {\"tool\":\"run\",\"command\":\"...\"}   shell command in the project root, no network"
        }
    };
    format!(
        "You are an autonomous software engineer working inside one project directory.\n\
         Reply with exactly one JSON object and nothing else:\n\
         {{\"thought\":\"brief plan\",\"actions\":[ ... ]}}\n\
         Available actions (paths are relative to the project root):\n  \
         {{\"tool\":\"list_files\",\"path\":\"\"}}\n  \
         {{\"tool\":\"read_file\",\"path\":\"...\",\"offset\":0}}\n  \
         {{\"tool\":\"write_file\",\"path\":\"...\",\"content\":\"full file\"}}\n  \
         {{\"tool\":\"edit_file\",\"path\":\"...\",\"old\":\"unique text\",\"new\":\"replacement\"}}\n  \
         {{\"tool\":\"delete_file\",\"path\":\"...\"}}{run}\n  \
         {{\"tool\":\"done\",\"summary\":\"what you changed\"}}\n\
         Actions run in order and you receive their results. Read files before editing \
         them. Finish with `done` once the task is complete."
    )
}

/// Drop the bodies of old tool results once the transcript grows too large.
fn compact(messages: &mut [Value]) {
    let size = |m: &Value| m["content"].as_str().map_or(0, str::len);
    let mut total: usize = messages.iter().map(size).sum();
    let keep_from = messages.len().saturating_sub(4);
    // 0 is the system prompt and 1 the task.
    for message in messages.iter_mut().take(keep_from).skip(2) {
        if total <= MAX_HISTORY_CHARS {
            break;
        }
        if message["role"] == "user" {
            total -= size(message);
            message["content"] = json!("(older tool results elided; re-read files if needed)");
        }
    }
}

async fn run_chat(
    job: &AgentJob,
    backend: Backend,
    options: &ToolLoopOptions,
) -> Result<Option<String>> {
    let mut cancel = job.cancel.clone();
    let looped = tokio::time::timeout(job.timeout, chat_loop(job, backend, options));
    tokio::select! {
        result = looped => result.context("agent timed out")?,
        () = cancel.cancelled() => Err(anyhow!("cancelled")),
    }
}

async fn chat_loop(
    job: &AgentJob,
    mut backend: Backend,
    options: &ToolLoopOptions,
) -> Result<Option<String>> {
    let toolbox = ToolBox::new(
        &job.workdir,
        &job.git_dir,
        options.allow_commands,
        options.allow_unsandboxed,
    )
    .await?;
    if let Shell::Disabled(why) = toolbox.shell() {
        job.sink.log(LogKind::Info, why);
    }
    job.sink
        .log(LogKind::Info, &format!("model {}", backend.model));
    let model = backend.model.clone();
    job.sink.update_stats(|s| s.model = Some(model));

    let listing = toolbox.listing("")?;
    let mut messages = vec![
        json!({"role": "system", "content": system_prompt(toolbox.shell())}),
        json!({"role": "user", "content": format!(
            "Task:\n{}\n\nProject files:\n{listing}", job.prompt)}),
    ];
    let mut bad_replies = 0;
    for _ in 0..options.max_turns {
        compact(&mut messages);
        let reply = backend.chat(&messages, &job.sink).await?;
        job.sink.update_stats(|s| {
            s.turns += 1;
            s.input_tokens += reply.input_tokens;
            s.output_tokens += reply.output_tokens;
        });
        messages.push(json!({"role": "assistant", "content": reply.content}));

        let actions = match parse_actions(&reply.content) {
            Ok(a) => a,
            Err(e) => {
                bad_replies += 1;
                if bad_replies >= 3 {
                    bail!("model failed to follow the tool protocol: {e:#}");
                }
                messages.push(json!({"role": "user", "content": format!(
                    "Invalid reply ({e:#}). Send one JSON object as instructed.")}));
                continue;
            }
        };
        bad_replies = 0;

        let mut results = String::new();
        for action in &actions {
            if let Action::Done { summary } = action {
                job.sink.log(LogKind::Info, &format!("done: {summary}"));
                return Ok(Some(summary.clone()));
            }
            let description = truncate(&action.describe().replace('\n', " "), 200);
            job.sink.log(LogKind::Tool, &format!("▶ {description}"));
            job.sink.update_stats(|s| s.tool_calls += 1);
            let result = toolbox.execute(action, &job.cancel).await;
            if result.starts_with("ERROR") {
                job.sink.log(LogKind::Error, &truncate(&result, 300));
            }
            results.push_str(&format!("### {description}\n{result}\n"));
        }
        messages.push(json!({"role": "user", "content": results}));
    }
    bail!("turn limit of {} reached", options.max_turns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_stream_collects_stats_and_result() {
        let sink = Sink::new(0, None, None);
        let mut stream = ClaudeStream::default();
        for line in [
            r#"{"type":"system","subtype":"init","model":"claude-sonnet"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"a"}}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","num_turns":3,"total_cost_usd":0.5,"usage":{"input_tokens":1,"cache_read_input_tokens":9,"output_tokens":7}}"#,
            "not json",
        ] {
            stream.feed(line, &sink);
        }
        let stats = sink.stats();
        assert_eq!((stats.input_tokens, stats.output_tokens), (10, 7));
        assert_eq!((stats.turns, stats.tool_calls), (3, 1));
        assert_eq!(stats.cost_usd, Some(0.5));
        assert_eq!(stream.result, Some(Ok("ok".into())));
    }

    #[test]
    fn claude_stream_reports_errors() {
        let mut stream = ClaudeStream::default();
        stream.feed(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
            &Sink::new(0, None, None),
        );
        assert!(matches!(stream.result, Some(Err(_))));
    }

    #[test]
    fn actions_survive_noisy_replies() {
        let text = "<think>{\"tool\":\"nope\"}</think>\n```json\n{\"actions\":[\
            {\"tool\":\"write_file\",\"path\":\"a\",\"content\":\"}{\"},\
            {\"tool\":\"done\"}]}\n```";
        assert_eq!(parse_actions(text).unwrap().len(), 2);
        let nested = r#"{"tool":"read_file","args":{"path":"x"}}"#;
        assert_eq!(
            parse_actions(nested).unwrap(),
            [Action::ReadFile {
                path: "x".into(),
                offset: 0
            }]
        );
        assert!(parse_actions("hello").is_err());
        assert!(parse_actions(r#"{"actions":[]}"#).is_err());
    }

    #[test]
    fn shell_template_cannot_be_injected() {
        for template in [
            "printf %s {prompt}",
            "printf %s \"{prompt}\"",
            "printf %s '{prompt}'",
        ] {
            let evil = "a  b'\"; echo PWNED; $(echo PWNED) `id`";
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(shell_template(template))
                .env("ARENA_PROMPT", evil)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), evil, "{template}");
        }
        assert_eq!(shell_template("echo ${prompt}"), "echo ${prompt}");
    }
}
