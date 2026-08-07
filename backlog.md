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
- [x] context persistent：会话存盘 `~/.mate/session.json`（原子写），重启自动恢复；REPL 新增 `/new` `/tokens`

## M2 — 单 Agent loop 打磨（当前）

- [ ] Streaming 输出（现在长回答要干等）
- [ ] 历史压缩/裁剪 —— 本地 summary + 滑动窗口，payload 级增量（真正不再全量重发）【Context Engineering】
  - 2025-08-08 调查：`previous_response_id` 在 deepseek /responses 上**不可用**（只带上一响应输出，3 步链丢首条上下文）→ 弃用
  - 成本侧已由 provider 兜底：deepseek prompt cache 前缀式、对增长会话生效（实测第 2 轮起 ~93% input 走缓存），全量重发只按尾部付费
  - anthropic 侧等价物（cache_control）未实现
- [ ] Prompt caching（Anthropic cache_control，省最大头的重复 input）
- [ ] System prompt 工程（现在只有两句话）
- [ ] 工具重试语义：is_error 之后模型自愈 vs harness 自动重试【工具定义】
- [ ] 自举实验：让 Mate 给自己加一个新工具，记录成功率
- [ ] Agent Memories：跨 session 持久记忆，触发/写入标准【Memories】
- [ ] Evaluation：固定任务集回归测试，先 5 个任务的脚本就行【Evaluation】

## M3 — Daemon + 协议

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
