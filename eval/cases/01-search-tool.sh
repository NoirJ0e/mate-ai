# Case 01 — 工具采用：模型被指示用 search 工具，必须真的调用 search。
# 背景（backlog "工具重试语义" 副产品）：模型被明确指示用 search 却改用
# bash ls，工具采用不稳定。本 case 回归追踪这一点。
# 期望：stderr 出现 [tool] search（eprintln!("[tool] {name} {input}")）。
CASE_NAME="01-search-tool"
CASE_DESC="指示模型用 search 工具找符号，判定 stderr 出现 [tool] search"
CASE_PROMPT='Use the "search" tool with mode=content — do NOT use the bash tool — to find where the Rust function `interrupted()` is defined in this repository. Report the file and line number you found.'

CASE_PASS() {
  # $1 = stdout file（最终答案）, $2 = stderr file（[tool] 日志/thinking）
  grep -q "\[tool\] search" "$2"
}
