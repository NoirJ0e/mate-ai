use anyhow::{Context, Result, bail};
use rustyline::{DefaultEditor, error::ReadlineError};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_stream::StreamExt;
use uuid::Uuid;

mod prompt;

const MAX_TOOL_OUTPUT: usize = 30_000;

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
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .output()?;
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
    [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .map(|k| u[k].as_u64().unwrap_or(0))
    .sum()
}

// minimal .env loader; real env vars win. KEY=VALUE lines, `#` comments, optional double quotes
fn load_dotenv() {
    let Ok(s) = std::fs::read_to_string(".env") else {
        return;
    };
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
//       <uuid>/
//         session.json          # metadata: provider/model/timestamps/tokens
//         conversation.json     # messages, provider-native format
//         (future) memory.md, artifacts/, logs/, ...
//
// There is no "current" pointer: `mate -c` resumes the session with the
// newest `updated_at` matching (cwd, provider, model) — sessions are scoped to
// the directory they were created in. Anything else starts fresh.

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
        .map(|d| d.as_millis() as u64)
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
    fn session_dir(&self, uuid: &str) -> PathBuf {
        self.sessions_dir().join(uuid)
    }
    fn meta_path(&self, uuid: &str) -> PathBuf {
        self.session_dir(uuid).join("session.json")
    }
    fn conversation_path(&self, uuid: &str) -> PathBuf {
        self.session_dir(uuid).join("conversation.json")
    }

    fn save(&self, cwd: &str, provider: &str, model: &str, sf: &SessionFile) -> Result<()> {
        let dir = self.session_dir(&sf.uuid);
        std::fs::create_dir_all(&dir)?;
        write_json_atomic(
            &self.meta_path(&sf.uuid),
            &json!({
                "uuid": sf.uuid,
                "cwd": cwd,
                "provider": provider,
                "model": model,
                "created_at": sf.created_at,
                "updated_at": unix_now(),
                "session_tokens": sf.session_tokens,
            }),
        )?;
        write_json_atomic(&self.conversation_path(&sf.uuid), &json!(sf.messages))?;
        Ok(())
    }

    fn create(&self, cwd: &str, provider: &str, model: &str) -> Result<SessionFile> {
        let sf = SessionFile {
            uuid: Uuid::new_v4().to_string(),
            messages: Vec::new(),
            session_tokens: 0,
            created_at: unix_now(),
        };
        self.save(cwd, provider, model, &sf)?;
        Ok(sf)
    }

    /// Resume the most recently updated session matching (cwd, provider,
    /// model); None if no such session exists. `mate -c` is scoped to the
    /// current directory: moving to another dir starts fresh there.
    fn load(&self, cwd: &str, provider: &str, model: &str) -> Result<Option<SessionFile>> {
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return Ok(None);
        };
        let mut best: Option<(u64, SessionFile)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let uuid = entry.file_name().to_string_lossy().into_owned();
            let Ok(meta_text) = std::fs::read_to_string(self.meta_path(&uuid)) else {
                continue; // not a session dir (or corrupted): skip
            };
            let Ok(meta) = serde_json::from_str::<Value>(&meta_text) else {
                continue;
            };
            if meta["provider"] != provider
                || meta["model"] != model
                || meta["cwd"].as_str() != Some(cwd)
            {
                continue; // different provider/model/cwd: not ours
            }
            let updated_at = meta["updated_at"].as_u64().unwrap_or(0);
            if best.as_ref().is_some_and(|(t, _)| updated_at <= *t) {
                continue;
            }
            let messages = match std::fs::read_to_string(self.conversation_path(&uuid)) {
                Ok(t) => serde_json::from_str::<Value>(&t)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            best = Some((
                updated_at,
                SessionFile {
                    uuid,
                    messages,
                    session_tokens: meta["session_tokens"].as_u64().unwrap_or(0),
                    created_at: meta["created_at"].as_u64().unwrap_or_else(unix_now),
                },
            ));
        }
        Ok(best.map(|(_, sf)| sf))
    }
}

// ---- backend ---------------------------------------------------------------
//
// Streaming: both providers stream via SSE. The *final answer* text goes to
// stdout as it arrives; *thinking/reasoning* content goes to stderr as it
// arrives. The returned Value is the complete response (same shape as the
// non-streaming call) so the ReAct loop is unchanged.
//
// Streaming is on by default; `MATE_STREAM=0` falls back to buffered calls.

struct Backend {
    provider: Provider,
    http: reqwest::Client,
    key: String,
    model: String,
    url: String,
    thinking: Option<ThinkingEffort>,
    stream: bool,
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
            stream: std::env::var("MATE_STREAM")
                .map(|v| v != "0")
                .unwrap_or(true),
        })
    }

    fn anthropic_body(&self, messages: &[Value], system: &str) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": 8192,
            "system": system,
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

    fn openai_body(&self, input: &[Value], system: &str) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_output_tokens": 8192,
            "instructions": system,
            "tools": tool_defs(self.provider),
            "input": input,
        });
        if let Some(t) = self.thinking {
            body["reasoning"] = json!({ "effort": t.as_str() });
        }
        body
    }

    async fn call_anthropic(&self, messages: &[Value], system: &str) -> Result<Value> {
        let mut body = self.anthropic_body(messages, system);
        if self.stream {
            body["stream"] = json!(true);
        }
        let resp = self.send(&body).await?;
        if !self.stream || !is_sse(&resp) {
            return Ok(resp.json().await?); // provider ignored `stream`
        }
        let mut state = AnthropicStreamState::default();
        self.read_sse(resp, |event, data| state.handle(event, data))
            .await?;
        state.finish()
    }

    async fn call_openai(&self, input: &[Value], system: &str) -> Result<Value> {
        let mut body = self.openai_body(input, system);
        if self.stream {
            body["stream"] = json!(true);
        }
        let resp = self.send(&body).await?;
        if !self.stream || !is_sse(&resp) {
            return Ok(resp.json().await?); // provider ignored `stream`
        }
        let mut state = OpenaiStreamState::default();
        self.read_sse(resp, |event, data| state.handle(event, data))
            .await?;
        state.finish()
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let mut delay = Duration::from_secs(1);
        for attempt in 0..4 {
            let req = self.http.post(&self.url).json(body);
            let req = match self.provider {
                Provider::Anthropic => req
                    .header("x-api-key", &self.key)
                    .header("anthropic-version", "2023-06-01"),
                Provider::OpenAI => req.bearer_auth(&self.key),
            };
            match req.send().await {
                Ok(r) if r.status().is_success() => return Ok(r),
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

    /// Read an SSE body and call `on_event(event_name, data_json)` per event.
    async fn read_sse(
        &self,
        resp: reqwest::Response,
        mut on_event: impl FnMut(&str, &str) -> Result<()>,
    ) -> Result<()> {
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            buf.extend_from_slice(&chunk?);
            while let Some(end) = find_sse_end(&buf) {
                let block: Vec<u8> = buf.drain(..end).collect();
                if let Some((event, data)) = parse_sse_block(&block) {
                    if !data.is_empty() {
                        on_event(&event, &data)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn is_sse(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.contains("text/event-stream"))
        .unwrap_or(false)
}

fn find_sse_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
}

fn parse_sse_block(block: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(block);
    let mut event = String::new();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(v) = line.strip_prefix("event:") {
            event = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            data_lines.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some((event, data_lines.join("\n")))
}

// ---- OpenAI streaming state -------------------------------------------------
//
// deepseek /responses SSE events (verified 2025-08-08):
//   response.output_text.delta             -> final answer text
//   response.reasoning_text.delta          -> thinking content (note: NOT the
//                                             OpenAI-standard reasoning_summary_text)
//   response.function_call_arguments.delta -> partial JSON args (ignored; the
//                                             completed event carries the full item)
//   response.completed                     -> full response JSON (used for history)
//
// Provider-specific event names are why this handler is per-provider and must
// be re-verified when switching providers (see backlog).

struct OpenaiStreamState {
    response: Option<Value>,
    error: Option<String>,
    printed_text: bool,
    printed_reasoning: bool,
}

impl Default for OpenaiStreamState {
    fn default() -> Self {
        Self {
            response: None,
            error: None,
            printed_text: false,
            printed_reasoning: false,
        }
    }
}

impl OpenaiStreamState {
    fn handle(&mut self, event: &str, data: &str) -> Result<()> {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(()); // keep-alives / [DONE] / non-JSON
        };
        match event {
            "response.output_text.delta" => {
                if let Some(s) = v["delta"].as_str() {
                    print!("{s}");
                    let _ = std::io::stdout().flush();
                    self.printed_text = true;
                }
            }
            "response.output_text.done" => {
                if self.printed_text {
                    println!();
                    self.printed_text = false;
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(s) = v["delta"].as_str() {
                    eprint!("{s}");
                    let _ = std::io::stderr().flush();
                    self.printed_reasoning = true;
                }
            }
            "response.reasoning_text.done" => {
                if self.printed_reasoning {
                    eprintln!();
                    self.printed_reasoning = false;
                }
            }
            "response.completed" => {
                self.response = v.get("response").cloned();
            }
            "response.failed" => {
                self.error = Some(json!({ "event": event, "data": v }).to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        match self.response {
            Some(r) => Ok(r),
            None => bail!(
                "stream ended without response.completed{}",
                self.error.map(|e| format!(": {e}")).unwrap_or_default()
            ),
        }
    }
}

// ---- Anthropic streaming state ---------------------------------------------
//
// SSE events (Anthropic Messages API, per docs — NOT live-verified here):
//   message_start        -> message.id / usage.input_tokens
//   content_block_start  -> index + content_block {type, id, name, ...}
//   content_block_delta  -> text_delta | thinking_delta | signature_delta |
//                           input_json_delta | redacted_thinking_delta
//   content_block_stop / message_delta / message_stop
//
// Assistant content is reconstructed from the streamed blocks so the ReAct
// loop can resend it verbatim (thinking blocks need their signature).

#[derive(Default)]
struct AnthropicBlock {
    index: usize,
    kind: String,
    text: String,
    id: String,
    name: String,
    signature: String,
    printed: bool,
}

struct AnthropicStreamState {
    message_id: String,
    input_tokens: u64,
    output_tokens: u64,
    blocks: Vec<AnthropicBlock>,
    stopped: bool,
}

impl Default for AnthropicStreamState {
    fn default() -> Self {
        Self {
            message_id: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            blocks: Vec::new(),
            stopped: false,
        }
    }
}

impl AnthropicStreamState {
    fn block_mut(&mut self, index: usize) -> Result<&mut AnthropicBlock> {
        self.blocks
            .iter_mut()
            .find(|b| b.index == index)
            .with_context(|| format!("unknown content_block index {index}"))
    }

    fn handle(&mut self, event: &str, data: &str) -> Result<()> {
        let v: Value = serde_json::from_str(data)?;
        match event {
            "message_start" => {
                self.message_id = v["message"]["id"].as_str().unwrap_or("").to_string();
                self.input_tokens = v["message"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
            }
            "content_block_start" => {
                let block = &v["content_block"];
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                self.blocks.push(AnthropicBlock {
                    index: idx,
                    kind: block["type"].as_str().unwrap_or("").to_string(),
                    text: String::new(),
                    id: block["id"].as_str().unwrap_or("").to_string(),
                    name: block["name"].as_str().unwrap_or("").to_string(),
                    signature: block["signature"].as_str().unwrap_or("").to_string(),
                    printed: false,
                });
            }
            "content_block_delta" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                let d = &v["delta"];
                let block = self.block_mut(idx)?;
                match d["type"].as_str() {
                    Some("text_delta") => {
                        let s = d["text"].as_str().unwrap_or("");
                        block.text.push_str(s);
                        if !s.is_empty() {
                            print!("{s}");
                            let _ = std::io::stdout().flush();
                            block.printed = true;
                        }
                    }
                    Some("thinking_delta") => {
                        let s = d["thinking"].as_str().unwrap_or("");
                        block.text.push_str(s);
                        if !s.is_empty() {
                            eprint!("{s}");
                            let _ = std::io::stderr().flush();
                            block.printed = true;
                        }
                    }
                    Some("signature_delta") => {
                        block.signature = d["signature"].as_str().unwrap_or("").to_string();
                    }
                    Some("input_json_delta") => {
                        block
                            .text
                            .push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    Some("redacted_thinking_delta") => {
                        block.text.push_str(d["data"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                if let Ok(b) = self.block_mut(idx) {
                    if b.printed {
                        match b.kind.as_str() {
                            "text" => println!(),
                            "thinking" => eprintln!(),
                            _ => {}
                        }
                        b.printed = false;
                    }
                }
            }
            "message_delta" => {
                self.output_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0);
            }
            "message_stop" => {
                self.stopped = true;
            }
            "error" => bail!("anthropic stream error: {}", v["error"]),
            _ => {} // ping, etc.
        }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        if !self.stopped {
            bail!("anthropic stream ended before message_stop");
        }
        let content: Vec<Value> = self
            .blocks
            .iter()
            .map(|b| match b.kind.as_str() {
                "text" => json!({ "type": "text", "text": b.text }),
                "thinking" => json!({
                    "type": "thinking",
                    "thinking": b.text,
                    "signature": b.signature,
                }),
                "tool_use" => json!({
                    "type": "tool_use",
                    "id": b.id,
                    "name": b.name,
                    "input": serde_json::from_str(&b.text).unwrap_or(json!({})),
                }),
                "redacted_thinking" => json!({ "type": "redacted_thinking", "data": b.text }),
                other => json!({ "type": other }),
            })
            .collect();
        Ok(json!({
            "id": self.message_id,
            "content": content,
            "usage": {
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens,
            },
        }))
    }
}

// ---- main -------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    load_dotenv();
    let backend = Backend::from_env()?;
    const HISTORY: &str = ".mate_history";

    // CLI: by default start a fresh session; `-c` resumes the most recent one.
    // `-r` (resume picker) is a stretch goal — currently falls back to -c.
    let mut resume = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-c" | "--continue" => resume = true,
            "-r" | "--resume" => {
                eprintln!(
                    "[mate] resume picker not implemented yet (stretch goal); continuing most recent session"
                );
                resume = true;
            }
            "-h" | "--help" => {
                println!(
                    "mate — personal agent\n\nusage: mate [-c] [-r] [-h]\n  -c, --continue   resume the most recent session in the current directory\n  -r, --resume      resume picker (stretch goal, not implemented)\n  -h, --help        this help\n\n(default: start a fresh session; in-REPL: /new /tokens /help)"
                );
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other} (try mate -h)");
                std::process::exit(2);
            }
        }
    }

    // rustyline: raw-mode line editor. Each keystroke fully redraws the line
    // from the in-memory buffer, so deleting CJK/wide chars leaves no terminal
    // artifacts (the old canonical-mode line was erased by the tty, which
    // botches multi-byte chars under tmux).
    let mut rl = DefaultEditor::new()?;
    let _ = rl.load_history(HISTORY); // best-effort; first run has no file yet

    println!("mate v0.4 — {} (ctrl-d to quit, /help)", backend.model);
    let result = run_session(&backend, &mut rl, resume).await;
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
async fn run_session(backend: &Backend, rl: &mut DefaultEditor, resume: bool) -> Result<()> {
    let provider_str = backend.provider.as_str();
    let store = SessionStore::default();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();

    // `resume` (mate -c): pick up the most recently updated session in THIS
    // directory (matching provider/model). Otherwise always start fresh.
    let mut session = if resume {
        match store.load(&cwd, provider_str, &backend.model)? {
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
                eprintln!("[session] nothing to resume here");
                let sf = store.create(&cwd, provider_str, &backend.model)?;
                println!("[session] new {}", sf.uuid);
                sf
            }
        }
    } else {
        let sf = store.create(&cwd, provider_str, &backend.model)?;
        println!("[session] new {}", sf.uuid);
        sf
    };

    loop {
        let line = match rl.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Eof) => break, // ctrl-d: quit
            Err(ReadlineError::Interrupted) => continue, // ctrl-c: drop current line, re-prompt
            Err(e) => return Err(e.into()),
        };
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('/') {
            match line.trim() {
                "/new" => {
                    session = store.create(&cwd, provider_str, &backend.model)?;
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

        // ReAct loop: keep calling until the model stops asking for tools.
        // Text/thinking are printed while streaming; here we only handle tools
        // and history.
        let mut turn_tokens: u64 = 0;
        loop {
            // System prompt is re-loaded each iteration: two tiny file reads,
            // and edits to SOUL.md / AGENTS.md apply on the next turn.
            let system = prompt::SystemPrompt::load(Path::new(&cwd)).render();
            let resp = match backend.provider {
                Provider::Anthropic => backend.call_anthropic(&session.messages, &system).await?,
                Provider::OpenAI => backend.call_openai(&session.messages, &system).await?,
            };
            turn_tokens += usage_tokens(&resp);

            let mut tool_results: Vec<Value> = Vec::new();
            match backend.provider {
                Provider::Anthropic => {
                    let content = resp["content"].clone();
                    session
                        .messages
                        .push(json!({ "role": "assistant", "content": content }));
                    for block in content.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        if block["type"] == "tool_use" {
                            let (out, is_error) =
                                exec_tool(block["name"].as_str().unwrap_or(""), &block["input"]);
                            tool_results.push(json!({
                                "type": "tool_result",
                                "tool_use_id": block["id"],
                                "content": out,
                                "is_error": is_error,
                            }));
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
                        if item["type"] == "function_call" {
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
        eprintln!(
            "[tokens] turn +{turn_tokens} | session {}",
            session.session_tokens
        );

        // persist after each completed turn (crash-safe)
        if let Err(e) = store.save(&cwd, provider_str, &backend.model, &session) {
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
            stream: false,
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
        let body = b.openai_body(&[], "sys");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert!(body.get("thinking").is_none());
        assert!(body["input"].is_array());

        // Anthropic: thinking budget, max_tokens bumped above budget
        let b = test_backend(Provider::Anthropic, Some(ThinkingEffort::Low));
        let body = b.anthropic_body(&[], "sys");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
        assert!(body["max_tokens"].as_u64().unwrap() > 2048);
        assert!(body.get("reasoning").is_none());

        // no effort configured: no reasoning/thinking keys at all
        for provider in [Provider::OpenAI, Provider::Anthropic] {
            let b = test_backend(provider, None);
            let body = match provider {
                Provider::OpenAI => b.openai_body(&[], "sys"),
                Provider::Anthropic => b.anthropic_body(&[], "sys"),
            };
            assert!(body.get("reasoning").is_none());
            assert!(body.get("thinking").is_none());
        }
    }

    #[test]
    fn thinking_effort_parsing() {
        assert_eq!(ThinkingEffort::parse(None).unwrap(), None);
        assert_eq!(
            ThinkingEffort::parse(Some("low")).unwrap(),
            Some(ThinkingEffort::Low)
        );
        assert_eq!(
            ThinkingEffort::parse(Some("medium")).unwrap(),
            Some(ThinkingEffort::Medium)
        );
        assert_eq!(
            ThinkingEffort::parse(Some("high")).unwrap(),
            Some(ThinkingEffort::High)
        );
        assert!(ThinkingEffort::parse(Some("ultra")).is_err());
    }

    #[test]
    fn sse_parsing() {
        // \n\n framing
        let block = b"event: foo\ndata: {\"a\":1}\n\n";
        let (ev, data) = parse_sse_block(block).unwrap();
        assert_eq!(ev, "foo");
        assert_eq!(data, "{\"a\":1}");
        assert_eq!(find_sse_end(block), Some(block.len()));

        // \r\n framing + multi-line data
        let block = b"event: bar\r\ndata: line1\r\ndata: line2\r\n\r\n";
        let (ev, data) = parse_sse_block(block).unwrap();
        assert_eq!(ev, "bar");
        assert_eq!(data, "line1\nline2");

        // no blank line yet -> not complete
        assert!(find_sse_end(b"event: x\ndata: y").is_none());
        // data-less block -> None
        assert!(parse_sse_block(b"event: ping\n\n").is_none());
    }

    #[test]
    fn openai_stream_state_reconstructs() {
        let mut st = OpenaiStreamState::default();
        let events = [
            ("response.output_text.delta", json!({"delta": "hel"})),
            ("response.output_text.delta", json!({"delta": "lo"})),
            ("response.output_text.done", json!({})),
            (
                "response.completed",
                json!({"response": {"id": "r1", "output": [{"type": "message"}], "usage": {"input_tokens": 10, "output_tokens": 2}}}),
            ),
        ];
        for (ev, data) in events {
            st.handle(ev, &data.to_string()).unwrap();
        }
        let resp = st.finish().unwrap();
        assert_eq!(resp["id"], "r1");
        assert_eq!(resp["usage"]["input_tokens"], 10);
    }

    #[test]
    fn anthropic_stream_state_reconstructs() {
        let mut st = AnthropicStreamState::default();
        let events = [
            (
                "message_start",
                json!({"message": {"id": "msg_1", "usage": {"input_tokens": 5}}}),
            ),
            (
                "content_block_start",
                json!({"index": 0, "content_block": {"type": "text"}}),
            ),
            (
                "content_block_delta",
                json!({"index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
            ),
            ("content_block_stop", json!({"index": 0})),
            (
                "content_block_start",
                json!({"index": 1, "content_block": {"type": "tool_use", "id": "tu_1", "name": "bash"}}),
            ),
            (
                "content_block_delta",
                json!({"index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"command\":\"echo"}}),
            ),
            (
                "content_block_delta",
                json!({"index": 1, "delta": {"type": "input_json_delta", "partial_json": " hi\"}"}}),
            ),
            ("content_block_stop", json!({"index": 1})),
            ("message_delta", json!({"usage": {"output_tokens": 9}})),
            ("message_stop", json!({})),
        ];
        for (ev, data) in events {
            st.handle(ev, &data.to_string()).unwrap();
        }
        let resp = st.finish().unwrap();
        assert_eq!(resp["id"], "msg_1");
        assert_eq!(resp["usage"]["input_tokens"], 5);
        assert_eq!(resp["usage"]["output_tokens"], 9);
        let blocks = resp["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "hi");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["input"]["command"], "echo hi");
    }

    #[test]
    fn session_store_roundtrip() {
        let root = std::env::temp_dir().join(format!("mate_test_{}", std::process::id()));
        let store = SessionStore { root: root.clone() };

        // create -> empty session dirs
        let cwd = "/tmp/work";
        let mut sf = store.create(cwd, "openai", "m").unwrap();
        assert!(store.session_dir(&sf.uuid).is_dir());
        assert_eq!(sf.messages.len(), 0);

        // save conversation + tokens, then reload
        sf.messages = vec![json!({"role": "user", "content": "hi"})];
        sf.session_tokens = 42;
        store.save(cwd, "openai", "m", &sf).unwrap();

        let loaded = store.load(cwd, "openai", "m").unwrap().expect("resumed");
        assert_eq!(loaded.uuid, sf.uuid);
        assert_eq!(loaded.session_tokens, 42);
        assert_eq!(loaded.messages.len(), 1);

        // provider/model mismatch -> None (start fresh)
        assert!(store.load(cwd, "anthropic", "m").unwrap().is_none());
        assert!(store.load(cwd, "openai", "other").unwrap().is_none());
        // different cwd -> not resumed (dir-scoped)
        assert!(store.load("/elsewhere", "openai", "m").unwrap().is_none());

        // newer session wins (most recent updated_at)
        std::thread::sleep(std::time::Duration::from_millis(5));
        let newer = store.create(cwd, "openai", "m").unwrap();
        store.save(cwd, "openai", "m", &newer).unwrap();
        let resumed = store.load(cwd, "openai", "m").unwrap().expect("resumed");
        assert_eq!(resumed.uuid, newer.uuid);

        std::fs::remove_dir_all(&root).ok();
    }
}
