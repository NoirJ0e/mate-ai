# bug-1：mate 完全卡住，Ctrl-C 无响应

## 原始记录（2026-08-08 04:34）

复现：`script -q /dev/null ./target/debug/mate --tui` 卡住；抓栈的命令也卡住，
最后以 `^C [interrupt]` 结束。

## 根因（2026-08-08 04:40 定位，sample + lsof）

卡死链：

```
80422 (REPL mate)
  └─ run_bash 执行 `script -q /dev/null ./target/debug/mate --tui`
       └─ sh → script 99111 → 99112 (--tui，setsid 进 pty，永久等输入)
```

两个独立的卡点：

1. **99112（TUI）**：在 script 的 pty 里等 crossterm 按键，永远等不到。
   TUI 模式不注册 SIGINT handler（设计如此：raw mode 下 ctrl-c 是按键事件，
   由 tui.rs 处理），所以在无输入源环境（script pty / 管道 stdin）Ctrl-C 无效。

2. **80422（REPL）**：bash 工具 120s 超时杀了 sh，但 `script` 99111 逃逸
   （pgid=99107，不在被杀进程组内），仍握着 80422 的 stdout/stderr 管道写端
   （lsof：99111 fd1/2 → 80422 fd13/15）→ reader 线程 `read_to_end` 等不到 EOF
   → `join` 永久卡死。Ctrl-C 无效：卡点在等待循环**外**的 join 上，
   `interrupted()` 检查点够不着；handler 置了标志但没人读。

## 修复（2026-08-08 04:45）

`src/main.rs` run_bash：

- 等待循环退出后（无论正常/超时/中断）统一 `kill(-pgid, SIGKILL)` 清理残余孙进程
- reader join 加 5s 上限，超时放弃（detached）+ stderr 警告，防 setsid 逃逸孙进程
- 回归测试 `bash_grandchild_holding_pipe_does_not_hang`（`sleep 30 & echo done`）
- 19 测试全绿（0.28s）

## 遗留

- TUI 在无输入源环境的 ctrl-c 问题：M3 做 TUI 默认时需处理（事件循环超时轮询
  或外部信号→quit）
