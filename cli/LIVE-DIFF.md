# AgentFS 0.6.4-pr349-cf78732-fix8.11 实时对比与翻页

适用于 Linux x86_64。实时比较需要在同一台机器上使用同一用户、同一挂载与网络命名空间。两个终端都将 DB 设为同一个 overlay 数据库。普通实时对比可查看 fix3 起的会话。按成员分组需要开启文件事件的 Fix8 或更新版本。更早版本的会话请先正常退出，再用新版启动。无需重新初始化数据库。

## 启动和监看

第一个终端运行 Codex。

```bash
agentfs --version
agentfs exec "$DB" codex
```

第二个终端选择一种监看方式。按 Ctrl+C 只结束监看。默认间隔 2 秒，使用 --interval 1 可改为 1 秒。

```bash
# 实时查看文件大小和增删行数，标题显示比较基准
agentfs diff --live --watch --stat "$DB"

# 按当前挂载会话中操作过各路径的成员分组
agentfs diff --live --watch --stat --by-agent "$DB"

# 同时查看 .git 和 .agentfs 的变动
agentfs diff --live --watch --stat --all "$DB"

# 监看同一脚本在相邻两次刷新之间的修改
agentfs diff --live --watch --since-last --patch --file ceph_health_check.sh "$DB"

# 查看相对原目录的完整文本变化，包括新增文件
agentfs diff --live --patch --file ceph_health_check.sh "$DB"

# 查看实际发生内容变化的路径
agentfs diff --live --content --exclude .git --exclude .agentfs "$DB"
```

## DELETED 为什么显示 0

增删行数是两个版本的差异。一份仅在 AgentFS 会话中创建的文件相对原目录总是新增文件。即便后来删除了几行，原目录中也没有可以对比的旧行。如果文件已经在会话中提交过，可以用 Git HEAD 查看提交之后的修改。

```bash
# 对比当前提交与工作区，包含已暂存和未暂存的修改
agentfs diff --live --watch --stat --against head "$DB"

# 一次性核对某个文件的增删行数和具体内容
agentfs diff --live --stat --patch --against head --file tests/run_tests.sh "$DB"

# 按 fix5 的行为查看相对 AgentFS 原目录的完整变化
agentfs diff --live --watch --stat --against base "$DB"

# 还没有可供比较的提交时，监看启动之后相邻两次采样的变化
agentfs diff --live --watch --stat --since-last "$DB"
```

- `Git HEAD <短提交号>` 表示统计表和按 p 打开的逐行视图都以该提交为基准。监看期间提交新版本后，下一次刷新会跟随新提交。已提交且未再次变化的文件将从列表中消失。暂停时保留原来的提交和采样。
- `[base]` 表示和 AgentFS 原目录比较。`--live --watch` 搭配 `--stat` 或 `--patch` 时，如果原目录不含 .git，且在增量层根目录初始化了 Git 仓库并已有提交，fix6 自动使用 HEAD。其他情况继续比较原目录。单次查询要显式传入 `--against head`。离线查询仍然使用原目录。
- `--against head` 需要项目根目录有常规 .git 目录和有效提交，不支持 .git 指针文件、嵌套仓库或子模块递归。读取 Git 的已提交文件内容，不运行外部 Git 命令。已有仓库在增量层切换引用后，读取部分 Git 元数据可能触发 FUSE 的复制行为。
- Git 模式保留增量层新建的未跟踪文件，默认隐藏 .git 和 .agentfs，不套用 .gitignore。未跟踪文件相对 HEAD 仍显示为 A。重命名按删除和新增统计。只比较内容与类型，不计算权限差异，不应用 Git 内容过滤器。Git 模式与 `--since-last` 互斥。
- DELETED 只统计基准版本中已存在、当前已删除或替换的文本行。缺少旧版本时无法还原监看前的编辑历史。

使用 --since-last 时，首次采样建立基线，随后比较相邻两次采样的内容。默认显示逐行差异，也可搭配 --stat 或 --content。在交互终端中保留最近一次有变更的结果和时间。重定向时按次追加，跳过空闲刷新。连续写入有可能在同一次采样中合并，采样不保存历史版本，也不保证捕捉到间隔内被还原的修改。

会话退出后去掉 --live 和 --watch 查看最终差异。

```bash
agentfs diff --stat --patch --exclude .git --exclude .agentfs "$DB"
```

## 读懂行数和翻页

`--stat` 每个文件显示一行。表中 `+400` 表示该文件新增 400 行，汇总中的 `400 insertions(+)` 表示当前筛选范围内合计新增 400 行。按 `p` 可从表格切换到所列文件的逐行差异，再按一次返回原位置。单独查看一个文件可用下面的命令。

```bash
agentfs diff --live --watch --patch --file ceph_health_check.sh "$DB"
```

在交互终端中，以下按键适用于 `--live --watch` 的内容对比视图，包括 `--stat`、`--patch`、`--content` 和 `--since-last`。不带内容选项的旧版路径列表仍使用原来的显示方式。

| 按键 | 操作 |
| --- | --- |
| PgDn 或 f，PgUp 或 b | 下一页、上一页 |
| ↓ 或 j，↑ 或 k | 下移、上移一行 |
| Home 或 g，End 或 G | 跳到开头、结尾 |
| n，N | 在逐行视图中跳到下一个、上一个文件 |
| p | 在启动视图和另一视图之间切换。统计表切到逐行差异，逐行差异或路径列表切到统计表。保留启动时的筛选条件 |
| 空格 | 暂停或恢复采样。暂停时可继续翻页，不影响另一终端中的 Codex |
| q 或 Ctrl+C | 退出监看 |

`Files 1-17/40` 表示当前显示 40 个文件中的前 17 个。表头和汇总固定显示。`Rows 1-21/405` 表示当前显示逐行视图的前 21 个屏幕行，包含文件头、区块头、上下文和长行折行。翻到中间时，标题下方会提示屏幕顶部的文件名。若终端拦截翻页键，请用 `f` 和 `b`。

刷新时保持滚动位置。指定 `--since-last` 后，下一批变动从头显示。阅读长差异时建议先按空格暂停。恢复后会重新采样，期间的多次写入可能合并。暂停期间不会检测会话结束，可随时按 q 退出。

## 逐行显示

交互终端中，`- DEL` 标出旧文件行号，删除正文为红色并加删除线。`+ ADD` 标出新文件行号，新增正文为绿色。未变化的上下文使用新文件行号。删除线需要终端支持 ANSI SGR 9。使用 `--no-strike` 可以保留颜色并关闭删除线。设置 `NO_COLOR=1` 或 `TERM=dumb` 会保留标记并关闭颜色和删除线。

```bash
agentfs diff --live --watch --stat --no-strike "$DB"
agentfs diff --live --patch --exclude .git --exclude .agentfs "$DB" > changes.diff
agentfs diff --live --patch --file ceph_health_check.sh "$DB" | less
```

单次 `--patch` 在终端也会突出增删行。输出到管道或文件时保留原始统一差异格式，不附加终端样式、行号或分页信息。

## 紧凑统计表

带 --watch 和 --stat 且未加 --patch 时，显示 STATUS、FILE、SIZE、ADDED 和 DELETED 五列。SIZE 是当前大小，按 1024 换算，删除后显示 0 B。二进制和大文件的行数用短横线表示。从紧凑统计表启动时，默认跳过所有层级的 .git 和 .agentfs，保留 .gitignore。可用 --all 或通过 --file 指定内部路径，显式 --exclude 仍优先。

Fix8.11 增加 `--live --stat --by-agent`，可选 `--watch`。表格在 STATUS 后增加 AGENT 列，先按成员显示名组合分组，再按目录排序。每个路径只计一次。比如 `codex+qwen` 表示两个名字在本次挂载中都成功操作过该路径，增删行数仍为整个文件相对比较基准的净差异。重命名记录匹配来源和目标路径。同名成员合并展示，逐次操作与成员 ID 可用 `agentfs events "$DB" --path 相对路径` 查询。

没有对应事件或身份无法确认时显示 `unknown`。日志有缺口时组名末尾附加 `+?`。事件异步落盘，最近的变化可能在下一次刷新时补齐。分组覆盖当前会话，切换 Git HEAD 后也不清空。无法与 `--since-last` 或 `--patch` 同时指定，监看中仍可按 p 切换到文件补丁。

默认统计表按目录分组，根目录文件排在最前。终端较窄时省略路径中段，文件过多时可以翻页，汇总仍包括全部筛选结果。重定向到文件时保留完整路径和所有记录。查看旧大小和新大小的精确字节数可用单次查询 agentfs diff --live --stat "$DB"。

## 输出和筛选

- 普通 diff 和 --live 的默认列表保留 fix2 语义。M 表示原目录中已有的路径出现在增量层，单纯读取文件也可能触发。
- --content、--stat、--patch、--since-last、--file 或 --exclude 任一选项都会启用内容比较。默认比较类型、大小和 SHA-256 摘要，Git 模式按文件类型和 Git blob ID 过滤未变化的文件。只改变权限或时间不计入内容差异。
- 单次 --stat 或 --stat --patch 输出旧大小和新大小（字节）、文本增删行数和合计。--patch 在终端展示带标记的文本，重定向时使用统一差异格式。--stat 和 --patch 可同时使用。空目录只在列表模式显示。
- --file 可多次指定文件或子目录。--exclude 可多次指定目录或文件名，排除规则优先。单个名称匹配任意层级的完整路径分量，例如 .git 不会匹配 .gitignore。多级路径从项目根开始匹配。使用实际路径，不展开通配符。
- A、M、D 分别表示新增、修改、删除。f、d、l 分别表示文件、目录、符号链接。符号链接只比较目标路径文本。
- 非 UTF-8、含 NUL 或 ESC 的文件、超过 4 MiB 的文件，以及超出单次增量采样 64 MiB 文本预算的文件继续比较摘要和字节大小，标为 binary/large，不展开逐行差异。处理大型目录时建议用 --file 和 --exclude 缩小范围。

## 运行方式

实时模式支持未加密 overlay 的 exec、Linux FUSE mount 和 run --session。使用 run 时可传入 "$HOME/.agentfs/run/<session>/delta.db"。服务端通过 Linux 本地抽象 Unix 套接字提供变更索引和挂载位置。查看端筛选后从挂载目录和原目录读取文件，不会再打开已锁定的数据库。实时读取和写入可能并发，最终结果可在退出会话后用离线 diff 核对。

使用所附脚本可在有 FUSE 环境的 Linux 上运行回归测试。

```bash
bash test-watch-head.sh ./agentfs
bash test-watch-pager.sh ./agentfs
bash test-watch-stat.sh ./agentfs
bash test-content-diff.sh ./agentfs
bash test-live-diff.sh ./agentfs
```
