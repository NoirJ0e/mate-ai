use anyhow::{Context, Result, bail};
use rustyline::{DefaultEditor, error::ReadlineError};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_stream::StreamExt;
use uuid::Uuid;

mod memory;
mod prompt;
mod tui;

const MAX_TOOL_OUTPUT: usize = 30_000;

// ---- interruption -----------------------------------------------------------
//
// ctrl-c during a turn aborts the turn at the next safe point instead of
// killing the process. A typed /stop can't work in a single-process REPL —
// nobody reads stdin while the ReAct loop runs; that needs the daemon split
// (M3). Safe points: mid-API-call (nothing pushed yet — drop the request),
// between tools (pending tool_use blocks get an is_error "interrupted" result
// so history stays wire-valid), and inside a running bash command (kill its
// process group). At the prompt, rustyline owns the terminal (raw mode) and
// ctrl-c just clears the line as before.

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static INTERRUPT_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Set the interrupt flag and wake anyone waiting on it. Shared by the REPL
/// SIGINT handler and the TUI (Ctrl-C / `/stop` — tui.rs calls this, since a
/// signal cannot reach raw-mode/piped TUI input; bug-1).
pub fn request_stop() {
    INTERRUPTED.store(true, Ordering::SeqCst);
    INTERRUPT_NOTIFY.notify_waiters();
}

/// Resolves when an interrupt arrives (or immediately if one is pending).
async fn interruption() {
    if !interrupted() {
        INTERRUPT_NOTIFY.notified().await;
    }
}
// ponytail: fixed cap; make it a tool input or env var if real workflows need longer
const BASH_TIMEOUT: Duration = Duration::from_secs(120);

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
        (
            "memory_write",
            "Save a durable memory that persists across sessions and auto-loads (as a one-line index) in every future session of this project. Use for: user preferences, decisions with their why, hard-won lessons you'd otherwise re-discover. Do NOT save what code/docs/git already record. The FIRST LINE of content must be a one-line summary (it becomes the index entry); details go below. Link related memories inline with [[name]]. Writing an existing name overwrites it (that's how you update).",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "kebab-case id, e.g. 'prefers-minimal-deps'" },
                    "content": { "type": "string", "description": "markdown; first line = one-line summary" },
                    "scope": { "type": "string", "enum": ["project", "global"], "description": "project (default) = this repo (keyed by git root); global = every session everywhere" }
                },
                "required": ["name", "content"]
            }),
        ),
        (
            "search",
            "Search for files by name, or for text inside files. Always runs the fast native tools `fd` (mode=files) / `rg` (mode=content) — never falls back to find/grep; if fd/rg are missing this tool errors instead. Both respect .gitignore and skip hidden files by default.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Pattern: mode=files — a filename glob like '*.rs', or a plain substring like 'agent' (matched against file names); mode=content — a regular expression over file contents." },
                    "mode": { "type": "string", "enum": ["files", "content"], "description": "'files' = find files by name via fd; 'content' = find text inside files via ripgrep." },
                    "path": { "type": "string", "description": "Directory to search; defaults to the current working directory." },
                    "ignore_case": { "type": "boolean", "description": "Match case-insensitively; default false." }
                },
                "required": ["query", "mode"]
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
            run_bash(cmd, BASH_TIMEOUT)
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
        "memory_write" => {
            let name = input["name"].as_str().context("missing `name`")?;
            let content = input["content"].as_str().context("missing `content`")?;
            let scope = input["scope"].as_str().unwrap_or("project");
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            let cwd = std::env::current_dir()?;
            memory::write(Path::new(&home), &cwd, scope, name, content)
        }
        "search" => {
            let query = input["query"].as_str().context("missing `query`")?;
            let mode = input["mode"]
                .as_str()
                .context("missing `mode` (files|content)")?;
            let path = input["path"].as_str().unwrap_or(".");
            let ignore_case = input["ignore_case"].as_bool().unwrap_or(false);
            run_search(mode, query, path, ignore_case)
        }
        _ => bail!("unknown tool: {name}"),
    }
}

/// Where turn output goes. REPL = stdio (existing println/eprintln behavior;
/// the pty eval harness depends on it); TUI = channel to the chat pane. The
/// single-process channel is the pre-daemon shape — M3 swaps it for JSON-RPC.
/// Where a turn's output goes. `Stdio` must stay byte-identical to the old
/// direct print!/eprintln! calls — the pty eval harness asserts on it.
///
/// The TUI sender is *unbounded* on purpose: streaming deltas arrive faster
/// than the UI redraws, and a bounded `try_send` would silently drop tokens
/// (silent loss is the failure mode this project keeps getting bitten by —
/// bug-track.md). Unbounded queues instead; the UI drains every wake-up.
enum Output {
    Stdio,
    Tui(tokio::sync::mpsc::UnboundedSender<tui::AgentEvent>),
}

impl Output {
    fn chat(&self, kind: tui::ChatLineKind, text: &str) {
        if let Output::Tui(tx) = self {
            let _ = tx.send(tui::AgentEvent::Chat(kind, text.into()));
        }
    }

    fn assistant(&self, text: &str) {
        match self {
            Output::Stdio => println!("{text}"),
            Output::Tui(_) => self.chat(tui::ChatLineKind::Assistant, text),
        }
    }

    fn status(&self, text: &str) {
        match self {
            Output::Stdio => eprintln!("{text}"),
            Output::Tui(_) => self.chat(tui::ChatLineKind::System, text),
        }
    }

    fn error(&self, text: &str) {
        match self {
            Output::Stdio => eprintln!("{text}"),
            Output::Tui(_) => self.chat(tui::ChatLineKind::Error, text),
        }
    }

    /// A tool invocation. Same bytes as `status` on stdio; its own colour in
    /// the TUI, because "what did it just run" is the line you scan for.
    fn tool(&self, text: &str) {
        match self {
            Output::Stdio => eprintln!("{text}"),
            Output::Tui(_) => self.chat(tui::ChatLineKind::Tool, text),
        }
    }

    /// What the tool printed back. TUI only — the REPL has never shown tool
    /// output (only the model sees it) and the eval harness asserts on those
    /// exact bytes, so `chat` is a no-op on stdio.
    fn tool_result(&self, text: &str) {
        self.chat(tui::ChatLineKind::ToolResult, text);
    }

    /// Streaming fragment. `kind` is Assistant (answer) or Thinking.
    fn delta(&self, kind: tui::ChatLineKind, s: &str) {
        if s.is_empty() {
            return;
        }
        match self {
            Output::Stdio if kind == tui::ChatLineKind::Thinking => {
                eprint!("{s}");
                let _ = std::io::stderr().flush();
            }
            Output::Stdio => {
                print!("{s}");
                let _ = std::io::stdout().flush();
            }
            Output::Tui(tx) => {
                let _ = tx.send(tui::AgentEvent::Delta(kind, s.into()));
            }
        }
    }

    /// Close the open streaming line (newline on stdio).
    fn delta_end(&self, kind: tui::ChatLineKind) {
        match self {
            Output::Stdio if kind == tui::ChatLineKind::Thinking => eprintln!(),
            Output::Stdio => println!(),
            Output::Tui(tx) => {
                let _ = tx.send(tui::AgentEvent::DeltaEnd(kind));
            }
        }
    }

    fn tokens(&self, turn: u64, session: u64) {
        match self {
            Output::Stdio => eprintln!("[tokens] turn +{turn} | session {session}"),
            Output::Tui(tx) => {
                let _ = tx.send(tui::AgentEvent::Tokens { turn, session });
            }
        }
    }

    fn busy(&self, busy: bool) {
        if let Output::Tui(tx) = self {
            let _ = tx.send(tui::AgentEvent::Busy(busy));
        }
    }
}

/// Run a shell command with a hard timeout. The child gets its own process
/// group so the timeout kill takes the whole tree (pipelines, backgrounded
/// children) — otherwise grandchildren keep the output pipes open and the
/// reader threads below would hang forever.
fn run_bash(cmd: &str, timeout: Duration) -> Result<String> {
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pgid = child.id() as i32;
    let so = child.stdout.take().context("no stdout pipe")?;
    let se = child.stderr.take().context("no stderr pipe")?;
    // reader threads: draining the pipes concurrently avoids pipe-full deadlock
    let (ho, bo) = spawn_reader(so);
    let (he, be) = spawn_reader(se);
    let deadline = std::time::Instant::now() + timeout;
    let (status, killed) = loop {
        if let Some(st) = child.try_wait()? {
            break (st, None);
        }
        if interrupted() {
            kill_group(pgid);
            break (
                child.wait()?,
                Some("killed: interrupted by user".to_string()),
            );
        }
        if std::time::Instant::now() >= deadline {
            kill_group(pgid);
            break (
                child.wait()?,
                Some(format!("killed: timeout after {}s", timeout.as_secs())),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // sh exited (or was killed), but backgrounded grandchildren may still
    // hold our output pipes. Kill the group so the readers below see EOF —
    // without this a `cmd &` grandchild hangs the joins forever (observed:
    // `script … mate --tui` left `script` alive holding both pipes after sh
    // exited, freezing the session — bug-1.md).
    kill_group(pgid);
    // one shared deadline for both joins, not 5s each
    let rd = std::time::Instant::now() + Duration::from_secs(5);
    let mut s = String::from_utf8_lossy(&join_reader(ho, bo, "stdout", rd)).into_owned();
    s.push_str(&String::from_utf8_lossy(&join_reader(he, be, "stderr", rd)));
    if let Some(reason) = killed {
        s = format!("({reason})\n{s}");
    } else if !status.success() {
        s = format!("(exit {})\n{s}", status.code().unwrap_or(-1));
    }
    Ok(s)
}

/// SIGKILL the whole process group, ignoring errors (it may already be gone).
fn kill_group(pgid: i32) {
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
}

/// Drain a pipe into a shared buffer. Shared (not the thread's return value)
/// so that `join_reader` can still recover what was read when the thread has
/// to be abandoned — otherwise a command that printed its whole output and
/// then left an escaped grandchild on the pipe reports *nothing*.
fn spawn_reader<R: std::io::Read + Send + 'static>(
    mut r: R,
) -> (std::thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = buf.clone();
    let h = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break; // EOF
            }
            sink.lock().unwrap().extend_from_slice(&chunk[..n]);
        }
    });
    (h, buf)
}

/// Join a reader thread, but never hang forever: a setsid'd grandchild that
/// escaped the group kill still holds the pipe, so the read never returns.
/// Wait until `deadline`, then take whatever was read and detach the thread —
/// the OS reclaims it when the pipe finally closes or the process exits.
fn join_reader(
    h: std::thread::JoinHandle<()>,
    buf: Arc<Mutex<Vec<u8>>>,
    label: &str,
    deadline: std::time::Instant,
) -> Vec<u8> {
    while !h.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if !h.is_finished() {
        eprintln!("[warn] {label} reader blocked (escaped grandchild holds pipe); detaching");
    }
    // poisoned = the reader panicked mid-append; the bytes so far are still fine
    buf.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn exec_tool(name: &str, input: &Value, out: &Output) -> (String, bool) {
    // pending tool calls after an interrupt still get a (wire-valid) result —
    // an error string — so the conversation history never dangles a tool_use
    if interrupted() {
        return ("(interrupted by user before execution)".into(), true);
    }
    out.tool(&format!("[tool] {name} {input}"));
    let (text, is_error) = match run_tool(name, input) {
        Ok(s) => (truncate(s), false),
        Err(e) => (format!("{e:#}"), true),
    };
    // failures go down the same path on purpose: the text already leads with
    // `(exit N)` / the error message, which survives the 2-row fold, and an
    // uncollapsible Error line would let a 30KB failing command flood the pane
    out.tool_result(&text);
    (text, is_error)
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

/// Search tool backend. Hard-wired to `fd`/`rg` — no find/grep fallback: if
/// the binary is missing this errors, rather than silently getting slow (that
/// is the whole point of the tool). fd/rg exit 1 = "no results" (not an
/// error); other non-zero exits carry stderr.
fn run_search(mode: &str, query: &str, path: &str, ignore_case: bool) -> Result<String> {
    let (bin, args): (&str, Vec<&str>) = match mode {
        "files" => {
            // fd default = regex partial filename match ("hello" matches
            // hello.rs); if the query contains glob metacharacters, switch to
            // -g glob (fd's -g without metacharacters is an *exact* match,
            // which trips the "hello -> hello.rs" intuition — verified
            // locally on fd 10.4.2).
            let mut a = vec!["--max-results", "100"];
            if query.contains(['*', '?', '[']) {
                a.push("-g");
            }
            if ignore_case {
                a.push("-i");
            }
            ("fd", a)
        }
        "content" => {
            // -s: default case-sensitive (ignore_case opt-in); --max-count 3
            // keeps one noisy file from flooding the (30KB-truncated) result
            let mut a = vec!["--line-number", "--no-heading", "--max-count", "3", "-s"];
            if ignore_case {
                a.push("-i");
            }
            ("rg", a)
        }
        m => bail!("unknown search mode: {m} (files|content)"),
    };
    let out = std::process::Command::new(bin)
        .args(args)
        .arg(query)
        .arg(path)
        .output()
        .with_context(|| format!("failed to run `{bin}` — is fd/ripgrep installed?"))?;
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    match out.status.code() {
        Some(0) => Ok(s),
        // fd/rg use exit 1 for "no results" — but fd also exits 1 on a bad
        // search path while *writing* the error to stderr, so only treat an
        // exit 1 with empty stderr as a clean no-match.
        Some(1) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err.is_empty() {
                Ok("(no matches)".into())
            } else {
                bail!("`{bin}` exited 1: {err}")
            }
        }
        _ => bail!(
            "`{bin}` exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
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

// minimal .env loader; real env vars win. KEY=VALUE lines, optional `export `
// prefix, `#` full-line and ` #` inline comments, optional double quotes.
// MUST run before the tokio runtime is built: set_var is UB once other
// threads exist (Rust 2024), so main() calls this before block_on.
fn load_dotenv() {
    let Ok(s) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            if std::env::var(k).is_err() {
                unsafe { std::env::set_var(k, dotenv_value(v)) };
            }
        }
    }
}

// quoted: take the quoted content verbatim (may contain # / spaces);
// unquoted: strip an inline ` #comment`
fn dotenv_value(v: &str) -> &str {
    let v = v.trim();
    if let Some(q) = v.strip_prefix('"') {
        q.split_once('"').map_or(q, |(inner, _)| inner)
    } else {
        v.split(" #").next().unwrap_or(v).trim_end()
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

    /// Nothing is written to disk until the first completed turn saves —
    /// otherwise every accidental `mate` + ctrl-d leaves an empty session
    /// that `mate -c` would resume instead of the real one.
    fn create(&self) -> SessionFile {
        SessionFile {
            uuid: Uuid::new_v4().to_string(),
            messages: Vec::new(),
            session_tokens: 0,
            created_at: unix_now(),
        }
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

#[derive(Clone)]
struct Backend {
    provider: Provider,
    http: reqwest::Client,
    key: String,
    model: String,
    url: String,
    thinking: Option<ThinkingEffort>,
    stream: bool,
    /// `MATE_MAX_TOKENS` — the *answer* budget. Anthropic: thinking budget is
    /// stacked on top (true separation). OpenAI Responses: reasoning and answer
    /// share one pool wire-level, so this is the whole pool there.
    max_tokens: u64,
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
            max_tokens: match std::env::var("MATE_MAX_TOKENS") {
                Ok(v) => v
                    .parse()
                    .with_context(|| format!("bad MATE_MAX_TOKENS: {v}"))?,
                Err(_) => 32768,
            },
        })
    }

    fn anthropic_body(&self, messages: &[Value], system: &str) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "tools": tool_defs(self.provider),
            "messages": messages,
        });
        if let Some(t) = self.thinking {
            // thinking budget counts toward max_tokens, so stack it on top —
            // the configured answer budget stays intact regardless of effort
            body["max_tokens"] = json!(self.max_tokens + t.anthropic_budget());
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": t.anthropic_budget(),
            });
        }
        body
    }

    fn openai_body(&self, input: &[Value], system: &str) -> Value {
        // reasoning tokens count against max_output_tokens and CANNOT be
        // budgeted separately in the Responses API: a long think can eat the
        // whole pool and the turn ends with zero tool calls (observed live at
        // 8192 — model "planned" in reasoning, acted on nothing). Keep the
        // pool big; response.incomplete prints a [warn] when it still overflows.
        let mut body = json!({
            "model": self.model,
            "max_output_tokens": self.max_tokens,
            "instructions": system,
            "tools": tool_defs(self.provider),
            "input": input,
        });
        if let Some(t) = self.thinking {
            body["reasoning"] = json!({ "effort": t.as_str() });
        }
        body
    }

    async fn call_anthropic(
        &self,
        messages: &[Value],
        system: &str,
        out: &Output,
    ) -> Result<Value> {
        let mut body = self.anthropic_body(messages, system);
        if self.stream {
            body["stream"] = json!(true);
        }
        let resp = self.send(&body, out).await?;
        if !self.stream || !is_sse(&resp) {
            let v: Value = resp.json().await?; // provider ignored `stream`
            print_response_text(self.provider, &v, out);
            return Ok(v);
        }
        let mut state = AnthropicStreamState::default();
        self.read_sse(resp, |event, data| state.handle(event, data, out))
            .await?;
        state.finish()
    }

    async fn call_openai(&self, input: &[Value], system: &str, out: &Output) -> Result<Value> {
        let mut body = self.openai_body(input, system);
        if self.stream {
            body["stream"] = json!(true);
        }
        let resp = self.send(&body, out).await?;
        if !self.stream || !is_sse(&resp) {
            let v: Value = resp.json().await?; // provider ignored `stream`
            print_response_text(self.provider, &v, out);
            return Ok(v);
        }
        let mut state = OpenaiStreamState::default();
        self.read_sse(resp, |event, data| state.handle(event, data, out))
            .await?;
        state.finish()
    }

    async fn send(&self, body: &Value, out: &Output) -> Result<reqwest::Response> {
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
                    out.status(&format!("[retry] HTTP {}, waiting {delay:?}", r.status()));
                }
                Ok(r) => {
                    let status = r.status();
                    bail!("API error {status}: {}", r.text().await.unwrap_or_default())
                }
                Err(e) if attempt < 3 => out.status(&format!("[retry] {e}, waiting {delay:?}")),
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

/// Non-streaming fallback: the ReAct loop only handles tools, so the final
/// answer text must be printed here (streaming prints it as deltas arrive).
fn print_response_text(provider: Provider, resp: &Value, out: &Output) {
    match provider {
        Provider::Anthropic => {
            for b in resp["content"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                if b["type"] == "text"
                    && let Some(t) = b["text"].as_str().filter(|t| !t.is_empty())
                {
                    out.assistant(t);
                }
            }
        }
        Provider::OpenAI => {
            for item in resp["output"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                if item["type"] != "message" {
                    continue;
                }
                for c in item["content"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                    if c["type"] == "output_text"
                        && let Some(t) = c["text"].as_str().filter(|t| !t.is_empty())
                    {
                        out.assistant(t);
                    }
                }
            }
        }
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
    // whichever boundary style ends FIRST wins — scanning one style globally
    // before the other would merge events in a mixed-CRLF/LF stream
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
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
    fn handle(&mut self, event: &str, data: &str, out: &Output) -> Result<()> {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(()); // keep-alives / [DONE] / non-JSON
        };
        match event {
            "response.output_text.delta" => {
                if let Some(s) = v["delta"].as_str().filter(|s| !s.is_empty()) {
                    out.delta(tui::ChatLineKind::Assistant, s);
                    self.printed_text = true;
                }
            }
            "response.output_text.done" => {
                if self.printed_text {
                    out.delta_end(tui::ChatLineKind::Assistant);
                    self.printed_text = false;
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(s) = v["delta"].as_str().filter(|s| !s.is_empty()) {
                    out.delta(tui::ChatLineKind::Thinking, s);
                    self.printed_reasoning = true;
                }
            }
            "response.reasoning_text.done" => {
                if self.printed_reasoning {
                    out.delta_end(tui::ChatLineKind::Thinking);
                    self.printed_reasoning = false;
                }
            }
            // incomplete = hit max_output_tokens / content filter: the event
            // still carries the full response object — treat it as terminal,
            // but tell the user: a truncated turn can look like "did nothing"
            "response.completed" | "response.incomplete" => {
                if event == "response.incomplete" {
                    out.error(&format!(
                        "[warn] response incomplete ({}) — output was truncated",
                        v["response"]["incomplete_details"]["reason"]
                            .as_str()
                            .unwrap_or("?")
                    ));
                }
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
    raw: Value, // the full content_block from content_block_start — fallback for fields we don't track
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

    fn handle(&mut self, event: &str, data: &str, out: &Output) -> Result<()> {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(()); // keep-alives / [DONE] from gateways — same policy as OpenAI handler
        };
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
                    raw: block.clone(),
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
                            block.printed = true;
                            out.delta(tui::ChatLineKind::Assistant, s);
                        }
                    }
                    Some("thinking_delta") => {
                        let s = d["thinking"].as_str().unwrap_or("");
                        block.text.push_str(s);
                        if !s.is_empty() {
                            block.printed = true;
                            out.delta(tui::ChatLineKind::Thinking, s);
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
                if let Ok(b) = self.block_mut(idx)
                    && b.printed
                {
                    match b.kind.as_str() {
                        "text" => out.delta_end(tui::ChatLineKind::Assistant),
                        "thinking" => out.delta_end(tui::ChatLineKind::Thinking),
                        _ => {}
                    }
                    b.printed = false;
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
                // data may arrive whole in content_block_start rather than as deltas
                "redacted_thinking" => json!({
                    "type": "redacted_thinking",
                    "data": if b.text.is_empty() { b.raw["data"].as_str().unwrap_or("") } else { &b.text },
                }),
                // unknown block type: echo back what the API sent at block start
                // rather than a fabricated {"type": ...} stub the API would reject
                _ => b.raw.clone(),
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

fn main() -> Result<()> {
    // before the runtime exists: set_var is only sound while single-threaded
    load_dotenv();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

/// Parsed CLI flags. TUI is the intended default (user decision 2026-08-08,
/// backlog M3); it flips here once the TUI reaches REPL parity — flipping now
/// would break daily use and the pty-based eval harness with a half-built
/// client.
#[derive(Default)]
struct CliArgs {
    resume: bool,
    use_tui: bool,
    force_cli: bool,
}

fn parse_args() -> Result<CliArgs> {
    let mut args = CliArgs::default();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-c" | "--continue" => args.resume = true,
            "-r" | "--resume" => {
                eprintln!(
                    "[mate] resume picker not implemented yet (stretch goal); continuing most recent session"
                );
                args.resume = true;
            }
            "--tui" => args.use_tui = true,
            "--cli" => args.force_cli = true,
            "-h" | "--help" => {
                println!(
                    "mate — personal agent\n\nusage: mate [options]\n  -c, --continue  resume the most recent session in the current directory\n  -r, --resume     resume picker (stretch goal, not implemented)\n      --tui        force TUI client (default once M3 parity is reached)\n      --cli        force classic REPL (used by the pty-based eval harness)\n  -h, --help       this help\n\n(default: REPL for now; TUI flips to default on M3 parity; in-REPL: /new /tokens /help)"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (try mate -h)");
                std::process::exit(2);
            }
        }
    }
    Ok(args)
}

async fn async_main() -> Result<()> {
    let args = parse_args()?;

    // SIGINT handler is REPL-only: in TUI raw mode ctrl-c arrives as a key
    // event handled by tui.rs, and the eprintln! here would corrupt the
    // alternate screen.
    if !args.use_tui || args.force_cli {
        // SIGINT only reaches this handler outside readline (rustyline's raw
        // mode consumes ctrl-c as a key event at the prompt)
        tokio::spawn(async {
            while tokio::signal::ctrl_c().await.is_ok() {
                request_stop();
                eprintln!("\n[interrupt] stopping at a safe point…");
            }
        });
    }
    let backend = Backend::from_env()?;
    const HISTORY: &str = ".mate_history";

    // TUI client (M3, task: first client). `--cli` explicitly selects the
    // classic REPL — the pty-based eval harness needs it.
    if args.use_tui && !args.force_cli {
        return run_tui(&backend, args.resume).await;
    }
    let resume = args.resume;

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

/// TUI client entry: two tasks in one tokio runtime.
///
/// UI task owns the terminal and event loop (draw + keyboard); Agent task owns
/// the ReAct loop and session state. Channels connect them: user input /
/// Ctrl-C goes UI → Agent, chat lines go Agent → UI. This is the single-
/// process pre-daemon shape — M3 splits the Agent task into a daemon and
/// replaces the channels with JSON-RPC; the UiCommand/AgentEvent enums carry
/// over 1:1.
///
/// Interrupt (user decision 2026-08-08): TUI does not rely on SIGINT. Ctrl-C
/// and `/stop` both call request_stop() (same safe-point machinery as the REPL
/// SIGINT handler) plus send UiCommand::Stop so the agent also clears pending
/// messages. Ctrl-D quits. Streaming deltas reach the pane through
/// AgentEvent::Delta, so the TUI keeps whatever MATE_STREAM says.
async fn run_tui(backend: &Backend, resume: bool) -> Result<()> {
    let (to_agent, from_ui) = tokio::sync::mpsc::channel::<tui::UiCommand>(32);
    let (to_ui, from_agent) = tokio::sync::mpsc::unbounded_channel::<tui::AgentEvent>();
    let agent = tokio::spawn(run_agent(backend.clone(), to_ui, from_ui, resume));

    let result = {
        let mut terminal = ratatui::init();
        // opportunistic: wheel scrolling, and Shift+Enter where supported
        tui::enable_input_extras();
        let mut ui = tui::Tui::new(&backend.model);
        let r = ui.run(&mut terminal, to_agent, from_agent).await;
        tui::disable_input_extras(); // before restore: don't leak the modes to the shell
        ratatui::restore(); // even on error, don't leave the terminal raw
        r
    };
    result?;
    // UI quit (Ctrl-D) also set the interrupt flag, so a mid-turn agent stops
    // at the next safe point and returns quickly. Join it, then exit hard:
    // dropping the tokio runtime after a TUI session can hang on crossterm's
    // background tty-reader thread (observed in a pty with no real terminal;
    // the terminal is restored and the agent already saved completed turns,
    // so skipping destructors is safe).
    let _ = agent.await;
    std::process::exit(0);
    Ok(())
}

/// Repaint a resumed conversation into the TUI pane (a no-op on stdio, where
/// `Output::chat` does nothing — the REPL's byte-exact output is what the eval
/// harness asserts on).
///
/// Lossy on purpose: user/assistant text, tool calls and tool results, but no
/// thinking blocks. Results are folded to two rows like the live pane, so the
/// resumed view matches what you were looking at before you quit (a resumed
/// pane that silently shows *less* is how bug-track #7 happened).
fn replay(messages: &[Value], provider: Provider, out: &Output) {
    let kind_of = |role: &str| match role {
        "user" => tui::ChatLineKind::User,
        _ => tui::ChatLineKind::Assistant,
    };
    let tool_line = |name: &str, input: &Value| format!("[tool] {name} {input}");
    for m in messages {
        match provider {
            Provider::Anthropic => {
                let kind = kind_of(m["role"].as_str().unwrap_or(""));
                match &m["content"] {
                    Value::String(s) => out.chat(kind, s),
                    Value::Array(blocks) => {
                        for b in blocks {
                            match b["type"].as_str() {
                                Some("text") => out.chat(kind, b["text"].as_str().unwrap_or("")),
                                Some("tool_use") => out.chat(
                                    tui::ChatLineKind::Tool,
                                    &tool_line(b["name"].as_str().unwrap_or(""), &b["input"]),
                                ),
                                // content is a string for our own results, but
                                // the API also allows a block array
                                Some("tool_result") => out.tool_result(
                                    b["content"]
                                        .as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| b["content"].to_string())
                                        .as_str(),
                                ),
                                _ => {} // thinking: skipped, see fn doc
                            }
                        }
                    }
                    _ => {}
                }
            }
            // Responses API items: a message carries input_text/output_text
            // parts; function_call/reasoning are top-level items of their own
            Provider::OpenAI => match m["type"].as_str() {
                Some("message") | None => {
                    let kind = kind_of(m["role"].as_str().unwrap_or(""));
                    for c in m["content"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        if let Some(t) = c["text"].as_str() {
                            out.chat(kind, t);
                        }
                    }
                }
                Some("function_call") => {
                    let args: Value = serde_json::from_str(m["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or_else(|_| json!({}));
                    out.chat(
                        tui::ChatLineKind::Tool,
                        &tool_line(m["name"].as_str().unwrap_or(""), &args),
                    );
                }
                Some("function_call_output") => out.tool_result(m["output"].as_str().unwrap_or("")),
                _ => {}
            },
        }
    }
}

/// Agent side of the TUI: owns session + ReAct loop. Waits for user messages,
/// runs turns; messages arriving mid-turn are queued (pending) and processed
/// in order after the current turn. Stop outranks everything: it interrupts
/// the running turn at the next safe point (via request_stop → INTERRUPTED)
/// and clears the pending queue ("stop means stop").
async fn run_agent(
    backend: Backend,
    to_ui: tokio::sync::mpsc::UnboundedSender<tui::AgentEvent>,
    mut from_ui: tokio::sync::mpsc::Receiver<tui::UiCommand>,
    resume: bool,
) -> Result<()> {
    let out = Output::Tui(to_ui);
    let store = SessionStore::default();
    let provider_str = backend.provider.as_str();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let mut session = if resume {
        match store.load(&cwd, provider_str, &backend.model)? {
            Some(sf) => {
                out.status(&format!(
                    "[session] resumed {} — {} messages, {} tokens",
                    sf.uuid,
                    sf.messages.len(),
                    sf.session_tokens
                ));
                // paint the history: an empty pane on -c reads as a brand new
                // chat, so you type a first message at a model that already
                // has the whole conversation in context (reported 2026-08-08)
                replay(&sf.messages, backend.provider, &out);
                out.status("─── resumed above · new messages below ───");
                out.tokens(0, sf.session_tokens); // status bar starts from the loaded total
                sf
            }
            None => {
                out.status("[session] nothing to resume here");
                let sf = store.create();
                out.status(&format!("[session] new {}", sf.uuid));
                sf
            }
        }
    } else {
        let sf = store.create();
        // was unconditional: `-c` printed "resumed <uuid>" and "new <uuid>"
        // for the *same* uuid, which reads as nonsense
        out.status(&format!("[session] new {}", sf.uuid));
        sf
    };

    let mut pending: Vec<String> = Vec::new();
    let mut stop_requested = false;
    loop {
        // block for the first instruction; nothing running yet
        match from_ui.recv().await {
            None | Some(tui::UiCommand::Quit) => break,
            Some(tui::UiCommand::Stop) => continue, // no turn running: nothing to stop
            Some(tui::UiCommand::Message(t)) => pending.push(t),
        }
        // drain whatever piled up while we were waiting (e.g. typed during a turn)
        while let Ok(cmd) = from_ui.try_recv() {
            match cmd {
                tui::UiCommand::Message(t) => pending.push(t),
                tui::UiCommand::Stop => stop_requested = true,
                tui::UiCommand::Quit => return Ok(()),
            }
        }

        while !pending.is_empty() {
            if stop_requested {
                pending.clear();
                stop_requested = false;
                break;
            }
            let text = pending.remove(0);
            INTERRUPTED.store(false, Ordering::SeqCst); // stale interrupt must not kill the new turn

            // user turn — OpenAI uses the Responses-API item shape; Anthropic keeps
            // plain role/content strings. Both are the provider's native format.
            let user_item = match backend.provider {
                Provider::Anthropic => json!({ "role": "user", "content": text }),
                Provider::OpenAI => json!({
                    "type": "message",
                    "role": "user",
                    "content": [ { "type": "input_text", "text": text } ],
                }),
            };
            session.messages.push(user_item);

            out.busy(true);
            let turn_tokens = run_turn(&backend, &mut session, &out, &cwd).await;
            out.busy(false);
            session.session_tokens += turn_tokens;
            out.tokens(turn_tokens, session.session_tokens);
            // persist after each completed turn (crash-safe)
            if let Err(e) = store.save(&cwd, provider_str, &backend.model, &session) {
                out.error(&format!("[session] save failed: {e:#}"));
            }

            if interrupted() {
                // user stopped mid-turn: "stop means stop" — drop the rest of
                // the queue (messages stay visible in the pane)
                pending.clear();
                stop_requested = false;
                break;
            }
        }
    }
    Ok(())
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
/// Run one user turn (the ReAct loop) on `session`; returns tokens used.
/// Shared by the REPL (Output::Stdio — byte-identical output, the pty eval
/// harness depends on it) and the TUI (Output::Tui — lines go to the chat
/// pane). `cwd` is needed to reload the system prompt each iteration.
async fn run_turn(backend: &Backend, session: &mut SessionFile, out: &Output, cwd: &str) -> u64 {
    let mut turn_tokens: u64 = 0;
    loop {
        // System prompt is re-loaded each iteration: two tiny file reads,
        // and edits to SOUL.md / AGENTS.md apply on the next turn.
        let system = prompt::SystemPrompt::load(Path::new(cwd)).render();
        let call = async {
            match backend.provider {
                Provider::Anthropic => {
                    backend
                        .call_anthropic(&session.messages, &system, out)
                        .await
                }
                Provider::OpenAI => backend.call_openai(&session.messages, &system, out).await,
            }
        };
        let resp = tokio::select! {
            r = call => r,
            // dropping the in-flight future aborts the request/stream;
            // nothing was pushed to history yet, so breaking is safe
            _ = interruption() => {
                out.status("[interrupt] turn aborted");
                break;
            }
        };
        // an API failure aborts the turn, not the session: history ends on a
        // user item (input or tool results) either way, so the next call is valid
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                out.error(&format!("{e:#}"));
                break;
            }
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
                            exec_tool(block["name"].as_str().unwrap_or(""), &block["input"], out);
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
                            exec_tool(item["name"].as_str().unwrap_or(""), &input, out);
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
        if interrupted() {
            out.status("[interrupt] turn aborted");
            break;
        }
    }
    turn_tokens
}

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
                let sf = store.create();
                println!("[session] new {}", sf.uuid);
                sf
            }
        }
    } else {
        let sf = store.create();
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
                    session = store.create();
                    println!("[session] new {}", session.uuid);
                }
                "/tokens" => println!("[tokens] session {}", session.session_tokens),
                "/help" => println!("commands: /new  /tokens  /help   (ctrl-d quits)"),
                other => println!("unknown command: {other}  (try /help)"),
            }
            continue;
        }
        let _ = rl.add_history_entry(line.as_str());
        INTERRUPTED.store(false, Ordering::SeqCst); // stale interrupt must not kill the new turn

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
        let turn_tokens = run_turn(backend, &mut session, &Output::Stdio, &cwd).await;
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
            max_tokens: 32768,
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

        // Anthropic: thinking budget stacked ON TOP of the answer budget
        let b = test_backend(Provider::Anthropic, Some(ThinkingEffort::Low));
        let body = b.anthropic_body(&[], "sys");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 2048);
        assert_eq!(body["max_tokens"], 32768 + 2048);
        assert!(body.get("reasoning").is_none());

        // no thinking: answer budget used as-is
        let b = test_backend(Provider::Anthropic, None);
        assert_eq!(b.anthropic_body(&[], "sys")["max_tokens"], 32768);
        let b = test_backend(Provider::OpenAI, None);
        assert_eq!(b.openai_body(&[], "sys")["max_output_tokens"], 32768);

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

        // mixed newline styles: the EARLIER boundary wins (LF event before CRLF event)
        let mixed = b"data: a\n\ndata: b\r\n\r\n";
        assert_eq!(find_sse_end(mixed), Some(9)); // after "data: a\n\n"
    }

    #[test]
    fn stream_states_tolerate_gateway_noise() {
        // non-JSON data (keep-alives, [DONE]) must not kill either stream
        let mut st = AnthropicStreamState::default();
        st.handle("", "[DONE]", &Output::Stdio).unwrap();
        let mut st = OpenaiStreamState::default();
        st.handle("", "[DONE]", &Output::Stdio).unwrap();

        // response.incomplete (max_output_tokens hit) is a terminal state
        let mut st = OpenaiStreamState::default();
        st.handle(
            "response.incomplete",
            &json!({"response": {"id": "r2", "output": []}}).to_string(),
            &Output::Stdio,
        )
        .unwrap();
        assert_eq!(st.finish().unwrap()["id"], "r2");
    }

    #[test]
    fn bash_timeout_kills_process_tree() {
        let out = run_bash("sleep 30", Duration::from_millis(200)).unwrap();
        assert!(out.starts_with("(killed: timeout"), "{out}");
        // fast command unaffected
        assert_eq!(
            run_bash("echo ok", Duration::from_secs(5)).unwrap().trim(),
            "ok"
        );
    }

    #[test]
    fn bash_grandchild_holding_pipe_does_not_hang() {
        // sh exits immediately but `sleep 30 &` keeps stdout open; run_bash
        // must kill the group and return quickly, not hang on the reader
        // joins. Pre-fix this hung for the full sleep (bug-1.md: `script`
        // held both pipes after sh exited, freezing the session).
        let start = std::time::Instant::now();
        let out = run_bash("sleep 30 & echo done", Duration::from_secs(5)).unwrap();
        assert!(out.contains("done"), "{out}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "run_bash hung on grandchild-held pipe: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn bash_escaped_grandchild_still_returns_output() {
        // A setsid'd grandchild survives the group kill and keeps the pipe
        // open, so the reader must be abandoned at the deadline — but the
        // bytes it already read must still come back. Pre-fix the detach
        // dropped the thread's buffer and the tool reported *nothing* for a
        // command that had printed its full output (bug-2.md follow-up).
        let start = std::time::Instant::now();
        let out = run_bash(
            "python3 -c 'import os,time; os.setsid(); time.sleep(20)' & echo done",
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(out.contains("done"), "output lost on detach: {out:?}");
        assert!(
            start.elapsed() < Duration::from_secs(9),
            "reader detach not bounded: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn replay_recaps_both_wire_formats() {
        use tui::ChatLineKind::*;
        fn drain(msgs: &[Value], p: Provider) -> Vec<(tui::ChatLineKind, String)> {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            replay(msgs, p, &Output::Tui(tx));
            let mut got = Vec::new();
            while let Ok(tui::AgentEvent::Chat(k, t)) = rx.try_recv() {
                got.push((k, t));
            }
            got
        }
        // Responses API: items are flat; only reasoning is dropped
        assert_eq!(
            drain(
                &[
                    json!({"type": "message", "role": "user",
                           "content": [{"type": "input_text", "text": "hi"}]}),
                    json!({"type": "reasoning", "summary": []}),
                    json!({"type": "function_call", "name": "bash",
                           "arguments": "{\"command\":\"ls\"}"}),
                    json!({"type": "function_call_output", "call_id": "1", "output": "a\nb"}),
                    json!({"type": "message", "role": "assistant",
                           "content": [{"type": "output_text", "text": "done"}]}),
                ],
                Provider::OpenAI
            ),
            vec![
                (User, "hi".into()),
                (Tool, "[tool] bash {\"command\":\"ls\"}".into()),
                (ToolResult, "a\nb".into()),
                (Assistant, "done".into()),
            ]
        );
        // Anthropic: content is a plain string or a block array
        assert_eq!(
            drain(
                &[
                    json!({"role": "user", "content": "hi"}),
                    json!({"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "hmm", "signature": "s"},
                        {"type": "text", "text": "done"},
                        {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}},
                    ]}),
                    json!({"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "t1", "content": "a\nb"},
                    ]}),
                ],
                Provider::Anthropic
            ),
            vec![
                (User, "hi".into()),
                (Assistant, "done".into()),
                (Tool, "[tool] bash {\"command\":\"ls\"}".into()),
                (ToolResult, "a\nb".into()),
            ]
        );
    }

    #[test]
    fn dotenv_value_parsing() {
        assert_eq!(dotenv_value("sk-abc # personal key"), "sk-abc");
        assert_eq!(
            dotenv_value("\"value with # inside\""),
            "value with # inside"
        );
        assert_eq!(dotenv_value(" plain "), "plain");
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
            st.handle(ev, &data.to_string(), &Output::Stdio).unwrap();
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
            st.handle(ev, &data.to_string(), &Output::Stdio).unwrap();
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
    fn search_tool_fd_rg() {
        // fd/rg are a hard requirement of this tool; skip where absent.
        let fd_ok = std::process::Command::new("fd")
            .arg("--version")
            .output()
            .is_ok();
        let rg_ok = std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_ok();
        if !(fd_ok && rg_ok) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("mate_search_test_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("hello.rs"), "fn hello() {}\n").unwrap();
        std::fs::write(dir.join("sub/lib.rs"), "pub fn lib() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "hello world\n").unwrap();
        let p = dir.to_str().unwrap();

        // files mode: glob + substring + glob-prefix (hello* -> hello.rs)
        let out = run_search("files", "*.rs", p, false).unwrap();
        assert!(out.contains("hello.rs") && out.contains("lib.rs"), "{out}");
        let out = run_search("files", "hello", p, false).unwrap();
        assert!(out.contains("hello.rs") && !out.contains("lib.rs"), "{out}");
        let out = run_search("files", "hello*", p, false).unwrap();
        assert!(out.contains("hello.rs") && !out.contains("lib.rs"), "{out}");

        // content mode: line-numbered matches
        let out = run_search("content", "fn hello", p, false).unwrap();
        assert!(out.contains("hello.rs:1"), "{out}");
        let out = run_search("content", "pub fn lib", p, false).unwrap();
        assert!(out.contains("lib.rs:1"), "{out}");

        // no match -> "(no matches)" (exit 1, not an error)
        assert_eq!(
            run_search("content", "zzz_nothing", p, false).unwrap(),
            "(no matches)"
        );

        // bad mode / bad path -> errors
        assert!(run_search("wat", "x", p, false).is_err());
        assert!(run_search("files", "x", "/nonexistent_path_xyz", false).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn session_store_roundtrip() {
        let root = std::env::temp_dir().join(format!("mate_test_{}", std::process::id()));
        let store = SessionStore { root: root.clone() };

        // create is in-memory only — nothing on disk until the first save
        let cwd = "/tmp/work";
        let mut sf = store.create();
        assert!(!store.session_dir(&sf.uuid).exists());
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
        let newer = store.create();
        store.save(cwd, "openai", "m", &newer).unwrap();
        let resumed = store.load(cwd, "openai", "m").unwrap().expect("resumed");
        assert_eq!(resumed.uuid, newer.uuid);

        std::fs::remove_dir_all(&root).ok();
    }
}
