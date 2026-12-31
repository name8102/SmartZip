# 解压预览、整理和清理

## 看清要写到哪里

```sh
smartzip x 下载/资料.zip -o ./整理 --layout smart --dry-run
smartzip x 下载/资料.zip -o ./整理 --layout smart
smartzip x A/同名.zip B/同名.zip --batch-root . -o 结果 --dry-run
```

`--explain` 只解释配置。提取命令的 `--dry-run` 打开归档、读取目录并检查目标文件系统，但不创建目标、不写任务记录，也不打开密码库。带加密文件名的归档需要可用的已知密码；本次预览不等于完整性校验。去掉 `--dry-run` 执行时重新计算路径；磁盘、归档、用户决定或历史策略发生变化时，结果也可变化。

返回的 JSON 中，`plans[]` 是按输入顺序分组的根归档。每项 `paths[]` 给出原始序号、当前解码或修正后的 `source`、目标绝对路径 `target` 及动作。过滤、折叠、拒绝的项可能没有目标。重复的源输入只规划一次。需要读取内容才能确定是否还有下一层，`nested_pending` 表示尚待分析，不能把外层规划当作所有递归结果的清单。

- `write` / `directory`：发布文件或创建目录。已用名称加 ` (2)`、` (3)` 等区分，保留扩展名。
- `reuse`：已有文件符合增量策略。默认同时核对路径、大小和 CRC。没有 CRC 就按正常冲突处理。显式选择 `size` 时仅记为 `skip_size`，不继续解包、不作成功交付凭据、不清理来源。设为 `off` 可禁止复用；`--force` 只绕过历史判断。
- `overwrite` / `skip` / `ask`：按冲突策略替换已有普通文件、跳过或待确认。覆盖不适用于输入归档、目录、链接或其他本批成员。写入前重查已记录的目标版本，新文件以不覆盖方式提交。
- `reject`：路径不安全或当前提取方式不支持；查看 `reason`。同名、同批、磁盘、规范化、受保护的源文件与不安全路径分别标记为 `archive`、`batch`、`disk`、`normalized`、`protected`、`unsafe`，可并存。不同文件系统的大小写及 Unicode 名称等价性可能不同。

## 精确查看递归结果

桌面端从任务中心新建单个归档的解压预览，启用递归，选择已有的输出目录和“在目标下新建”。普通预览只列外层；点击**精确递归预览**才会在输出目录的私有临时目录中实际解压、校验，并列出按当前深度、筛选和保留规则得到的最终路径。可输入本次密码；不读取密码库，不记历史，不清理原包。上限为累计解压 2 GiB、5 万项、256 个内层候选，扫描读取另限 512 MiB；配置更严时取较低值。解码失败、超限、需要人工决定或发生跳过时，不提供精确保存。

**保存预览结果**直接复核并移动同一份暂存，不重新解压，也不加入持久队列。仅支持一个尚不存在的顶层项目；智能折叠后如果既要保留内层包又要保存展开内容，可指定新根目录名。已有目标、合并、替换、显式分卷、浏览器选区和排队中的任务请用普通预览。修改设置将丢弃暂存并重新进行普通预览。源文件、暂存或目标发生变化时，保存会被拒绝。

返回、放弃或失败会清理暂存。如果程序异常终止，或有人移动了暂存目录或它的父目录，可能留下含明文的 `.smartzip-preview-*`；确认没有活动的预览后再手动移除。程序不会按旧路径删除被换入的目录。

## 调整范围和名称

```sh
smartzip x 相册.zip --directory 旅行 --include '**/*.jpg' --exclude '旅行/草稿/**' --relative-to 旅行 -o 相片
smartzip x 材料.zip --member 7 --rename-member '7=整理后的说明.txt' --destination merge -o ./结果
smartzip x 记录.zip --flatten --clean-system --clean-pattern '**/*.tmp' -o 结果
```

桌面端从已打开的归档提取所选成员时，先沿用当前会话。目录可见不代表内容未加密；需要数据密码时，按任务的密码来源设置尝试手动输入和密码库。已验证的文件只写入一次，不会因为其他成员需要不同密码而重新提取。选区和路径决定不会被改成整包解压。

- `--member` 用目录清单中的原序号，不是排序后的行号。选目录序号或用 `--directory` 均包括后代，后者也支持归档里没有独立目录记录的路径。序号选择和按序号改名只用于单个输入。`--rename-member` 可修改整个目录树的输出前缀，不改源包。
- `--include` 和 `--exclude` 对当前解码的成员路径和祖先目录匹配；排除优先。`*` 不跨目录，`**` 可以。选区、路径过滤和按序号重命名只作用于当前目录；递归开关独立，`--no-recursive` 只提取本层。下一层只在本层可用成员中配卷，不从目标旁边找其他文件。
- 默认 `conservative` 使用包名目录，并合并一层唯一包装目录；`raw` 保留包名和内部目录。`smart` 折叠多层公共包装目录，保留有意义的内层名称；仅剩单个文件时平铺。成套目录冲突时整体改名。`flat-single` 还会去掉单链中子包的输出目录。保留的系统元数据不参与单链判断。可用 `--single-root-name archive|inner|preserve-both` 调整。智能模式下单一内层归档继续折叠；同层有多个归档时按各自名称隔离，不合并。
- `--destination parent` 在目标下安排输出，`exact` 用目标本身代替布局选出的根，`merge` 把原始成员路径直接合入目标，`beside` 逐个放在来源旁；`--relative-to` 只保留指定目录下的相对路径；`--flatten` 只保留文件名。`--name` 设置单个外层目录名，不能与平铺、exact 或 merge 同用。exact 和显式命名只接受一个根。`--batch-root` 在输出位置重建每个输入相对此根的父目录；越界输入报错。

## 清理和保留

所有清理默认关闭。`--clean-system` 在规划时排除 Finder、AppleDouble、Thumbs.db、desktop.ini 等元数据，`--clean-empty` 忽略过滤后为空的目录，`--clean-pattern` 可重复。它们只处理待输出成员，不会扫删目标目录里的既有文件。可用[配置或预设](configuration.md)保存这些规则。

原始归档和本次确实写入的中间归档分别使用 `extraction.cleanup.sources` 和 `extraction.cleanup.nested_archives`。只有明确要求时才移到回收站或永久删除；不因历史跳过、增量命中、部分交付、选择性提取、清理筛选、取消或递归失败回收原件。载体、不能确认边界的卷组、不是本次写入的中间文件和读取后被改动的源文件均保留。清理是成功后的独立操作，失败不回滚已交付内容。建议先预览并保留原件确认结果。

## 损坏时保留结果

普通 CLI 提取逐项发布已验证内容。若后续内容损坏，已经提交的正常文件仍可使用。对已写出非空字节的明文普通文件，遇到数据错误、CRC 不匹配、意外截断或最终提交失败时，尽量在输出位置下建立独立的 `SmartZip-Incomplete-随机值` 私有目录，保存为 `序号-文件名.partial`。这些文件不计为成功、不参与递归，不能当作完整内容；JSON 中的位置见 `archive_results[].member_failures[].incomplete_path`。手动重试仍按正常输出路径的增量策略判断，不重放这些残片。

`--discard-incomplete` 关闭此行为。Rust SDK 和 `service` 默认关闭；SDK 可用 `SmartZipEngine::with_incomplete_retention(true)` 打开。不保留取消操作、链接、加密状态不明或加密成员的失败数据。仅在内存中传输、未落盘的数据可能没有残片。强制退出不保证能留存失败项；需要专门抢救时使用[完整性检查和恢复](integrity.md)。

## Rust 集成

- 已打开的 `ArchiveSession`：用 `smartzip_engine::planning::SessionPlan::for_session(&session, &output, options)`，或 `for_sessions(&[&a, &b], ...)` 统一分配批次名称。先对会话应用 [NameRules](name-encoding.md)，再用 `PlanOptions::from_config(&config)` 和本次选择规划。会话计划只读，显示副本没有执行权；修改策略需重新规划。拒绝未确认的 `Ask`；`plan.execute(&session, cancel).await` 校验目录版本和原始序号，按已定路径发布通过验证的普通文件，并返回写入、复用、跳过、失败及结构异常。调用方应检查 `failures` 和 `structural_error`，不能只看 `Result::Ok`。此入口只处理当前层，不回收原件，不恢复链接。
- 完整提取：通过 `engine.with_plan_options(options)` 指定本次规则，`engine.plan_extraction(...)` 读取根归档给出预览，原有 `PreparedExtractTask::run` 和 `extract` 执行时使用同一规划器，并负责递归、元数据、资源限制与清理。预览不是可跨进程重放的写入授权。远端目标由宿主规划和发布，不应把本地绝对路径直接发给远端写入。
