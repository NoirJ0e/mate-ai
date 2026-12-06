# Mate

A personal coding / terminal agent, written from scratch in Rust: one binary, a hand-rolled ReAct loop, no agent framework. I built it to see where an agent harness actually breaks, and I use it myself. It is not a hosted product.

## What it does

- **ReAct loop** over a small tool set: `bash`, `read_file`, `write_file`, `search` (fd / ripgrep) and `memory_write`. It keeps going until the model stops calling tools.
- **Two providers:** the Anthropic Messages API and OpenAI-compatible Responses APIs, with SSE streaming. Thinking or reasoning output streams to stderr and the answer to stdout.
- **Layered system prompt:** a built-in kernel, then a global persona (`~/.mate/SOUL.md`), then the project's `AGENTS.md` (falling back to `CLAUDE.md`). All three files are re-read on every request.
- **File-based memory:** one markdown file per memory, scoped per project (by git root) or global. Only an index goes into the prompt; the model reads the full file when it needs it.
- **Sessions:** persisted per UUID with atomic writes. `mate -c` resumes the latest session for the current directory. Ctrl-C aborts a turn at the next safe point.
- **TUI** (`--tui`, ratatui) alongside the plain REPL.

## Failure handling

- 429 / 5xx responses get exponential backoff, up to 3 attempts.
- Tool output is capped at 30 KB. Bash commands have a hard timeout, and the whole process group is killed afterwards so a stray grandchild can't hang the reader. There is a regression test for this.
- Token usage is counted per turn and per session, with a warning when a response comes back incomplete.
- **Tool errors are not retried by the harness, on purpose.** The error is fed back to the model, which decides whether a retry makes sense. Real-model tests showed it handling bad paths and missing files correctly, while a blind harness retry would just spend a call. The reasoning is in [backlog.md](backlog.md).

## Evaluation

`eval/run.sh` runs each case in `eval/cases/` against a real LLM. It drives the actual binary through a pty and greps the output. The current cases cover tool adoption, self-healing after a tool error, and exit-code reporting. It is a small seed set that is still growing.

## Run it

```sh
cp .env.example .env   # set MATE_PROVIDER and an API key
cargo build --release
./target/release/mate          # REPL
./target/release/mate --tui    # TUI
./target/release/mate -c       # resume the latest session in this directory
cargo test
```

See `.env.example` for model, base URL, thinking effort and token budget options.

## Notes

`backlog.md` records what is done, what is next, and what is deliberately out of scope. `bug-track.md` keeps incident write-ups (root cause, fix, regression test). Both are partly in Chinese.

Known gaps: tools run with no sandbox or approval step, so only use it on a machine and in directories you trust. Anthropic prompt caching (`cache_control`) is not implemented yet.
