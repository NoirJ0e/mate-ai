use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use rustyline::{DefaultEditor, error::ReadlineError};
use std::time::Duration;

const MAX_TOOL_OUTPUT: usize = 30_000;

const SYSTEM_PROMPT: &str = "You are Mate, a personal agent running on the user's machine. \
You can read/write files and run shell commands. Use tools when needed and report results concisely.";

#[derive(Clone, Copy)]
enum Provider {
    Anthropic,
    OpenAI, // OpenAI-compatible, Responses API
}

/// `MATE_THINKING_EFFORT` — low | medium | high (optional).
/// OpenAI-compatible providers get `reasoning.effort`; Anthropic gets extended
/// thinking with a budget mapped from the effort level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThinkingEffort {
    Low,
    Medium,
    High,
}

impl ThinkingEffort {
    fn parse(value: Option<&str>) -> Result<Option<Self>> {
        match value {
            None => Ok(None),
            Some("low") => Ok(Some(Self::Low)),
            Some("medium") => Ok(Some(Self::Medium)),
            Some("high") => Ok(Some(Self::High)),
            Some(v) => bail!("unknown MATE_THINKING_EFFORT: {v} (low|medium|high)"),
        }
    }

    fn from_env() -> Result<Option<Self>> {
        Self::parse(std::env::var("MATE_THINKING_EFFORT").ok().as_deref())
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    fn anthropic_budget(&self) -> u64 {
        match self {
            Self::Low => 2048,
            Self::Medium => 4096,
            Self::High => 8192,
        }
    }
}

fn tool_specs() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "bash",
            "Run a shell command via `sh -c`. Returns stdout+stderr; a non-zero exit code is prepended to the output.",
            json!({
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }),
        ),
        (
            "read_file",
            "Read a UTF-8 text file at the given path.",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        ),
        (
            "write_file",
            "Write content to a file (overwrites; creates parent dirs).",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" }, "content": { "type": "string" } },
                "required": ["path", "content"]
            }),
        ),
    ]
}

fn tool_defs(provider: Provider) -> Value {
    let defs = tool_specs()
        .into_iter()
        .map(|(name, desc, schema)| match provider {
            Provider::Anthropic => json!({ "name": name, "description": desc, "input_schema": schema }),
            Provider::OpenAI => json!({ "type": "function", "name": name, "description": desc, "parameters": schema }),
        })
        .collect();
    Value::Array(defs)
}

fn run_tool(name: &str, input: &Value) -> Result<String> {
    match name {
        "bash" => {
            let cmd = input["command"].as_str().context("missing `command`")?;
            let out = std::process::Command::new("sh").arg("-c").arg(cmd).output()?;
            let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            if !out.status.success() {
                s = format!("(exit {})\n{s}", out.status.code().unwrap_or(-1));
            }
            Ok(s)
        }
        "read_file" => {
            let path = input["path"].as_str().context("missing `path`")?;
            Ok(std::fs::read_to_string(path)?)
        }
        "write_file" => {
            let path = input["path"].as_str().context("missing `path`")?;
            let content = input["content"].as_str().context("missing `content`")?;
            if let Some(dir) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, content)?;
            Ok(format!("wrote {} bytes to {path}", content.len()))
        }
        _ => bail!("unknown tool: {name}"),
    }
}

fn exec_tool(name: &str, input: &Value) -> (String, bool) {
    eprintln!("[tool] {name} {input}");
    match run_tool(name, input) {
        Ok(s) => (truncate(s), false),
        Err(e) => (format!("{e:#}"), true),
    }
}

fn truncate(mut s: String) -> String {
    if s.len() > MAX_TOOL_OUTPUT {
        let mut end = MAX_TOOL_OUTPUT;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n[...truncated]");
    }
    s
}

// both providers use input_tokens/output_tokens; cache fields are Anthropic-only (billed separately from input_tokens)
fn usage_tokens(resp: &Value) -> u64 {
    let u = &resp["usage"];
    ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .map(|k| u[k].as_u64().unwrap_or(0))
        .sum()
}

// minimal .env loader; real env vars win. KEY=VALUE lines, `#` comments, optional double quotes
fn load_dotenv() {
    let Ok(s) = std::fs::read_to_string(".env") else { return };
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            if std::env::var(k).is_err() {
                // safe here: called before any threads are spawned
                unsafe { std::env::set_var(k, v) };
            }
        }
    }
}

struct Backend {
    provider: Provider,
    http: reqwest::Client,
    key: String,
    model: String,
    url: String,
    thinking: Option<ThinkingEffort>,
}

impl Backend {
    fn from_env() -> Result<Self> {
        let provider = match std::env::var("MATE_PROVIDER").as_deref() {
            Ok("openai") => Provider::OpenAI,
            Ok("anthropic") | Err(_) => Provider::Anthropic,
            Ok(p) => bail!("unknown MATE_PROVIDER: {p} (anthropic|openai)"),
        };
        let base = |default: &str| {
            std::env::var("MATE_BASE_URL")
                .unwrap_or_else(|_| default.into())
                .trim_end_matches('/')
                .to_string()
        };
        let (key_var, url, default_model) = match provider {
            Provider::Anthropic => (
                "ANTHROPIC_API_KEY",
                format!("{}/messages", base("https://api.anthropic.com/v1")),
                "claude-sonnet-5",
            ),
            Provider::OpenAI => (
                "OPENAI_API_KEY",
                format!("{}/responses", base("https://api.openai.com/v1")),
                "gpt-5.1",
            ),
        };
        Ok(Self {
            provider,
            http: reqwest::Client::new(),
            key: std::env::var(key_var).with_context(|| format!("set {key_var}"))?,
            model: std::env::var("MATE_MODEL").unwrap_or_else(|_| default_model.into()),
            url,
            thinking: ThinkingEffort::from_env()?,
        })
    }

    fn request_body(&self, history: &[Value]) -> Value {
        let mut body = match self.provider {
            Provider::Anthropic => json!({
                "model": self.model,
                "max_tokens": 8192,
                "system": SYSTEM_PROMPT,
                "tools": tool_defs(self.provider),
                "messages": history,
            }),
            Provider::OpenAI => json!({
                "model": self.model,
                "max_output_tokens": 8192,
                "instructions": SYSTEM_PROMPT,
                "tools": tool_defs(self.provider),
                "input": history,
            }),
        };
        if let Some(t) = self.thinking {
            match self.provider {
                Provider::Anthropic => {
                    // extended thinking requires max_tokens > budget_tokens
                    body["max_tokens"] = json!(16384);
                    body["thinking"] = json!({
                        "type": "enabled",
                        "budget_tokens": t.anthropic_budget(),
                    });
                }
                Provider::OpenAI => {
                    body["reasoning"] = json!({ "effort": t.as_str() });
                }
            }
        }
        body
    }

    async fn call(&self, history: &[Value]) -> Result<Value> {
        let body = self.request_body(history);
        let mut delay = Duration::from_secs(1);
        for attempt in 0..4 {
            let req = self.http.post(&self.url).json(&body);
            let req = match self.provider {
                Provider::Anthropic => req
                    .header("x-api-key", &self.key)
                    .header("anthropic-version", "2023-06-01"),
                Provider::OpenAI => req.bearer_auth(&self.key),
            };
            match req.send().await {
                Ok(r) if r.status().is_success() => return Ok(r.json().await?),
                Ok(r) if attempt < 3 && (r.status() == 429 || r.status().is_server_error()) => {
                    eprintln!("[retry] HTTP {}, waiting {delay:?}", r.status());
                }
                Ok(r) => {
                    let status = r.status();
                    bail!("API error {status}: {}", r.text().await.unwrap_or_default())
                }
                Err(e) if attempt < 3 => eprintln!("[retry] {e}, waiting {delay:?}"),
                Err(e) => return Err(e.into()),
            }
            tokio::time::sleep(delay).await;
            delay *= 2;
        }
        unreachable!()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    load_dotenv();
    let backend = Backend::from_env()?;
    const HISTORY: &str = ".mate_history";

    // rustyline: raw-mode line editor. Each keystroke fully redraws the line
    // from the in-memory buffer, so deleting CJK/wide chars leaves no terminal
    // artifacts (the old canonical-mode line was erased by the tty, which
    // botches multi-byte chars under tmux).
    let mut rl = DefaultEditor::new()?;
    let _ = rl.load_history(HISTORY); // best-effort; first run has no file yet

    println!("mate v0.1 — {} (ctrl-d to quit)", backend.model);
    let result = run_session(&backend, &mut rl).await;
    let _ = rl.save_history(HISTORY); // best-effort; never fails a session
    result
}

async fn run_session(backend: &Backend, rl: &mut DefaultEditor) -> Result<()> {
    // history is stored in the active provider's native format — no cross-provider switching mid-session
    let mut messages: Vec<Value> = Vec::new();
    let mut session_tokens: u64 = 0;
    loop {
        let line = match rl.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Eof) => break,            // ctrl-d: quit
            Err(ReadlineError::Interrupted) => continue, // ctrl-c: drop current line, re-prompt
            Err(e) => return Err(e.into()),
        };
        if line.trim().is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(line.as_str());
        messages.push(json!({ "role": "user", "content": line }));

        // ReAct loop: keep calling until the model stops asking for tools
        let mut turn_tokens: u64 = 0;
        loop {
            let resp = backend.call(&messages).await?;
            turn_tokens += usage_tokens(&resp);
            let mut tool_results: Vec<Value> = Vec::new();

            match backend.provider {
                Provider::Anthropic => {
                    let content = resp["content"].clone();
                    messages.push(json!({ "role": "assistant", "content": content }));
                    for block in content.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        match block["type"].as_str() {
                            Some("text") => println!("{}", block["text"].as_str().unwrap_or("")),
                            Some("tool_use") => {
                                let (out, is_error) =
                                    exec_tool(block["name"].as_str().unwrap_or(""), &block["input"]);
                                tool_results.push(json!({
                                    "type": "tool_result",
                                    "tool_use_id": block["id"],
                                    "content": out,
                                    "is_error": is_error,
                                }));
                            }
                            _ => {}
                        }
                    }
                    if tool_results.is_empty() {
                        break;
                    }
                    messages.push(json!({ "role": "user", "content": tool_results }));
                }
                Provider::OpenAI => {
                    // output items (message / function_call / reasoning) are echoed back into input verbatim
                    for item in resp["output"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        messages.push(item.clone());
                        match item["type"].as_str() {
                            Some("message") => {
                                for c in item["content"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                                    if c["type"] == "output_text" {
                                        println!("{}", c["text"].as_str().unwrap_or(""));
                                    }
                                }
                            }
                            Some("function_call") => {
                                let input: Value =
                                    serde_json::from_str(item["arguments"].as_str().unwrap_or("{}"))
                                        .unwrap_or_else(|_| json!({}));
                                let (out, is_error) =
                                    exec_tool(item["name"].as_str().unwrap_or(""), &input);
                                tool_results.push(json!({
                                    "type": "function_call_output",
                                    "call_id": item["call_id"],
                                    "output": if is_error { format!("ERROR: {out}") } else { out },
                                }));
                            }
                            _ => {}
                        }
                    }
                    if tool_results.is_empty() {
                        break;
                    }
                    // function_call_output are top-level input items, not wrapped in a message
                    messages.append(&mut tool_results);
                }
            }
        }
        session_tokens += turn_tokens;
        eprintln!("[tokens] turn +{turn_tokens} | session {session_tokens}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_backend(provider: Provider, thinking: Option<ThinkingEffort>) -> Backend {
        Backend {
            provider,
            http: reqwest::Client::new(),
            key: "k".into(),
            model: "m".into(),
            url: "u".into(),
            thinking,
        }
    }

    #[test]
    fn tools_work() {
        let out = run_tool("bash", &json!({"command": "echo hi"})).unwrap();
        assert_eq!(out.trim(), "hi");
        let out = run_tool("bash", &json!({"command": "exit 3"})).unwrap();
        assert!(out.starts_with("(exit 3)"));
        assert!(run_tool("nope", &json!({})).is_err());
        assert!(truncate("x".repeat(MAX_TOOL_OUTPUT + 1)).ends_with("[...truncated]"));
    }

    #[test]
    fn tool_def_shapes() {
        let a = tool_defs(Provider::Anthropic);
        assert!(a[0]["input_schema"].is_object() && a[0]["type"].is_null());
        let o = tool_defs(Provider::OpenAI);
        assert_eq!(o[0]["type"], "function");
        assert!(o[0]["parameters"].is_object());
    }

    #[test]
    fn thinking_effort_request_body() {
        // OpenAI: reasoning.effort
        let b = test_backend(Provider::OpenAI, Some(ThinkingEffort::High));
        let body = b.request_body(&[]);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert!(body.get("thinking").is_none());
        assert!(body["input"].is_array());

        // Anthropic: thinking budget, max_tokens bumped above budget
        let b = test_backend(Provider::Anthropic, Some(ThinkingEffort::Low));
        let body = b.request_body(&[]);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
        assert!(body["max_tokens"].as_u64().unwrap() > 2048);
        assert!(body.get("reasoning").is_none());

        // no effort configured: no reasoning/thinking keys at all
        for provider in [Provider::OpenAI, Provider::Anthropic] {
            let b = test_backend(provider, None);
            let body = b.request_body(&[]);
            assert!(body.get("reasoning").is_none());
            assert!(body.get("thinking").is_none());
        }
    }

    #[test]
    fn thinking_effort_parsing() {
        assert_eq!(ThinkingEffort::parse(None).unwrap(), None);
        assert_eq!(ThinkingEffort::parse(Some("low")).unwrap(), Some(ThinkingEffort::Low));
        assert_eq!(ThinkingEffort::parse(Some("medium")).unwrap(), Some(ThinkingEffort::Medium));
        assert_eq!(ThinkingEffort::parse(Some("high")).unwrap(), Some(ThinkingEffort::High));
        assert!(ThinkingEffort::parse(Some("ultra")).is_err());
    }
}
