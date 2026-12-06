//! Persistent memory — one .md file per durable fact.
//!
//! Location (never inside the repo — zero pollution, no gitignore dance):
//!
//!   ~/.mate/memory/
//!     global/                    # applies everywhere
//!     projects/<slug>/           # applies to one project
//!
//! `<slug>` is the project's *identity path* — the git toplevel when cwd is in
//! a repo, else cwd itself — with path separators turned into `-`. Keying on
//! git root (not literal pwd) means an agent launched anywhere inside the repo
//! hits the same memory.
//!
//! File format: first line = one-line summary; rest = body. Only the summary
//! index is auto-loaded into the system prompt; bodies are read on demand via
//! read_file (progressive disclosure — memory count doesn't bloat context).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub fn project_root(cwd: &Path) -> PathBuf {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    if let Ok(o) = out
        && o.status.success()
    {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    cwd.to_path_buf()
}

fn slug(root: &Path) -> String {
    root.to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '\\' { '-' } else { c })
        .collect()
}

fn memory_dir(home: &Path, cwd: &Path, scope: &str) -> Result<PathBuf> {
    let base = home.join(".mate").join("memory");
    Ok(match scope {
        "global" => base.join("global"),
        "project" => base.join("projects").join(slug(&project_root(cwd))),
        s => bail!("unknown memory scope: {s} (project|global)"),
    })
}

/// Write (create or overwrite) one memory. `name` is the model's input —
/// a trust boundary: restrict to a filename-safe charset, no path traversal.
pub fn write(home: &Path, cwd: &Path, scope: &str, name: &str, content: &str) -> Result<String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        bail!("memory name must be kebab-case [a-z0-9-_], got {name:?}");
    }
    if content.trim().is_empty() {
        bail!("memory content is empty");
    }
    let dir = memory_dir(home, cwd, scope)?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.md"));
    let existed = path.exists();
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
    Ok(format!(
        "{} {} memory: {}",
        if existed { "updated" } else { "created" },
        scope,
        path.display()
    ))
}

/// One scope's index: `- name (path): summary` per memory, sorted by name.
fn index(home: &Path, cwd: &Path, scope: &str) -> Option<String> {
    let dir = memory_dir(home, cwd, scope).ok()?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    files.sort();
    let mut out = String::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let summary = text
            .lines()
            .map(|l| l.trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        out.push_str(&format!("- {name} ({}): {summary}\n", path.display()));
    }
    (!out.is_empty()).then_some(out)
}

/// Both scopes rendered for the system prompt; None when no memories exist.
pub fn render_index(home: &Path, cwd: &Path) -> Option<String> {
    let mut out = String::new();
    for scope in ["global", "project"] {
        if let Some(idx) = index(home, cwd, scope) {
            out.push_str(&format!("## {scope}\n{idx}"));
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mate_memory_{tag}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn write_index_roundtrip() {
        let (home, cwd) = (tmp("home"), tmp("cwd"));

        // nothing yet
        assert!(render_index(&home, &cwd).is_none());

        // create → index shows first line as summary, path included
        let msg = write(
            &home,
            &cwd,
            "project",
            "user-likes-rust",
            "用户偏好 Rust\n\n细节…",
        )
        .unwrap();
        assert!(msg.starts_with("created"), "{msg}");
        let idx = render_index(&home, &cwd).unwrap();
        assert!(idx.contains("## project"));
        assert!(idx.contains("user-likes-rust"));
        assert!(idx.contains("用户偏好 Rust"));
        assert!(!idx.contains("细节"));

        // overwrite → updated
        let msg = write(&home, &cwd, "project", "user-likes-rust", "v2").unwrap();
        assert!(msg.starts_with("updated"), "{msg}");

        // global scope renders as its own section
        write(&home, &cwd, "global", "g1", "global fact").unwrap();
        let idx = render_index(&home, &cwd).unwrap();
        assert!(idx.contains("## global") && idx.contains("global fact"));

        // markdown heading stripped from summary
        write(&home, &cwd, "project", "h", "# Heading summary\nbody").unwrap();
        assert!(render_index(&home, &cwd).unwrap().contains("h ("));

        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&cwd).ok();
    }

    #[test]
    fn name_is_a_trust_boundary() {
        let (home, cwd) = (tmp("home2"), tmp("cwd2"));
        for bad in ["../evil", "a/b", "Name", "", "a b", "名"] {
            assert!(write(&home, &cwd, "project", bad, "x").is_err(), "{bad:?}");
        }
        assert!(write(&home, &cwd, "wat", "ok-name", "x").is_err()); // bad scope
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&cwd).ok();
    }
}
