#!/usr/bin/env bash
# eval/run.sh — Evaluation harness：逐个跑 eval/cases/*.sh，每个 case 是一次
# 真实 LLM 调用（慢）。单个 case 失败不中断其余。
#
# 驱动方式 —— 为什么不是裸 `printf "$p" | cargo run`：
#   mate 的 REPL 用 rustyline（raw-mode，需要 tty）。实测裸管道下 rustyline
#   拿不到行、进程立即 Eof 退出（14ms），提示词被丢弃。所以用 script(1) 给
#   mate 分配一个 pty（macOS 内建），提示词经管道喂进 pty。
#   退出方式 —— 为什么发 ctrl-d 而不是靠管道 EOF（教训，2026-08-08）：
#   管道 EOF 会经 script(1) 关闭 pty master，slave 读到的是 EIO/HUP 而不是
#   干净的 read 0，行为依赖 script(1)/终端实现，与 mate 自己的 "ctrl-d to quit"
#   不等价、不可移植。所以走 mate 设计好的退出路径：提示词后 sleep 5s 保持
#   stdin 打开——这期间 \004 字节只在 pty 输入队列里排队，turn 进行中没人读
#   stdin、无害；turn 结束 mate 回到提示符，rustyline 在空行上读到 ctrl-d →
#   干净退出。若 turn 慢于 5s 也无妨（字节继续排队等回到提示符）。
#   外层 timeout 仍兜底（mate 万一不退出 → rc=124 → FAIL timeout）。
#
# 流分离：mate 的 stderr（[tool] 日志 / thinking）经 sh -c 重定向到文件，
# 避免 pty 控制序列污染；stdout（最终答案）走 pty，grep 目标文本即可。
set -uo pipefail
cd "$(dirname "$0")/.."

echo "== build"
cargo build --quiet || { echo "build failed"; exit 1; }

OUT_DIR="$(pwd)/eval/out"
mkdir -p "$OUT_DIR"

PASS=0; FAIL=0
FAILED=()

for case in eval/cases/*.sh; do
  # CASE_FILTER=01-search-tool 只跑单个 case（前缀匹配文件名）
  if [ -n "${CASE_FILTER:-}" ] && [[ "$(basename "$case")" != ${CASE_FILTER}* ]]; then
    continue
  fi
  # shellcheck source=/dev/null
  . "$case"

  OUT="$OUT_DIR/${CASE_NAME}.out"
  ERR="$OUT_DIR/${CASE_NAME}.err"
  COMB="$OUT_DIR/${CASE_NAME}.combined"
  rm -f "$OUT" "$ERR" "$COMB"

  echo ""
  echo "== case ${CASE_NAME}: ${CASE_DESC}"
  echo "   prompt: ${CASE_PROMPT}"

  # 提示词 → pty；sleep 保持 stdin 打开；\004 = ctrl-d，mate 回到提示符时干净退出。
  # trap '' PIPE + || true：mate 提前退出（如 panic）时 printf 写 EPIPE，忽略
  # SIGPIPE 避免把 rc 污染成 141（panic/timeout 判定看 $rc 和输出文本）。
  ( trap '' PIPE; printf '%s\n' "$CASE_PROMPT"; sleep 5; printf '\004' || true ) \
    | timeout "${CASE_TIMEOUT:-180}" script -q /dev/null \
        sh -c "cargo run --quiet 2>\"$ERR\"" >"$OUT"
  rc=$?

  cat "$OUT" "$ERR" > "$COMB"

  # 任何 case 出现 panic 一律 FAIL（与判定函数无关的硬性检查）
  if grep -q "panicked" "$COMB"; then
    echo "   FAIL (panic in output)"
    FAIL=$((FAIL+1)); FAILED+=("$CASE_NAME (panic)")
    continue
  fi
  if [ "$rc" -eq 124 ]; then
    echo "   FAIL (timeout after ${CASE_TIMEOUT:-180}s)"
    FAIL=$((FAIL+1)); FAILED+=("$CASE_NAME (timeout)")
    continue
  fi

  if CASE_PASS "$OUT" "$ERR"; then
    echo "   PASS"
    PASS=$((PASS+1))
  else
    echo "   FAIL (assertion not met — see $OUT / $ERR)"
    FAIL=$((FAIL+1)); FAILED+=("$CASE_NAME (assertion)")
  fi

  # 清理本次 eval 产生的 session（避免污染 mate -c 的恢复列表）
  uuid="$(grep -oE '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}' "$OUT" | head -1 || true)"
  if [ -n "${uuid:-}" ]; then
    rm -rf "${HOME}/.mate/sessions/${uuid}" 2>/dev/null || true
  fi
done

echo ""
echo "== summary: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  printf '   failed: %s\n' "${FAILED[@]}"
  exit 1
fi
