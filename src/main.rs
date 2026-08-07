use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use rustyline::{DefaultEditor, error::ReadlineError};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MAX_TOOL_OUTPUT: usize = 30_000;

const SYSTEM_PROMPT: &str = "You are Mate, a personal agent running on the user's machine. \
You can read/write files and run shell commands. Use tools when needed and report results concisely.";

#[derive(Clone, Copy)]
enum Provider {
    Anthropic,
    OpenAI, // OpenAI-compatible, Responses API
}

impl Provider {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAI => "openai",
        }
    }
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

// ---- session store ----------------------------------------------------------
//
// Layout (extensible; later artifacts — memory, logs, files, … — live in the
// per-session dir too):
//
//   ~/.mate/
//     sessions/
//       current                 # pointer file: uuid of the active session
//       <uuid>/
//         session.json          # metadata: provider/model/timestamps/tokens
//         conversation.json     # messages, provider-native format
//         (future) memory.md, artifacts/, logs/, ...
//
// A session is resumed only if its provider/model match the running backend;
// otherwise a fresh one is created and becomes current.

struct SessionFile {
    uuid: String,
    messages: Vec<Value>,
    session_tokens: u64,
    created_at: u64,
}

struct SessionStore {
    root: PathBuf,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(&tmp, path)?; // atomic-ish; a crash leaves at most a stale tmp
    Ok(())
}

impl SessionStore {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        Self {
            root: PathBuf::from(home).join(".mate"),
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    fn current_pointer(&self) -> PathBuf {
        self.sessions_dir().join("current")
    }
    fn session_dir(&self, uuid: &str) -> PathBuf {
        self.sessions_dir().join(uuid)
    }
    fn meta_path(&self, uuid: &str) -> PathBuf {
        self.session_dir(uuid).join("session.json")
    }
    fn conversation_path(&self, uuid: &str) -> PathBuf {
        self.session_dir(uuid).join("conversation.json")
    }

    fn write_current(&self, uuid: &str) -> Result<()> {
        let p = self.current_pointer();
        std::fs::create_dir_all(p.parent().unwrap_or_else(|| Path::new(".")))?;
        std::fs::write(&p, format!("{uuid}\n"))?;
        Ok(())
    }

    fn save(&self, provider: &str, model: &str, sf: &SessionFile) -> Result<()> {
        let dir = self.session_dir(&sf.uuid);
        std::fs::create_dir_all(&dir)?;
        write_json_atomic(
            &self.meta_path(&sf.uuid),
            &json!({
                "uuid": sf.uuid,
                "provider": provider,
                "model": model,
                "created_at": sf.created_at,
                "updated_at": unix_now(),
                "session_tokens": sf.session_tokens,
            }),
        )?;
        write_json_atomic(&self.conversation_path(&sf.uuid), &json!(sf.messages))?;
        self.write_current(&sf.uuid)?;
        Ok(())
    }

    fn create(&self, provider: &str, model: &str) -> Result<SessionFile> {
        let sf = SessionFile {
            uuid: Uuid::new_v4().to_string(),
            messages: Vec::new(),
            session_tokens: 0,
            created_at: unix_now(),
        };
        self.save(provider, model, &sf)?;
        Ok(sf)
    }

    /// Resume the current session if it exists and matches provider/model.
    fn load(&self, provider: &str, model: &str) -> Result<Option<SessionFile>> {
        let Ok(pointer) = std::fs::read_to_string(self.current_pointer()) else {
            return Ok(None);
        };
        let uuid = pointer.trim().to_string();
        if uuid.is_empty() {
            return Ok(None);
        }
        let Ok(meta_text) = std::fs::read_to_string(self.meta_path(&uuid)) else {
            return Ok(None); // pointer dangling (session dir removed): start fresh
        };
        let meta: Value = serde_json::from_str(&meta_text)?;
        if meta["provider"] != provider || meta["model"] != model {
            return Ok(None); // different provider/model: start fresh
        }
        let messages = match std::fs::read_to_string(self.conversation_path(&uuid)) {
            Ok(t) => serde_json::from_str::<Value>(&t)?
                .as_array()
                .cloned()
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Ok(Some(SessionFile {
            uuid,
            messages,
            session_tokens: meta["session_tokens"].as_u64().unwrap_or(0),
            created_at: meta["created_at"].as_u64().unwrap_or_else(unix_now),
        }))
    }
}

// ---- backend ---------------------------------------------------------------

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

    fn anthropic_body(&self, messages: &[Value]) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": 8192,
            "system": SYSTEM_PROMPT,
            "tools": tool_defs(self.provider),
            "messages": messages,
        });
        if let Some(t) = self.thinking {
            // extended thinking requires max_tokens > budget_tokens
            body["max_tokens"] = json!(16384);
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": t.anthropic_budget(),
            });
        }
        body
    }

    fn openai_body(&self, input: &[Value]) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_output_tokens": 8192,
            "instructions": SYSTEM_PROMPT,
            "tools": tool_defs(self.provider),
            "input": input,
        });
        if let Some(t) = self.thinking {
            body["reasoning"] = json!({ "effort": t.as_str() });
        }
        body
    }

    async fn call_anthropic(&self, messages: &[Value]) -> Result<Value> {
        self.post_json(self.anthropic_body(messages)).await
    }

    async fn call_openai(&self, input: &[Value]) -> Result<Value> {
        self.post_json(self.openai_body(input)).await
    }

    async fn post_json(&self, body: Value) -> Result<Value> {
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

    println!("mate v0.3 — {} (ctrl-d to quit, /help)", backend.model);
    let result = run_session(&backend, &mut rl).await;
    let _ = rl.save_history(HISTORY); // best-effort; never fails a session
    result
}

/// Incremental sending — status:
///
/// We tested `previous_response_id` against this project's provider
/// (deepseek /responses): the continuation only carries the *previous
/// response's output*, NOT the full conversation (a 3-step chain lost the
/// first message's content). So true wire-level deltas would silently drop
/// context — NOT usable. Do not re-add without proving full-context
/// continuation on the target provider. (And per backlog: provider behavior
/// is not portable — re-verify per provider.)
///
/// Cost side is already handled by the provider: deepseek's prompt cache is
/// prefix-based and works on growing conversations (measured ~93% of input
/// tokens served from cache on turn 2+), so a full replay only pays for the
/// appended tail. Anthropic's equivalent (cache_control) is backlogged.
async fn run_session(backend: &Backend, rl: &mut DefaultEditor) -> Result<()> {
    let provider_str = backend.provider.as_str();
    let store = SessionStore::default();

    // resume the current session if it matches; otherwise create a fresh one
    let mut session = match store.load(provider_str, &backend.model)? {
        Some(sf) => {
            println!(
                "[session] resumed {} — {} messages, {} tokens",
                sf.uuid,
                sf.messages.len(),
                sf.session_tokens
            );
            sf
        }
        None => {
            let sf = store.create(provider_str, &backend.model)?;
            println!("[session] new {}", sf.uuid);
            sf
        }
    };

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
        if line.starts_with('/') {
            match line.trim() {
                "/new" => {
                    session = store.create(provider_str, &backend.model)?;
                    println!("[session] new {}", session.uuid);
                }
                "/tokens" => println!("[tokens] session {}", session.session_tokens),
                "/help" => println!("commands: /new  /tokens  /help   (ctrl-d quits)"),
                other => println!("unknown command: {other}  (try /help)"),
            }
            continue;
        }
        let _ = rl.add_history_entry(line.as_str());

        // user turn — OpenAI uses the Responses-API item shape; Anthropic keeps
        // plain role/content strings. Both are the provider's native format.
        let user_item = match backend.provider {
            Provider::Anthropic => json!({ "role": "user", "content": line }),
            Provider::OpenAI => json!({
                "type": "message",
                "role": "user",
                "content": [ { "type": "input_text", "text": line } ],
            }),
        };
        session.messages.push(user_item.clone());

        // ReAct loop: keep calling until the model stops asking for tools
        let mut turn_tokens: u64 = 0;
        loop {
            let resp = match backend.provider {
                Provider::Anthropic => backend.call_anthropic(&session.messages).await?,
                Provider::OpenAI => backend.call_openai(&session.messages).await?,
            };
            turn_tokens += usage_tokens(&resp);

            let mut tool_results: Vec<Value> = Vec::new();
            match backend.provider {
                Provider::Anthropic => {
                    let content = resp["content"].clone();
                    session.messages.push(json!({ "role": "assistant", "content": content }));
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
                    session
                        .messages
                        .push(json!({ "role": "user", "content": tool_results }));
                }
                Provider::OpenAI => {
                    // output items (message / function_call / reasoning) are echoed back into input verbatim
                    for item in resp["output"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        session.messages.push(item.clone());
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
                    session.messages.append(&mut tool_results);
                }
            }
        }
        session.session_tokens += turn_tokens;
        eprintln!("[tokens] turn +{turn_tokens} | session {}", session.session_tokens);

        // persist after each completed turn (crash-safe)
        if let Err(e) = store.save(provider_str, &backend.model, &session) {
            eprintln!("[session] save failed: {e:#}");
        }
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
        let body = b.openai_body(&[]);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert!(body.get("thinking").is_none());
        assert!(body["input"].is_array());

        // Anthropic: thinking budget, max_tokens bumped above budget
        let b = test_backend(Provider::Anthropic, Some(ThinkingEffort::Low));
        let body = b.anthropic_body(&[]);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
        assert!(body["max_tokens"].as_u64().unwrap() > 2048);
        assert!(body.get("reasoning").is_none());

        // no effort configured: no reasoning/thinking keys at all
        for provider in [Provider::OpenAI, Provider::Anthropic] {
            let b = test_backend(provider, None);
            let body = match provider {
                Provider::OpenAI => b.openai_body(&[]),
                Provider::Anthropic => b.anthropic_body(&[]),
            };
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

    #[test]
    fn session_store_roundtrip() {
        let root = std::env::temp_dir().join(format!("mate_test_{}", std::process::id()));
        let store = SessionStore { root: root.clone() };

        // create -> empty session dirs + pointer
        let mut sf = store.create("openai", "m").unwrap();
        assert!(store.session_dir(&sf.uuid).is_dir());
        assert!(store.current_pointer().exists());
        assert_eq!(sf.messages.len(), 0);

        // save conversation + tokens, then reload
        sf.messages = vec![json!({"role": "user", "content": "hi"})];
        sf.session_tokens = 42;
        store.save("openai", "m", &sf).unwrap();

        let loaded = store.load("openai", "m").unwrap().expect("resumed");
        assert_eq!(loaded.uuid, sf.uuid);
        assert_eq!(loaded.session_tokens, 42);
        assert_eq!(loaded.messages.len(), 1);

        // provider/model mismatch -> None (start fresh)
        assert!(store.load("anthropic", "m").unwrap().is_none());
        assert!(store.load("openai", "other").unwrap().is_none());

        // dangling pointer (session dir removed) -> None
        std::fs::remove_dir_all(store.session_dir(&sf.uuid)).unwrap();
        assert!(store.load("openai", "m").unwrap().is_none());

        std::fs::remove_dir_all(&root).ok();
    }
}
