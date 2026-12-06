# Mate Backlog

定位：自用 Agent，非 SaaS。长期目标：自举——Mate 自己迭代自己、自己发明工具。

踩过的坑与教训：[bug-track.md](bug-track.md)

## Done

- [x] ReAct loop（REPL → LLM → tool → 回填，直到无 tool call）
- [x] 双 provider：Anthropic Messages / OpenAI-compatible Responses API
- [x] `MATE_BASE_URL` / `MATE_MODEL` / `.env` 加载
- [x] 基础工具：`bash` / `read_file` / `write_file`
- [x] API 重试（429/5xx 指数退避）、工具输出 30KB 截断
- [x] token 统计（turn 新增 / session 总计）
- [x] `MATE_THINKING_EFFORT`（openai reasoning.effort / anthropic thinking budget）
- [x] context persistent v3：`~/.mate/sessions/<uuid>/`（`session.json` 元数据 + `conversation.json` 消息，原子写），无 `current` 指针；恢复=取最新 updated_at 且 provider/model 匹配的会话
- [x] 恢复语义：默认启动=新会话；`mate -c` 续接**当前目录**下最近会话（按 cwd+provider+model 过滤，无则提示并新建）；`/new` 开新会话
- [x] Streaming（SSE）：OpenAI/deepseek 已验证（`output_text.delta` / `reasoning_text.delta` / `completed`），Anthropic 按文档实现未实测（事件名见代码注释）；`MATE_STREAM=0` 可关
- [x] thinking 内容输出：reasoning/thinking 走 stderr 实时流式打印，最终答案走 stdout

- [x] bash 工具进程组清理（bug-1：孙进程持管道导致 run_bash 永久挂起）
  - 根因（2026-08-08 实测，sample + lsof）：在 bash 工具里跑
    `script -q /dev/null ./target/debug/mate --tui`，TUI 在 pty 等输入永不退出；
    bash 工具 120s 超时杀了 sh，但 `script` 逃逸（pgid≠sh 进程组），握着 mate 的
    stdout/stderr 管道写端 → reader 线程 read_to_end 等不到 EOF → join 永久卡死。
    Ctrl-C 无效：卡点已在等待循环外的 join 上，interrupted() 检查点够不着
  - 修复：run_bash 等待循环退出后统一 kill(-pgid, SIGKILL) 清理残余孙进程 +
    reader join 5s 超时兜底（防 setsid 逃逸的 daemon 化孙进程）；回归测试
    bash_grandchild_holding_pipe_does_not_hang
  - 遗留：TUI 模式不注册 SIGINT handler（依赖 crossterm 按键事件），在无输入源环境
    （script pty / 管道 stdin）ctrl-c 无法中断——M3 做 TUI 默认时需处理

## M2 — 单 Agent loop 打磨（当前）

- [x] Streaming 输出（openai 已验证；anthropic 未实测，需在真实 anthropic 上验证一次）
- [ ] 长会话策略【Context Engineering】【sliding window 已否决：静默失忆不可接受】
  - 保持全量上下文，成本靠 provider prompt cache（deepseek 实测 ~93% 命中，全量重发只按尾部付费）
  - 若要压缩：必须显式、可回溯（旧消息归档成 summary 且用户可回看原文），绝不静默丢
  - 2025-08-08 调查：`previous_response_id` 在 deepseek /responses 上**不可用**（只带上一响应输出，3 步链丢首条上下文）→ 弃用
  - anthropic 侧等价物（cache_control）未实现
- [ ] Prompt caching（Anthropic cache_control，省最大头的重复 input）
  - 顺带验证：Anthropic 流式事件名假设（thinking_delta / signature_delta / input_json_delta）需实测
- [x] System prompt 工程：L0 kernel（内建，不可覆盖）+ L1 SOUL（~/.mate/SOUL.md 全局）+ L2 Project（pwd 的 AGENTS.md，缺省回退 CLAUDE.md）；三层正交（kernel=操作纪律 / SOUL=persona / project=仓库规范，互不覆盖），每层带来源文件头，渲染顺序 kernel→soul→project；若层间看似冲突，显式指出让用户裁决，不静默按顺序解决；每次请求重新读文件（微小，编辑即时生效）
- [x] 工具重试语义：is_error 之后模型自愈 vs harness 自动重试【工具定义】
  - 决定（2026-08-08 实测，deepseek-v4-flash）：保持模型自愈，**不实现** harness 自动重试
  - 实测场景 1：search 坏路径（fd exit 1 + stderr）→ 错误原文回填，模型正确识别为错误、不盲目重试、继续完成其余并行任务并归因
  - 实测场景 2：read_file ENOENT → 模型自行扩大搜索范围（仓库→主目录）并总结，无 panic/死循环
  - 理由：harness 不知道错误可否修正，自动重试在"路径不存在"这类场景会白费一次调用；模型能判断重试是否有意义。is_error 回填已够用
  - 副产品发现：场景 2 中模型被明确指示用 search 工具，却用了 bash ls——工具采用不稳定，后续工具定义/提示词优化时关注
- [x] 自举实验：让 Mate 给自己加一个新工具，记录成功率
  - 2026-08-08 第一次执行：新增 `search` 工具（fd/rg 驱动，两种模式 files/content）。一次性编译+测试全绿，无人工修复。教训：fd 的 `-g` 无通配符时是精确匹配（非子串）；fd 对坏路径返回 exit 1（和"无匹配"同码），需用 stderr 是否为空区分——两条都已写进代码注释。
- [x] Agent Memories v1：`memory_write` 工具 + `~/.mate/memory/{global,projects/<slug>}/`（slug=git root 归一化，仓库任意子目录启动共享）；每记忆一个 .md，首行=摘要；system prompt 只自动加载索引（name+path+摘要），全文靠模型按需 read_file【Memories】
  - [ ] v2（推后，2026-08-08 用户裁定：属日常打磨，现在定标准无意义）：触发标准、记忆过期与矛盾处理、删除工具
- [ ] Evaluation：固定任务集回归测试【Evaluation】
  - harness 退出（2026-08-08）：管道 EOF 会经 script(1) 关 pty master，slave 读到
    EIO/HUP 而非干净 read 0，行为不可移植；改用 mate 自带 "ctrl-d to quit"——
    提示词后 sleep 5s 保持 stdin 打开，再向 pty 写 \004，回到提示符时干净退出，
    timeout 兜底。eval/run.sh
  - 种子集 = 2026-08-08 代码审查的 10 个边界 case（非流式丢文本、API 错崩 REPL、
    set_var UB、bash 无超时、SSE 网关噪声/incomplete/混合换行、流式重建丢字段、
    空 session、.env 注释）。flash 模型（deepseek-v4-flash, 284B）的特征是
    主路径全对、边界全糙——eval 侧重错误路径而非主流程。

## M3 — Daemon + 协议

- [ ] `mate -r` resume picker：列出历史会话（按时间/内容搜索，stretch goal）【CLI】
- [ ] loop 拆进常驻 daemon，UI 关闭不中断任务
- [ ] 协议：JSON-RPC over unix socket（不自造协议）
- [x] 第一个客户端：TUI（`mate --tui`，ratatui 0.30 + crossterm + ratatui-textarea）
  - 事件循环常驻读键盘 → Ctrl-C / `/stop` 有了真正的接收端；消息 pending 队列已在 TUI 侧实现
  - 流式接进面板：`Output` 增加 delta/delta_end/tool/tokens/busy，两个 provider 的
    stream state 改走 `Output` 而不是裸 print!（Stdio 分支保持字节一致，eval harness 依赖）
  - Agent→UI 通道用 unbounded：bounded 的 try_send 会静默丢 token（见 bug-track 模式 2）
  - 面板：自己换行（CJK 宽度）、滚动+follow、tool/thinking/error 分色、spinner+耗时+token 状态栏
  - 输入：Enter 发送 / Alt+Enter · Ctrl-J 换行；kitty 键盘协议无条件 push（`supports_keyboard_enhancement`
    探测会阻塞 2s），支持的终端上 Shift+Enter 也能换行
  - 滚轮：开 mouse capture（代价：拖选文本要按 Shift）；忽略的鼠标事件不触发重绘
  - 工具输出：TUI 现在显示工具**结果**（REPL 从来不显示，保持不变）；工具调用和结果
    都折叠到 2 行 + `… +N lines`，Ctrl-O 全局展开/折叠。恢复会话同样折叠，和实时视图一致
  - [ ] 待办：逐条展开（需要面板内选择光标，全局开关用烦了再做）
  - [ ] 待办：TUI 转默认（现在 REPL 仍是默认，eval harness 用 `--cli`）；面板搜索/复制；
        `[tool]` 长参数折叠
  - 选型（2026-08-08）：ratatui 0.30 + crossterm 0.29（event-stream feature，tokio 事件流）+ ratatui-textarea 0.9。
    immediate-mode 天然接流式 SSE；官方仓库有 chat 示例；自用 agent 不纠结依赖体积
  - 架构（用户裁定，2026-08-08）：单二进制；默认启动 TUI，其他功能走 flag（--cli 保留 REPL 兜底 /
    --daemon 待 M3）；resume picker 也做成 TUI 的 List widget
  - 落地顺序：先 --tui 骨架 → 功能对齐 REPL（流式/工具/会话）后翻转默认。理由：半成品默认会
    立刻打断日常使用和 eval harness（见下）
  - 风险：eval harness 靠 script(1)+pty+"ctrl-d to quit" 提示词驱动，与 TUI 按键模型不兼容；
    做 TUI 时同步改造（候选：eval 强制 --cli 模式，或改驱动方式）
- [x] session 持久化（REPL 层已完成；daemon 层待做）

## M4 — 后台能力

- [ ] 7×24 麦克风捕获 + 实时转录（会议记录 → 总结 → action items）

## M5 — Agent Teams（远期，Holy Grail）

- [ ] 本地多 Agent：file-based message passing
- [ ] 跨机器/跨用户 Cluster（一个 daemon 多个独立 Cluster）
- [ ] 架构约束：现在唯一要做的是消息保持可序列化，不堵死这条路

## 明确不做

- SaaS / 多租户 / 计费
- 会话中途切 provider（历史存原生格式，重启即可）
- Agent 框架（loop 手写是学习目标本身；哪部分写烦了再局部引入）

## 会话说中断 / 打断协议（教训，2025-08-08）

今天实现增量发送时，用户发消息直接打断了进行到一半的代码改动——没有中断协议，也没有消息排队，半成品状态全靠人肉收拾。

- [x] ctrl-c 中断（2026-08-08）：turn 进行中 ctrl-c 不再杀进程，改为安全点中止——
      API 调用/流式中（drop future 断请求，历史未推进直接弃）、工具间隙（未执行的
      tool_use 回填 is_error "interrupted" 保持历史合法）、bash 执行中（SIGKILL 整个
      进程组）。提示符处 ctrl-c 仍是 rustyline 清行。
      结论：`/stop` 打字命令在单进程 REPL **原理上不可行**（ReAct 循环跑着没人读 stdin），
      是 M3 daemon/协议分离的动机之一——UI 进程随时可发控制消息
- [ ] pending 消息队列（daemon 后）：用户消息先入队，安全点再处理；中断指令优先

## bash 工具孙进程持管道（教训，2026-08-08）

run_bash 的等待循环只防超时/interrupt 杀进程组；**子进程正常退出时不清理孙进程**。
`cmd &` / script(1) 这类命令让孙进程持有 stdout/stderr 管道写端，reader 线程
read_to_end 永久等 EOF，join 卡死整个会话；Ctrl-C 也无效（卡点在循环外，信号只置标志）。
修复 = 退出后统一清进程组 + join 超时兜底。教训：任何"读子进程管道"的代码都要考虑
"写端被第三方握着"的场景，不能假设 EOF 一定会来。

## Provider 行为不可移植（2025-08-08）

DeepSeek 上实测的行为（previous_response_id 丢上下文、prompt cache 前缀命中 ~93%）**不代表**其他 OpenAI-compatible Responses provider——现在只是运气好。Mate 目标 model/agent agnostic，不能把单家实测当通用假设写死。

- [ ] provider 能力抽象：per-provider capability 探测或显式配置（previous_response_id / prompt cache / reasoning / tool 语义…）
- [ ] 行为差异留档：每个 provider 的实测行为记录在哪、何时重测
- [ ] 排期待定（用户自排）
