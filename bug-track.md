# Bug Track

踩过的坑。每条：现象 → 根因 → 修复 → 教训。长尸检另开文件，这里只放索引和结论。

| # | 坑 | 状态 | 详细 |
|---|---|---|---|
| 1 | bash 工具挂死，Ctrl-C 无效 | 已修 | [bug-1.md](bug-1.md) |
| 2 | "修了也没用"——旧 inode + detach 丢输出 | 已修 | [bug-2.md](bug-2.md) |
| 3 | reasoning 吃光 output 预算 → 零工具调用 | 已修 | 本文 |
| 4 | 没有中断协议 / 消息 pending | 部分（TUI 有，REPL 无） | 本文 |
| 5 | 边界批量翻车（代码审查 10 条） | 已修 | backlog.md「Evaluation」 |
| 6 | 发一条消息后 input 框消失 | 已修 | 本文 |
| 7 | `--tui -c` 恢复后面板全空，看着像新会话 | 已修 | 本文 |

---

## 3. reasoning 吃光 output 预算 → 模型「只规划不行动」

**现象**（2026-08-08，自驱 eval 第 2 次）：给 Mate 一个明确任务，它烧掉 37,806
token，**零工具调用**，然后安静结束。表面看像模型犯懒或指令没写清楚。

**根因**：`max_output_tokens: 8192`。OpenAI Responses API 的 reasoning 和 answer
**共用同一个池**，协议层没法分开配。推理把 8192 吃光 → `response.incomplete` →
harness 当作正常终止，产生一个空 turn。

**修复**：
- `MATE_MAX_TOKENS`（默认 32768）作为答案预算
- Anthropic 侧真分离：`max_tokens = 答案预算 + thinking 预算`，effort 调多高都不占答案空间
- OpenAI 侧分不了，整池给出去 + `[warn] response incomplete (<reason>)` 显式暴露

**教训**：
- **截断必须显式化**。原来的 incomplete 是"优雅"地静默降级——这比崩掉更糟。
- 两家 provider 的预算语义不对称，不能用一套心智模型套（→ backlog「Provider 行为不可移植」）。
- 这是 eval 第 11 个 case 候选：**规划不行动**。断言应该是"turn 内至少一次工具调用"，
  而不是看最终文本对不对。

---

## 4. 没有中断协议 / 消息 pending

**现象**（2026-08-08）：用户在 Mate 改代码改到一半时发了新消息，直接打断——
没有中断协议也没有排队，半成品状态全靠人肉收拾。后来想用 `/stop` 打断,
发现在 REPL 里**原理上做不到**：ReAct 循环跑着的时候没人读 stdin。

**根因**：单进程 REPL 里，输入和执行是同一条线。turn 进行中 rustyline 不在
readline，键盘输入没有接收端。这不是没实现，是架构上就不成立。

**修复（分两层）**：
- REPL：SIGINT → `INTERRUPTED` 标志 + `Notify`，三个安全点检查（API/流式中 drop
  future、工具间隙回填 `is_error` 保持历史合法、bash 执行中杀整个进程组）。
  打字命令 `/stop` 仍然不可行。
- TUI：事件循环**始终在读键盘**，所以 Ctrl-C 和 `/stop` 都有真正的接收端。
  Agent 侧有 `pending: Vec<String>` 队列——turn 进行中来的消息排队，turn 结束按序处理；
  Stop 优先级最高，中断当前 turn 并**清空队列**（"stop means stop"）。

**教训**：
- 中断的前提是"有人在听"。这是 TUI/daemon 拆分的真正动机，不是 UI 好看。
- `UiCommand`/`AgentEvent` 这对 enum 就是 M3 JSON-RPC 的雏形，现在走 channel，
  以后序列化上 socket，形状不变。
- 遗留：REPL 侧没有 pending 队列（打断即丢）。TUI 成为默认后这条自然消失。

---

## 6. 发一条消息后 input 框消失

**现象**（2026-08-08）：TUI 里发出第一条消息后，输入框的边框、标题、placeholder
全没了，只剩一行裸文本。

**根因**：提交后清空输入用的是 `self.input = TextArea::default()`。
这不是"清空内容"，是**换了一个新 widget**——`new()` 里设的 block（边框+标题）、
placeholder、cursor style 一起被扔掉了。

**修复**：`self.input.clear()`（只删文本，保留全部配置）。
回归测试 `submit_sends_and_keeps_the_input_box` 断言提交后
`block().is_some()` 且 placeholder 非空。

**教训**：**"重建对象"不等于"重置状态"**。凡是构造时带配置的对象，
清空要用 `clear()` 这类保留配置的方法，赋一个新的 default 会静默丢配置——
编译器不会提醒你，因为类型完全一样。

---

## 7. `--tui -c` 恢复后面板全空，看着像新会话

**现象**（2026-08-08）：`mate --tui -c` 显示

```
[session] resumed c976f080-… — 8 messages, 7983 tokens
[session] new c976f080-…
```

同一个 uuid 又 resumed 又 new，读不懂；而且面板**完全空白**，用户以为是新对话，
结果发了句话，模型回"在的"——因为它手里其实有 8 条历史。

**根因（两个独立问题）**：

1. `run_agent` 里 `[session] new` 那行写在 if/else **外面**，恢复分支也会打。
   （REPL 的 `run_session` 是对的，TUI 复制过去时漏了。）
2. TUI 只是把 session 加载进内存，**从没往面板里画过历史**。REPL 不暴露这个问题，
   因为它的历史就在终端 scrollback 里；TUI 接管整屏后，不主动画就等于没有。

**修复**：
- `[session] new` 移进 else 分支
- 新增 `replay()`：把恢复的 conversation 按 provider 原生格式解析回面板
  （两种 wire format 都覆盖），后面跟一条 `─── resumed above · new messages below ───` 分隔
- 有意做成**有损**：只画 user/assistant 文本和工具**调用**，跳过 thinking 和工具输出——
  几个文件 dump 就能把对话淹了。这是回顾，不是逐字记录；模型手里始终是全量历史
- 状态栏的 session token 也从加载值起算（原来显示 0，和头部的 7983 自相矛盾）
- 回归测试 `replay_recaps_both_wire_formats`

**教训**：**换了前端，"隐含的状态展示"会静默消失**。REPL 时代历史"免费"存在于
scrollback，接管全屏后它变成了必须显式渲染的东西。移植 UI 时要问的不是
"功能都搬过来了吗"，而是"**旧界面免费提供的东西，新界面还提供吗**"。
这又是一次静默失败——不报错、不崩，只是让人对着空屏幕做错误假设。

---

## 反复出现的模式（真正该记住的三条）

1. **每个阻塞点都要有上限，且上限要能被中断标志够到。**
   bug-1/bug-2 两次都是同一个反模式：阻塞点在中断检查循环**外面**，
   信号来了没人读。"打印了 stopping at a safe point 但什么都没发生"比
   完全没反应更误导。

2. **静默返回空 比 崩掉/卡死 更坏。**
   卡死你知道出事了；空输出模型会当真，在错误前提上继续推理好几轮。
   坑 2（detach 丢输出）和坑 3（incomplete 空 turn）是同一类。
   凡是截断/降级/放弃，都必须留下 `[warn]` 或错误串。

3. **harness 的契约是对「任意 shell 命令」成立，不是对你写的那条。**
   命令是模型现编的：它可能后台起 daemon、setsid、fork pty。
   普通程序里没人会担心 `read_to_end` 一个自家子进程，Agent 里必须担心。

**外加一条自举场景专属**：改完信号/进程相关代码**必须重启会话**再验证。
Mate 改的是源码，跑的是旧 inode——它汇报"修好了"是真诚的，只是它没法重启自己来
证明。这类修复的 eval 必须从进程外面跑。
