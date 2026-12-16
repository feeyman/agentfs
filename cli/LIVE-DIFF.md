# AgentFS 0.6.4-pr349-cf78732-fix3 内容比较

适用于 Linux x86_64。实时比较需要在同一台机器上使用同一用户、同一挂载与网络命名空间。两个终端都要使用 fix3，并将 DB 设为同一个 overlay 数据库。旧会话请先正常退出，再用新版启动。无需重新初始化数据库。

## 启动和监看

第一个终端运行 Codex。

```bash
agentfs --version
agentfs exec "$DB" codex
```

第二个终端选择一种监看方式。按 Ctrl+C 只结束监看。默认间隔 2 秒，使用 --interval 1 可改为 1 秒。

```bash
# 实时查看相对原目录的文件大小、增删行数
agentfs diff --live --watch --stat --exclude .git --exclude .agentfs "$DB"

# 监看同一脚本在相邻两次刷新之间的修改
agentfs diff --live --watch --since-last --patch --file ceph_health_check.sh "$DB"

# 查看相对原目录的完整文本变化，包括新增文件
agentfs diff --live --patch --file ceph_health_check.sh "$DB"

# 查看实际发生内容变化的路径
agentfs diff --live --content --exclude .git --exclude .agentfs "$DB"
```

使用 --since-last 时，首次采样建立基线，随后比较相邻两次采样的内容。默认显示逐行差异，也可搭配 --stat 或 --content。在交互终端中保留最近一次有变更的结果和时间。重定向时按次追加，跳过空闲刷新。连续写入有可能在同一次采样中合并，采样不保存历史版本，也不保证捕捉到间隔内被还原的修改。

会话退出后去掉 --live 和 --watch 查看最终差异。

```bash
agentfs diff --stat --patch --exclude .git --exclude .agentfs "$DB"
```

## 输出和筛选

- 普通 diff 和 --live 的默认列表保留 fix2 语义。M 表示原目录中已有的路径出现在增量层，单纯读取文件也可能触发。
- --content、--stat、--patch、--since-last、--file 或 --exclude 任一选项都会启用内容比较。文件类型、大小、SHA-256 摘要相同的副本会被过滤。只改变权限或时间不计入内容差异。
- --stat 输出旧大小和新大小（字节）、文本增删行数和合计。--patch 使用统一差异格式展示文本。--stat 和 --patch 可同时使用。空目录只在列表模式显示。
- --file 可多次指定文件或子目录。--exclude 可多次指定目录或文件名，排除规则优先。单个名称匹配任意层级的完整路径分量，例如 .git 不会匹配 .gitignore。多级路径从项目根开始匹配。使用实际路径，不展开通配符。
- A、M、D 分别表示新增、修改、删除。f、d、l 分别表示文件、目录、符号链接。符号链接只比较目标路径文本。
- 非 UTF-8、含 NUL 或 ESC 的文件、超过 4 MiB 的文件，以及超出单次增量采样 64 MiB 文本预算的文件继续比较摘要和字节大小，标为 binary/large，不展开逐行差异。处理大型目录时建议用 --file 和 --exclude 缩小范围。

## 运行方式

实时模式支持未加密 overlay 的 exec、Linux FUSE mount 和 run --session。使用 run 时可传入 "$HOME/.agentfs/run/<session>/delta.db"。服务端通过 Linux 本地抽象 Unix 套接字提供变更索引和挂载位置。查看端筛选后从挂载目录和原目录读取文件，不会再打开已锁定的数据库。实时读取和写入可能并发，最终结果可在退出会话后用离线 diff 核对。

使用所附脚本可在有 FUSE 环境的 Linux 上运行回归测试。

```bash
bash test-content-diff.sh ./agentfs
```
