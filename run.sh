#!/usr/bin/env bash
# Launch Mate inside a persistent tmux session so it survives terminal closes.
#   ./run.sh          -> start/restart mate in tmux session "mate-agent"
#   MATE_TMUX_SESSION=foo ./run.sh -> use a custom session name
set -euo pipefail
cd "$(dirname "$0")"

cargo build >/dev/null

SESSION="${MATE_TMUX_SESSION:-mate-agent}"
if tmux has-session -t "$SESSION" 2>/dev/null; then
  # restart the agent inside the existing session
  tmux send-keys -t "$SESSION" C-c || true
  sleep 0.5
  tmux send-keys -t "$SESSION" "./target/debug/mate" Enter
  echo "restarted mate in tmux session '$SESSION'"
else
  tmux new-session -d -s "$SESSION" "./target/debug/mate"
  echo "started mate in new tmux session '$SESSION'"
fi
echo "attach:  tmux attach -t $SESSION"
echo "detach:  Ctrl-b d"
echo "logs:    tmux capture-pane -t $SESSION -p"
