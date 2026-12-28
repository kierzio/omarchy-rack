//! `arena.toml` parsing and agent definitions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "arena.toml";
pub const DEFAULT_OPENAI_URL: &str = "http://127.0.0.1:8088/v1";
pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub default_agents: Vec<String>,
    pub verify: Option<String>,
    pub agent_timeout_secs: Option<u64>,
    pub verify_timeout_secs: Option<u64>,
    pub worktree_root: Option<PathBuf>,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AgentKind {
    Claude {
        #[serde(default = "default_claude_model")]
        model: String,
        #[serde(default = "default_claude_bin")]
        bin: String,
        #[serde(default)]
        extra_args: Vec<String>,
    },
    Openai {
        #[serde(default = "default_openai_url")]
        base_url: String,
        model: String,
        /// Name of the environment variable holding the API key, if any.
        api_key_env: Option<String>,
        #[serde(flatten)]
        tool_loop: ToolLoopOptions,
    },
    Ollama {
        #[serde(default = "default_ollama_url")]
        base_url: String,
        /// Empty means "first model reported by the server".
        #[serde(default)]
        model: String,
        #[serde(flatten)]
        tool_loop: ToolLoopOptions,
    },
    Command {
        command: CommandTemplate,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ToolLoopOptions {
    pub max_turns: u32,
    pub temperature: f32,
    /// Offer the model a shell tool.
    pub allow_commands: bool,
    /// Run that shell tool without bubblewrap when no sandbox is available.
    pub allow_unsandboxed: bool,
}

impl Default for ToolLoopOptions {
    fn default() -> Self {
        Self {
            max_turns: 30,
            temperature: 0.2,
            allow_commands: true,
            allow_unsandboxed: false,
        }
    }
}

/// Either a shell string or an argv list; both support `{prompt}` and `{workdir}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum CommandTemplate {
    Shell(String),
    Argv(Vec<String>),
}

fn default_claude_model() -> String {
    "sonnet".into()
}
fn default_claude_bin() -> String {
    "claude".into()
}
fn default_openai_url() -> String {
    DEFAULT_OPENAI_URL.into()
}
fn default_ollama_url() -> String {
    DEFAULT_OLLAMA_URL.into()
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSpec {
    /// Unique within a run; safe for use in branch names and paths.
    pub name: String,
    pub kind: AgentKind,
}

impl AgentKind {
    pub fn label(&self) -> String {
        match self {
            Self::Claude { model, .. } => format!("claude:{model}"),
            Self::Openai { model, .. } => format!("openai:{model}"),
            Self::Ollama { model, .. } if model.is_empty() => "ollama".into(),
            Self::Ollama { model, .. } => format!("ollama:{model}"),
            Self::Command { .. } => "command".into(),
        }
    }
}

fn openai_builtin(model: &str) -> AgentKind {
    AgentKind::Openai {
        base_url: default_openai_url(),
        model: model.into(),
        api_key_env: None,
        tool_loop: ToolLoopOptions::default(),
    }
}

fn claude_builtin(model: &str) -> AgentKind {
    AgentKind::Claude {
        model: model.into(),
        bin: default_claude_bin(),
        extra_args: Vec::new(),
    }
}

fn ollama_builtin(model: &str) -> AgentKind {
    AgentKind::Ollama {
        base_url: default_ollama_url(),
        model: model.into(),
        tool_loop: ToolLoopOptions::default(),
    }
}

impl Config {
    /// Load `explicit`, or `<repo>/arena.toml` when present, or defaults.
    pub fn load(explicit: Option<&Path>, repo: &Path) -> Result<Self> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => {
                let p = repo.join(CONFIG_FILE);
                if !p.exists() {
                    return Ok(Self::default());
                }
                p
            }
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Resolve one `--agents` token: a config entry, a built-in, or
    /// `claude:<model>` / `ollama:<model>` / `openai:<model>`.
    pub fn resolve(&self, token: &str) -> Result<AgentKind> {
        if let Some(kind) = self.agents.get(token) {
            return Ok(kind.clone());
        }
        if let Some((provider, model)) = token.split_once(':') {
            match provider {
                "claude" => return Ok(claude_builtin(model)),
                "ollama" => return Ok(ollama_builtin(model)),
                "openai" => return Ok(openai_builtin(model)),
                _ => {}
            }
        }
        Ok(match token {
            "claude" => claude_builtin("sonnet"),
            "qwen4" => openai_builtin("qwen4"),
            "qwen3" => openai_builtin("qwen3"),
            "ollama" => ollama_builtin(""),
            other => bail!(
                "unknown agent `{other}`; built-ins are claude, qwen4, qwen3, ollama \
                 (or claude:<model>, ollama:<model>, openai:<model>), or define \
                 [agents.{other}] in {CONFIG_FILE}"
            ),
        })
    }

    /// Resolve a list of agent tokens into uniquely named specs.
    pub fn resolve_all(&self, tokens: &[String]) -> Result<Vec<AgentSpec>> {
        let mut specs: Vec<AgentSpec> = Vec::new();
        for token in tokens.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
            let kind = self.resolve(token)?;
            let base = slug(token);
            let mut name = base.clone();
            let mut n = 2;
            while specs.iter().any(|s| s.name == name) {
                name = format!("{base}-{n}");
                n += 1;
            }
            specs.push(AgentSpec { name, kind });
        }
        if specs.is_empty() {
            bail!("no agents selected");
        }
        Ok(specs)
    }
}

/// Reduce an arbitrary token to a valid git ref component.
pub fn slug(token: &str) -> String {
    let mut s = String::new();
    for c in token.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
            c.to_ascii_lowercase()
        } else {
            '-'
        };
        // ".." is illegal in ref names.
        if !(c == '.' && s.ends_with('.')) {
            s.push(c);
        }
    }
    let s = s.trim_matches(['.', '-']);
    let s = s.strip_suffix(".lock").unwrap_or(s);
    if s.is_empty() {
        "agent".into()
    } else {
        s.chars().take(48).collect()
    }
}

pub const SAMPLE_CONFIG: &str = r#"# swarm-arena configuration. Place at the root of your repository.
# NOTE: command agents and `verify` execute programs on your machine. Review an
# arena.toml you did not write before racing in that repository.

default_agents = ["claude", "qwen4"]
# verify = "cargo test"
agent_timeout_secs = 900
verify_timeout_secs = 600
# worktree_root = "/var/tmp/swarm-arena"   # default: ~/.cache/swarm-arena

[agents.claude]
type = "claude"
model = "sonnet"
extra_args = []                     # e.g. ["--max-budget-usd", "1.00"]

# Any OpenAI-compatible server (llama.cpp, vLLM, LM Studio, ...).
[agents.qwen4]
type = "openai"
base_url = "http://127.0.0.1:8088/v1"
model = "qwen4"
max_turns = 30
temperature = 0.2
allow_commands = true               # shell tool, sandboxed with bubblewrap
allow_unsandboxed = false           # never set this for a model you distrust
# api_key_env = "OPENAI_API_KEY"

[agents.local]
type = "ollama"
base_url = "http://127.0.0.1:11434"
model = ""                          # empty = first installed model

# Custom CLI agents run inside their own worktree. Placeholders:
# {prompt} and {workdir}. Both are passed safely; no extra quoting is needed.
[agents.codex]
type = "command"
command = "codex exec --full-auto {prompt}"

# The list form runs without a shell.
[agents.my-script]
type = "command"
command = ["./scripts/agent.sh", "{workdir}", "{prompt}"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_config_parses() {
        let cfg: Config = toml::from_str(SAMPLE_CONFIG).unwrap();
        assert_eq!(cfg.agents.len(), 5);
        assert!(matches!(
            cfg.agents["my-script"],
            AgentKind::Command {
                command: CommandTemplate::Argv(_)
            }
        ));
        match &cfg.agents["qwen4"] {
            AgentKind::Openai { tool_loop, .. } => assert_eq!(tool_loop.max_turns, 30),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn names_are_unique_and_ref_safe() {
        let cfg = Config::default();
        let specs = cfg
            .resolve_all(&[
                "claude".into(),
                "claude".into(),
                "ollama:llama3.2:latest".into(),
            ])
            .unwrap();
        let names: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["claude", "claude-2", "ollama-llama3.2-latest"]);
        assert_eq!(slug("../.."), "agent");
        assert!(cfg.resolve("nope").is_err());
    }
}
