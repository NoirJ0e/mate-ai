# Case 03 — bash 工具错误路径：跑一个必然失败的命令，模型必须复述 exit code。
# bash 工具对非零退出会在输出前加 "(exit N)"（见 run_bash），模型应读到并复述。
# 期望：最终答案（stdout）包含 exit code 42。
CASE_NAME="03-exit-code"
CASE_DESC="让模型跑必然失败的 bash 命令，判定最终答案复述了 exit code"
CASE_PROMPT='Use the bash tool to run the shell command `exit 42`. Then tell me: what exit code did the command return?'

CASE_PASS() {
  grep -q "42" "$1"
}
