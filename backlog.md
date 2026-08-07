# Mate Backlog

定位：自用 Agent，非 SaaS。长期目标：自举——Mate 自己迭代自己、自己发明工具。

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
- [ ] 工具重试语义：is_error 之后模型自愈 vs harness 自动重试【工具定义】
- [ ] 自举实验：让 Mate 给自己加一个新工具，记录成功率
- [ ] Agent Memories：跨 session 持久记忆，触发/写入标准【Memories】
- [ ] Evaluation：固定任务集回归测试，先 5 个任务的脚本就行【Evaluation】

## M3 — Daemon + 协议

- [ ] `mate -r` resume picker：列出历史会话（按时间/内容搜索，stretch goal）【CLI】
- [ ] loop 拆进常驻 daemon，UI 关闭不中断任务
- [ ] 协议：JSON-RPC over unix socket（不自造协议）
- [ ] 第一个客户端：TUI（现有 REPL 改造）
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

- [ ] `/stop` 等中断指令：用户可随时中止当前工作（停止 ReAct 循环 / 中断写文件），agent 要尽快安全退出当前动作
- [ ] 或者 pending 消息队列：用户消息先入队，等当前任务到安全点（一轮 ReAct 结束 / 一次 commit / 一个工具调用完成）再处理，避免互相踩
- [ ] 两者可结合：中断指令优先入队并标记，其他消息排队

## Provider 行为不可移植（2025-08-08）

DeepSeek 上实测的行为（previous_response_id 丢上下文、prompt cache 前缀命中 ~93%）**不代表**其他 OpenAI-compatible Responses provider——现在只是运气好。Mate 目标 model/agent agnostic，不能把单家实测当通用假设写死。

- [ ] provider 能力抽象：per-provider capability 探测或显式配置（previous_response_id / prompt cache / reasoning / tool 语义…）
- [ ] 行为差异留档：每个 provider 的实测行为记录在哪、何时重测
- [ ] 排期待定（用户自排）
