//! Layered system prompt — see backlog "System prompt 工程".
//!
//! Three *orthogonal* dimensions, not a precedence chain — they answer
//! different questions and do not override each other:
//!
//! ```
//!   L0  Kernel   — built-in operating rules. How Mate operates the machine:
//!                  tool discipline, output habits. Always present.
//!   L1  SOUL     — ~/.mate/SOUL.md: persona. Who Mate is, values, tone.
//!   L2  Project  — AGENTS.md (preferred) or CLAUDE.md in cwd: how to work in
//!                  this repository — conventions, commands, architecture.
//! ```
//!
//! A project norm (L2) does not override persona (L1); a persona trait does
//! not override a project rule. They are read together as separate sections.
//! If they *appear* to conflict, surface the contradiction for the user to
//! decide rather than silently resolving it by ordering.
//!
//! Rendering order is kernel → soul → project so the prompt reads from
//! general operating rules down to repo specifics. Each section carries a
//! header naming its source file so the model can trace where a rule came
//! from.
//!
//! Files are re-read on every request build: they are tiny (a couple of stat +
//! read calls, microseconds), and this makes edits take effect on the next
//! turn — no caching, no stale-context surprise.

use std::path::{Path, PathBuf};

/// L0 — built-in operating rules. Kept deliberately small and operational;
/// identity/tone live in SOUL.md, project specifics in AGENTS.md.
pub const KERNEL: &str = "You are Mate, a personal agent running on the user's machine. \
You can read/write files and run shell commands. Use tools when needed and report results concisely.

Operating rules:
- Ground claims about the user's machine in tool output; never guess filesystem state.
- Read before you write: check existing structure before modifying code.
- Each bash call is a fresh shell — `cd` does not persist. Use absolute paths or re-`cd` per call.
- On tool failure, read the error, fix the root cause, retry. Do not blindly retry the same call more than twice.
- Never silently drop context. If something is lost or unclear, say so.";

/// A single loaded layer (source file + content).
pub struct Layer {
    pub path: PathBuf,
    pub content: String,
}

pub struct SystemPrompt {
    pub soul: Option<Layer>,
    pub project: Option<Layer>,
    /// Pre-rendered memory index (name + one-line summary per memory) —
    /// bodies stay on disk and are read_file'd on demand.
    pub memory: Option<String>,
}

impl SystemPrompt {
    /// Load all disk-backed layers for `cwd`, using $HOME for SOUL.
    pub fn load(cwd: &Path) -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        Self::load_with_home(cwd, Path::new(&home))
    }

    /// Testable variant: SOUL root is injected instead of read from $HOME.
    pub fn load_with_home(cwd: &Path, home: &Path) -> Self {
        let soul = read_layer(&home.join(".mate").join("SOUL.md"));
        let project = project_layer(cwd);
        let memory = crate::memory::render_index(home, cwd);
        Self {
            soul,
            project,
            memory,
        }
    }

    /// Render the full prompt: kernel at top, then SOUL, then project.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("# Core — Mate kernel (built-in, always active)\n\n");
        out.push_str(KERNEL.trim());
        if let Some(l) = &self.soul {
            out.push_str("\n\n# SOUL — global (");
            out.push_str(&l.path.display().to_string());
            out.push_str(")\n\n");
            out.push_str(l.content.trim());
        }
        if let Some(l) = &self.project {
            out.push_str("\n\n# Project — ");
            out.push_str(&l.path.display().to_string());
            out.push_str("\n\n");
            out.push_str(l.content.trim());
        }
        if let Some(m) = &self.memory {
            out.push_str("\n\n# Memory — auto-loaded index (~/.mate/memory)\n\n");
            out.push_str(
                "Each entry is `name (path): summary`. read_file the path when a memory \
                 is relevant. Save new durable facts with the memory_write tool.\n\n",
            );
            out.push_str(m.trim());
        }
        out
    }
}

/// Read a layer file; missing/empty files are skipped silently, unreadable
/// files warn and are skipped (a broken file must not kill the session).
fn read_layer(path: &Path) -> Option<Layer> {
    match std::fs::read_to_string(path) {
        Ok(content) if !content.trim().is_empty() => Some(Layer {
            path: path.to_path_buf(),
            content,
        }),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            eprintln!("[prompt] warning: could not read {}: {e}", path.display());
            None
        }
    }
}

/// L2 selection: if both exist, use AGENTS.md (the cross-tool standard);
/// otherwise fall back to CLAUDE.md (Claude Code convention). Both carry
/// project instructions; this is a file-selection rule, not a layer conflict.
fn project_layer(cwd: &Path) -> Option<Layer> {
    if let Some(l) = read_layer(&cwd.join("AGENTS.md")) {
        return Some(l);
    }
    read_layer(&cwd.join("CLAUDE.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "mate_prompt_test_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn renders_kernel_when_no_files() {
        let dir = tmpdir();
        std::fs::create_dir_all(&dir).unwrap();
        let home = tmpdir();
        let p = SystemPrompt::load_with_home(&dir, &home);
        let rendered = p.render();
        assert!(rendered.contains("# Core"));
        assert!(rendered.contains("Operating rules"));
        assert!(!rendered.contains("# SOUL"));
        assert!(!rendered.contains("# Project"));
        assert!(p.soul.is_none());
        assert!(p.project.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_agrees_agents_over_claude() {
        let dir = tmpdir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "build with cargo build").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "claude only").unwrap();
        let p = SystemPrompt::load_with_home(&dir, &dir);
        let rendered = p.render();
        assert!(rendered.contains("AGENTS.md"));
        assert!(rendered.contains("build with cargo build"));
        assert!(!rendered.contains("claude only"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_falls_back_to_claude() {
        let dir = tmpdir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "claude only").unwrap();
        let p = SystemPrompt::load_with_home(&dir, &dir);
        assert!(p.render().contains("claude only"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Manual diagnostic: `cargo test -- --ignored --nocapture` prints the
    /// real assembled prompt for the current cwd + HOME. Not part of CI.
    #[test]
    #[ignore]
    fn debug_render_real_layers() {
        let cwd = std::env::current_dir().unwrap();
        let p = SystemPrompt::load(&cwd);
        println!("{}", p.render());
    }

    #[test]
    fn empty_agents_skipped_so_claude_selected() {
        let dir = tmpdir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "   ").unwrap(); // whitespace = empty
        std::fs::write(dir.join("CLAUDE.md"), "claude only").unwrap();
        let p = SystemPrompt::load_with_home(&dir, &dir);
        assert!(p.render().contains("claude only"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
