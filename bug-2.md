# bug-2：又卡死，Ctrl-C 只打印「stopping at a safe point…」不生效

## 原始记录（2026-08-08 18:31）

bash 工具跑 `/tmp/tui_hold.py`（pty.fork 一个 `mate --tui` 再 hold 25s），
外面套 `timeout 30 bash -c 'python3 -u /tmp/tui_hold.py & sleep 5; …'`。
连按 5 次 Ctrl-C，每次都打印 `[interrupt] stopping at a safe point…`，但进程不动。

## 结论：**不是新 bug，是 bug-1 的老进程没重启**

尸检（`ps` + `lsof`，2026-08-08 18:33）：

| pid | 起始时间 | 事实 |
|---|---|---|
| 23442 | 04:37:43 | 卡住的 mate REPL，`txt` inode **91049849** |
| 81576 | 05:18:45 | `python3 tui_hold.py`，ppid=1（已孤儿），pgid=81574 |
| 81578 | 05:18:45 | pty.fork 出的 `mate --tui`，僵尸 |

- `lsof` 直接对上号：python 81576 的 fd1/fd2 = mate 23442 fd13/fd15 的管道**写端**
  （`0xc044936dad335b84 ↔ 0x53744a399a08f653`）→ reader 线程等不到 EOF。
- 磁盘上的 `target/debug/mate` inode 是 **91058943**（05:14:19 重建，含 bug-1 修复）；
  23442 跑的是 04:37 那份**旧 inode**。修复写进了源码，但卡住的会话从没重启过。
- 逃逸路径和 bug-1 略有不同：这次不是 setsid，而是 `python3 … &` 被 bash 放后台，
  `timeout 30` 只杀 bash，python 继续持有管道。旧代码 sh **正常退出**那条分支
  不调 `kill_group`（只在超时/中断分支调），所以管道永远不关。
- Ctrl-C 无效的原因同 bug-1：卡点在 `join()`，不在任何 `interrupted()` 检查点上。

## 验证修复确实覆盖这个形状

外部复刻 run_bash 的契约（自建进程组 → 等 sh → 无条件 `kill(-pgid)` → 带上限收 reader）：

| case | 结果 |
|---|---|
| A：`python3 -u hold.py & sleep 1; echo done`（bug-2 原形状） | **1.02s 返回，输出完整** |
| B：`python3 -c 'os.setsid(); sleep 120' & sleep 1; echo done`（逃出进程组） | 不挂死，但 11s 才返回且**输出全丢** |

## 追加修复（2026-08-08 18:40）

Case B 暴露的是「不挂死但静默返回空」——比挂死更坏，模型会以为命令没输出。

- `spawn_reader`：reader 线程改成往 `Arc<Mutex<Vec<u8>>>` 增量写，而不是把
  buffer 藏在线程返回值里；这样放弃线程时**已读到的字节仍然拿得回来**
- `join_reader`：两个 reader 共用一个 5s deadline（原来是各 5s，最坏 10s）
- 回归测试 `bash_escaped_grandchild_still_returns_output`：setsid 逃逸场景下
  仍拿到 `done`，且 <9s 返回
- 20 测试全绿

## 遗留（有意保留的天花板）

- setsid 逃出进程组的孙进程杀不掉（拿不到它的 pid），只能 detach + `[warn]`，
  进程泄漏。上面那个 python 81576 就是这么活了 13 小时。
- 教训：**改完 run_bash / 信号相关代码必须重启会话**，否则测的是旧 inode。
