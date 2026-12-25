# CLI 管道与脚本

```sh
set -o pipefail
smartzip l - --json < archive.zip
smartzip p archive.zip -m 0 > first.bin
smartzip x - --member 0 --stdout --events < archive.zip > first.bin 2> events.jsonl
smartzip x - -o ./result --dry-run --events < archive.zip
smartzip a - --stdin-name data.bin -f zip -o - < data.bin | smartzip cat - --name data.bin > copy.bin
```

- `detect/d`、`list/l`、`test/t`、`extract/x` 和 `cat/p` 的输入 `-` 表示一份完整归档，不能同时指定别的输入或分卷。可用 `--stdin-name name.zip` 指定文件名，不接受路径。标准输入归档不读写历史、不会交互；落盘解压须给 `-o DIR`。报告中的输入路径是本次私有暂存位置，不是可复用的文件引用。
- `cat/p` 只返回一个普通文件。用 `list --json` 中从零开始的原始成员索引 `--member/-m`，或用解码后唯一的完整成员名 `--name`。同名时用索引。`x --member N --stdout` 和 `x --member N -o -` 走同一条无状态读取路径，不应用解压、清理或冲突策略。
- `write/a -` 从 stdin 创建一个成员，默认名为 `stdin`。输出到 `-o -` 时须指定格式（也可由预设提供），不能分组、分卷、覆盖、预演或同时输出 JSON 文档。
- 归档为文件时，`l/t/x/p` 可用 `--password-stdin` 读取一行已知密码，保留首尾空格，不与数据共用 stdin。`a` 创建加密归档也可从 stdin 读取密码。对 `l/t/x`，一次性使用可加 `--no-save-password`，仍可保留操作历史；不需要任何状态时用 `--stateless`。旧式命令行明文不再接受；原来显式给值的位置改为 `-p -`，值由 stdin 提供。
- `pw add` 从终端隐藏输入或从标准输入读取单行。`pw list` 默认遮挡；只有显式 `--reveal` 才返回值（包括 JSON），不要将此输出收进日志。`pw export --path <新文件>` 不覆盖已有文件。
- 管道不是零暂存。输入在系统临时目录分块落盘，`--max-input-bytes` 默认 8 GiB。成员先完整校验再发送，写入归档也先在暂存区完成。成员、stdin 解压和归档 stdout 的默认输出上限为 8 GiB，可用正整数 `--max-output-bytes` 调整；创建到 stdout 同时限制未压缩数据和最终归档。输入与输出暂存可能同时存在。校验失败不发送成员前缀；发送过程中取消或下游断开不能收回已发送字节。**检查退出码再采用结果**，重要目标先写新文件，成功再更名。

## 自动化契约

普通检测、列表、校验、解压的 `--json` 仍是单个结果文档。`--events` 改用逐行刷新的 JSON Lines，不发起交互。每行含 `schema_version: 1`、`command`、`event`。非二进制命令读 stdout；二进制输出时只从 stderr 读事件，勿合并两路。脚本可忽略未知事件，等待 `event: "result"`，按 `exit_code` 与 `status` 判断，查看 `result`、`category` 或 `error`。二进制成功报告 `bytes`。普通批量写入按 `index` 每个目标一条结果，进程退出码反映整批。选项语法错误在执行前由参数解析器报告给 stderr，不保证有事件。

提取退出码：0 完成（含按策略跳过）、1 失败、2 部分成功（参数语法错误也是 2）、3 待决定、130 取消。文件输入可用 `--non-interactive` 配合 `--on-duplicate ask|skip|extract`、`--on-conflict ask|skip|overwrite|rename` 和 `--suspicious-encoding ask|skip|accept`。历史重复选 `ask` 时，无法询问则返回待决定项，不假定旧结果仍存在。`--dry-run` 预览路径计划；`--manifest` 搭配 `--json` 或 `--events` 请求成员结果。

这些选项不改变 `service`、`session`、`write --json-stdin` 和同步桥的专用输入输出协议。
