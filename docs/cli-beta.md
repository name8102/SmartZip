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

`list --json` 给出当前归档的成员索引和物理卷信息。`--member INDEX` 可重复；用于单个逻辑归档，索引精确选择成员，不自动展开目录、递归或回收源文件。它不把选取部分成员写为完整成功。`--manifest` 与 `--json` 一起使用，返回成员结果；普通任务历史不保存全量 manifest。

`--db PATH`、`--config PATH`、`--backend ID` 可以指定运行环境。`--stateless` 不打开数据库。`--dry-run` 解释配置，不创建输出，也不预测实际成员路径。旧版 v9 库首次可写打开时升级；可用 `history clear` 删除已完成任务记录，或用 `history clear --archives` 单独删除长期归档记忆，二者都不清空密码库。

## 冲突、历史和非交互

默认合并目录，按目标路径与大小跳过已有成员，有不同内容的冲突自动改名。需要 CRC 校验时使用 `--set 'extraction.output.incremental="crc"'`。只有用户明确选择覆盖才替换对应的普通文件；不能覆盖源归档或沿归档路径逃逸。取消保留已经验证并发布的成员，不用旧任务恢复状态重新运行。

历史重复默认询问，旧输出不存在仍算命中。`--force` 只跳过历史确认；也可用 `--set 'extraction.reuse.history="extract"'` 或 `"skip"`。JSON、无终端 stdin 或 `--non-interactive` 不询问；默认 `ask` 在这些情况下返回待决策项，其他归档仍运行。可疑编码默认采用最佳检测结果并提示；`--suspicious-encoding ask|skip|accept` 可覆盖。

密码默认按配置尝试全部启用的候选，不先逐密码完整测试。终端输入不回显，保留首尾空白；`-p` 可能进入调用进程参数和 shell 历史。worker 密码只经私有 stdin 协议传入。密码库为明文，Unix 文件权限为 0600；用仅自己可访问的目录保存。

## 扫描与预算

默认递归识别新产物及增量跳过的归档，不按后缀或载荷占比排除伪装文件。真实业务容器默认保留。`--no-recursive` 关闭递归，`--embedded ignore` 关闭根深度搜索。显式 `--max-scan-bytes` 限制签名搜索范围，不是可解压归档的大小上限。切片与分卷使用原生范围流，不复制源数据。

`--recursion-limit`、`--max-files`、`--max-output-bytes`、`--min-free-bytes`、`--max-nested-candidates` 和 `--password-limit` 可显式限制工作。默认不限（空闲空间检查关闭）。资源拒绝保留已经发布的成员，不写不完整文件到最终路径。

## 脚本结果

| 退出码 | 提取结果 |
| --- | --- |
| 0 | 完成，可能包含策略性跳过或增量跳过 |
| 1 | 失败 |
| 2 | 部分成功；命令参数错误也用 2 |
| 3 | 有历史重复等待决定 |
| 130 | 取消 |

`extract --json` 包含 `archive_results`、`duplicates`、`not_executed`、`events` 和计数。归档结果给出已写入成员数、增量数和依据、实际卷组、失败成员与改名映射；`processed_count` 不含仅跳过的归档。历史跳过和待决策有独立计数。JSON 只写 stdout，提示及日志写 stderr。`test` 保持自己的分组完整性报告及退出码，不更新成功解压记忆。
