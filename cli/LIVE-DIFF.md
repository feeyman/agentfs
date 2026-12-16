# AgentFS 0.6.4-pr349-cf78732-fix2 实时查看文件变更

适用于 Linux x86_64。两个终端使用同一台机器、同一用户、同一网络命名空间下的 fix2 版本。旧进程需要退出后用新版重新启动，原来的 overlay 数据库可以继续使用。

## 终端一

将 DB 设成现有数据库的绝对路径。运行下列命令会启动 Codex。

```bash
agentfs --version
agentfs exec "$DB" codex
```

## 终端二

在第二个终端也设置相同的 DB 变量。以下三条命令任选一条。

```bash
# 查看一次
agentfs diff --live "$DB"

# 每 2 秒刷新一次
agentfs diff --live --watch "$DB"

# 每 1 秒刷新一次
agentfs diff --live --watch --interval 1 "$DB"
```

按 Ctrl+C 可单独结束监看。会话关闭后，监看会在下一次刷新时结束。需要查看最终变更时，运行 `agentfs diff "$DB"`。

实时列表沿用 AgentFS 的文件级变更记录。A、M、D 分别表示新增、修改、删除。f、d、l 分别表示文件、目录、符号链接。M 表示原目录中已有的路径出现在增量层，内容可能相同。不会展示逐行文本差异，也不会跟踪每一次写入事件。输出重定向到文件或管道时，仅在列表发生变化后再次输出。

## 适用范围

支持未加密 overlay 的 exec、Linux FUSE mount 和 run --session。使用 run 时可指定 `$HOME/.agentfs/run/<session>/delta.db`。实时查询由持有数据库的进程处理，只提供文件变更列表。它通过 Linux 本地抽象 Unix 套接字与相同用户通信。不会另外打开数据库，也不会遍历整个项目。
