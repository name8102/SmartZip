# SmartZip CLI beta

发行包面向 Linux x86_64（Ubuntu 24.04 基线）和 macOS arm64（macOS 14 基线）。CLI 包含同版本的原生 worker 和 7-Zip 动态库；系统的 `7z` 或 `7zz` 只需用于生成测试素材。安装与运行库布局见[原生 7-Zip](native-sevenzip.md)和[桌面指南](desktop-beta.md)。Nix 安装见 [Nix 指南](nix.md)。

## 常用命令

```sh
smartzip doctor --json
smartzip detect archive.zip --json
smartzip list archive.zip --encoding gb18030 --json
smartzip extract archive.zip --output ./result
smartzip extract archive.zip --output ./result --member 0 --manifest --json
smartzip test archive.7z.001 --json
```

`list --json` 给出当前归档的成员索引和物理卷信息。`--member INDEX` 可重复；用于单个逻辑归档，选择目录会包括严格后代，不包括同名普通文件。默认继续展开选中的子包，限于本层时用 `--no-recursive`。选区提取不回收外部原件。跨命令选取时传入 `--catalog-id` 绑定目录版本，多个载荷时还应传入同一 `--payload`。`--manifest` 与 `--json` 或 `--events` 一起使用，返回成员结果（含被过滤项，按 `present` 核对在盘状态、按 `deliver` 识别成品）；普通任务历史不保存全量 manifest。

`--db PATH`、`--config PATH`、`--backend ID` 可以指定运行环境。`--stateless` 不打开数据库。`--explain` 解释配置；`x --dry-run` [预览实际成员路径和冲突](extraction-planning.md)，不创建输出。旧版 v9 库首次可写打开时升级；可用 `history clear` 删除已完成任务记录，或用 `history clear --archives` 单独删除长期归档记忆，二者都不清空密码库。

## 数据库备份与同机迁移

```sh
smartzip --db ./state.sqlite backup ./before-upgrade.sqlite --json
# 退出桌面应用，停止使用该库的 CLI、FileFlux 同步桥和其他服务后再执行：
smartzip --db ./state.sqlite migrate ./new-state.sqlite --same-device --json
```

- **在线备份**：`backup` 可省略 `--db`，此时读取配置指定的库。快照包含同一时点的全部已提交数据（包括 WAL），保持原库版本。不要只复制正在使用的主文件，也不要手动删除旁边的日志。备份含明文密码、路径、队列和同步身份，不含归档内容或本机 TOML 配置；请分开妥善保管。
- **离线迁移或恢复**：`migrate` 必须明确指定源库，可用上例中的备份替换源参数。它独占打开源库，把 v9–13 的数据复制到新文件并在副本上升级、检查完整性；不删除或升级源库，不自动切换配置。核对返回的 `source_version`、`version`、`bytes` 和 `sync_configured`，再将所有本机入口的 `state.database` 或 `--db` 一起切到新路径。如果未切换前失败，可继续使用原库。
- **仅激活一个副本**：独占检查只能发现指定文件上的锁，无法判断另一份副本是否在运行。启用了同步的库须保留原设备身份，不能让旧库和新库同时上线，也不要在同步进度已推进后单独回滚到旧游标。恢复同步中心前须核对各端备份时间和进度。新增设备应新建独立库，使用[增量同步](archive-memory.md#多设备)，不能复制旧设备的库。
- **目标必须是新文件**：请使用已存在且可信的私有目录，保留临时副本及升级日志所需空间。拒绝链接的数据库或日志、用户创建的目录软链接、已有目标和残留的同名 `-wal`、`-shm` 或 `-journal`。临时文件在目标目录内私有创建，成功后一次发布为独立文件（Unix 0600），不会覆盖已有数据。若遇到锁或空间不足，处理后用空闲目标重试。

## 冲突、历史和非交互

默认合并目录，按目标路径、大小与 CRC 复用已有成员，有不同内容的冲突自动改名。没有 CRC 则按正常冲突处理。只有用户明确选择覆盖才替换对应的普通文件；不能覆盖源归档或沿归档路径逃逸。取消保留已经验证并发布的成员，不用旧任务恢复状态重新运行。

历史重复默认询问，旧输出不存在仍算命中。`--force` 只跳过历史确认；也可用 `--set 'extraction.reuse.history="extract"'` 或 `"skip"`。JSON、无终端 stdin 或 `--non-interactive` 不询问；默认 `ask` 在这些情况下返回待决策项，其他归档仍运行。可疑编码默认采用最佳检测结果并提示；`--suspicious-encoding ask|skip|accept` 可覆盖。

密码默认按配置尝试全部启用的候选，不先逐密码完整测试。终端输入不回显，保留首尾空白；脚本通过 `--password-stdin` 或 `-p -` 提供一行密码，不接受命令行明文。worker 密码只经私有 stdin 协议传入。密码库为明文，Unix 文件权限为 0600；用仅自己可访问的目录保存。

## 扫描与预算

默认递归识别新产物及 CRC 复用的归档，不按后缀或载荷占比排除伪装文件。真实业务容器默认保留。`--no-recursive` 关闭递归，`--embedded ignore` 关闭根深度搜索。显式 `--max-scan-bytes` 限制签名搜索范围，不是可解压归档的大小上限。切片与分卷使用原生范围流，不复制源数据。

`--recursion-limit`、`--max-files`、`--max-output-bytes`、`--min-free-bytes`、`--max-nested-candidates` 和 `--password-limit` 可显式限制工作。默认不限（空闲空间检查关闭）。资源拒绝保留已经发布的成员，不写不完整文件到最终路径。

## 脚本结果

stdin 归档、输出单个成员、事件流及脚本决策见[管道与脚本](cli-pipes.md)。

| 退出码 | 提取结果 |
| --- | --- |
| 0 | 完成，可能包含策略性跳过或增量跳过 |
| 1 | 失败 |
| 2 | 部分成功；命令参数错误也用 2 |
| 3 | 有历史重复等待决定 |
| 130 | 取消 |

`extract --json` 包含 `archive_results`、`duplicates`、`not_executed`、`events` 和计数。归档结果给出已写入成员数、增量数和依据、实际卷组、失败成员与改名映射；`processed_count` 不含仅跳过的归档。历史跳过和待决策有独立计数。JSON 只写 stdout，提示及日志写 stderr。`test` 保持自己的分组完整性报告及退出码，不更新成功解压记忆。


### 跨设备操作历史

`smartzip history recent --search 文件名 --limit 50 --json` 查询本机和已同步的操作。可用 `--local` 只看本机，用 `--archives` 查询相同归档最后一次完整提取的位置。历史中的路径可能在其他设备上，或已经删除；不能据此判断本机是否需要解压。原有 `history tasks` 和 `history show` 用于本机任务详情。
