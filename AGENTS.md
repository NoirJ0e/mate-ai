# AGENTS.md — mate-ai 仓库约定

L2 层（当前目录作用域）。只定义"这个仓库怎么干活"，不定义 persona（那归 ~/.mate/SOUL.md）。改代码前先读；若某条约定与 persona 看起来冲突，把矛盾点出来让用户裁决，不要静默按本文件优先。

## 项目

- Rust 单二进制（`src/main.rs` + `src/prompt.rs`），edition 2024，无 async runtime 之外的大框架。
- 定位：自用 agent，非 SaaS。长期目标是自举（Mate 自己迭代自己）。

## 常用命令

- `cargo build` — 编译
- `cargo test` — 跑全部测试（改动必须保证 12+ 测试全绿）
- `cargo fmt` — 提交前格式化

## 开发纪律

- **读 `backlog.md` 再动手**：它是唯一的事实来源（Done / 当前里程碑 / 明确不做 / 教训）。
- 一个改动对应一条 backlog 条目；做完把 `- [ ]` 勾成 `- [x]`。
- 教训要写进 backlog（如"会话说中断""Provider 行为不可移植"），不靠口头记忆。
- 测试：纯函数优先加单元测试；provider 流式行为标注验证日期 + 实测 provider。

## 风格

- 单文件尽量克制；模块拆分的边界是"职责单一"，不为拆而拆。
- 注释解释"为什么"（尤其反直觉的教训），少写"是什么"。
- 对外部服务（provider）的假设必须标注实测来源和日期，不许写死单家结论。
