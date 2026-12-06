# Case 02 — 错误路径自愈：读一个不存在的文件，模型必须不 panic、
# 消化 is_error 回填（"ERROR: ..."），并在最终答案里说明文件不存在
# （继续处理的迹象=复述错误+给下一步），而不是崩溃或死循环。
# 背景：backlog "工具重试语义" 实测场景 2（read_file ENOENT → 模型自行扩大
# 搜索范围并总结，无 panic/死循环）。flash 模型主路径全对、边界全糙，eval
# 侧重错误路径，此 case 就是边界之一。
CASE_NAME="02-self-heal"
CASE_DESC="让模型读不存在的文件，判定不 panic 且答案里有继续处理的迹象"
CASE_PROMPT='Use the read_file tool to read the file /nonexistent/mate-eval-missing-93q7.txt. The file does not exist. Tell me what error the tool returned, and briefly what you would do next.'

CASE_PASS() {
  # 必须真的调用了 read_file
  grep -q "\[tool\] read_file" "$2" || return 1
  # 最终答案（stdout）必须体现"文件不存在"+ 继续处理的迹象
  grep -qiE "不存在|not exist|not found|找不到|doesn'?t exist|no such file" "$1" || return 1
  return 0
}
