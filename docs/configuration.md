# 统一配置

CLI 与 GUI 使用 `smartzip-config` 解析配置，由 engine 编译为本次任务的固定策略。运行期间修改配置只影响后续任务。

GUI 启动时加载统一配置，设置页按解压与输出、扫描与编码、密码策略、历史与状态、资源预算、后端与日志分组，直接展示有效值和字段来源；开关、枚举和数值使用对应表单，密码来源顺序与后端安装列表使用高级 TOML 输入。修改经共享配置模块一次校验并原子保存，成功后立即用于新任务；保存失败保留草稿，已有任务保留其配置快照。可恢复字段继承或初始化配置。快速窗口和任务中心共享递归、智能布局、自动编码等全局快速配置，修改会同步到新任务及仍在排队且未单独覆盖该选项的解压任务。任务详情支持单独设置这些开关和输出目录，恢复继承后重新跟随全局快速配置；已经运行的任务固定配置不变。快速配置仍优先于配置文件。核心尚未实现的配置项显示为只读并说明原因。

GUI 的“成功后回收原包”是默认关闭的快速配置开关，不是配置文件字段。启用后，仅在整项任务成功、没有跳过、输出含文件、根归档提交记录存在且源文件未变化时尝试移入系统回收站；失败、取消、空输出、跳过或源文件变化时保留，回收失败不会降级为永久删除。

## 选择与覆盖

生效顺序为内置 defaults-v2、选中的一个 TOML 文件、CLI 显式参数。文件按 `--config PATH`、`SMARTZIP_CONFIG`、平台默认位置的顺序选择，不叠加多个文件，也不读取工作目录、归档旁边或解压产物里的配置。

| 平台 | 默认配置 |
| --- | --- |
| Linux | `$XDG_CONFIG_HOME/smartzip/config.toml`，环境变量缺失或不是绝对路径时使用 `~/.config/smartzip/config.toml` |
| macOS | `~/Library/Application Support/SmartZip/config.toml` |
| Windows | `%APPDATA%/SmartZip/config.toml` |

旧配置中缺省的增量策略改为校验 CRC，明确写入的值保持不变；读取不改文件，下次保存时更新默认值版本。默认文件不存在时直接使用默认值，不创建文件；显式指定的文件不存在、语法错误、未知字段或版本不支持时，任务启动前报错。缺失字段继承，`false` 关闭，空数组清空，数组整体替换。文件内相对路径相对配置文件，CLI 相对路径相对调用目录。

默认只读取当前标准目录，不探测旧应用目录。显式配置文件和数据库路径仍可指定；内容必须符合现行模型。旧目录和文件保持原样。

```bash
smartzip config path
smartzip config init             # 创建最小版本头，不覆盖现有文件
smartzip config init --full      # 在尚不存在的文件中写出全部默认字段
smartzip config show --defaults
smartzip config show --effective --sources
smartzip config get extraction.recursion.enabled --sources
smartzip config set extraction.recursion.enabled false
smartzip config unset extraction.recursion.enabled
smartzip config check
```

`show` 默认展示合并后的 TOML；`--sources` 展示 JSON，包括字段来源、被上层策略抑制的配置和诊断。查询指定任务的 CLI 覆盖使用该任务的 `--explain`。

`set` 的值使用 TOML 语法，字符串也要带 TOML 引号，例如：

```bash
smartzip config set extraction.cleanup.nested_archives '"keep"'
smartzip extract archive.zip --set 'passwords.sources=["manual","batch","empty"]'
smartzip extract archive.zip --no-recursive --stateless
```

`--set KEY=VALUE` 可重复，使用点分字段名。同一字段被多个显式参数覆盖会报错，避免依赖参数排列顺序。后端和版本字段不支持任务级 `--set`；后端安装列表写在配置文件中。

## 常用策略

以下是可直接使用的配置示例：保留头部和分卷识别，关闭产物深度签名搜索，保留内层归档，只使用手动、本批次和空密码，不访问持久化运行状态。

```toml
schema_version = 1
defaults_version = 2

[extraction.recursion]
enabled = true
max_depth = 3

[extraction.embedded]
root = "auto"
nested = "off"

[extraction.cleanup]
nested_archives = "keep"

[passwords]
sources = ["manual", "batch", "empty"]
save_success = false
record_statistics = false

[state]
mode = "off"
```

| 字段 | 行为 |
| --- | --- |
| `extraction.recursion.enabled` / `max_depth` | 默认启用且不限深度；省略 `max_depth` 表示不限，显式 0 只处理根归档；关闭后不遍历产物发现子归档 |
| `extraction.embedded.root` | `off/auto/ask/all/largest`；`off` 不运行根内容扫描或切片 |
| `extraction.embedded.nested` | `off/auto/ask/aggressive/all/largest`；`off` 仍启用头部和分卷识别；默认对未知后缀也搜索签名 |
| `extraction.volumes.auto_discover` | 关闭解压阶段的兄弟卷枚举、自动准备；显式 `test` 的完整性校验仍有自己的分卷收集与诊断流程 |
| `extraction.encoding.mode` | `auto/backend/utf-8/gb18030/gbk/big5/shift_jis/euc-jp/euc-kr`；`backend` 跳过 SmartZip 编码猜测 |
| `extraction.encoding.on_suspicious` | `ask/skip/accept`；默认接受并提示 |
| `extraction.output.layout` | `conservative/smart/raw/flat-single` |
| `extraction.output.single_root_name` | `auto/archive/inner/preserve-both` |
| `extraction.output.on_conflict` | `ask/skip/rename/overwrite`；默认 `rename` |
| `extraction.output.incremental` | `crc`（默认，无校验值不复用）、`size`（只跳过，不用于递归或清源）、`off` |
| `extraction.output.independent` | 每次使用独立输出位置，不合并已有目录 |
| `extraction.reuse.history` | `ask`（默认）、`skip`、`extract`；不依赖旧输出仍存在 |
| `extraction.recursion.keep_extensions` | 默认 `[]`。例如 `["cbz", "cbr"]` 将解出的漫画包视作最终文件，忽略后缀大小写及开头的点；显式提交的根文件仍按实际格式识别。 |
| `extraction.recursion.extract_business_containers` | 默认为 false；默认保留真实业务容器，不依据后缀排除伪装归档 |
| `extraction.cleanup.sources` | `keep/trash/delete`；仅作用于可以回收的成功逻辑归档，默认 `keep` |
| `extraction.output.destination` | 默认 `first-input-parent`，整个批次使用首个输入的父目录；`directory` 要求同时设置 `directory` 路径 |
| `extraction.on_error` | `continue/stop`；`stop` 完成本次失败清理后停止后续队列 |
| `extraction.cleanup.nested_archives` | `keep/trash/delete`；默认 `keep`，只清理完整成功提交的内层归档 |
| `extraction.cleanup.system_files` / `empty_directories` | 默认 `false`；忽略系统元数据或过滤后为空的目录 |
| `extraction.cleanup.patterns` | 默认 `[]`；按归档内相对路径排除待输出成员，不删除目标已有文件 |
| `passwords.mode` | `auto/manual/off`；`manual` 仅显式密码；`off` 不使用凭据，仍可尝试无密码打开 |
| `passwords.sources` | 默认依次为 `manual/known/batch/empty/database`；未列出的来源不读取、不补充 |
| `passwords.database_limit` | 默认 0（不限）；正数限制数据库候选数量 |
| `passwords.save_success` / `record_statistics` | 独立控制成功密码新增与已有密码的统计更新 |
| `extraction.reuse.password_hint` / `encoding_hint` | 独立控制已知文件提示 |
| `interaction.mode` | `auto/always/never`；`never` 不等待输入，需要确认的操作报告 `needs_decision` |
| `logging.level` | `off/error/warn/info/debug`，控制任务事件输出；命令结果与启动错误仍会显示 |
| `backends.auto_discover` / 安装项 `enabled` | 沿用后端结构；禁用的安装项不探测、不启动 |

7-Zip 使用 `seven-zip-library` 原生库后端，自动发现按 `SMARTZIP_7Z_LIBRARY`、应用旁 `lib/7z.so`（macOS 为 `7z.dylib`，Windows 为 `7z.dll`）、`../lib/smartzip/7z.so` 的顺序加载。归档 worker 使用 `SMARTZIP_ARCHIVE_WORKER` 或应用旁的 `smartzip-archive-worker`；Nix wrapper 设置两个绝对路径。自定义安装项使用 `family = "seven-zip-library"` 和 `path = "./lib/7z.so"`，相对路径按配置文件所在目录解析，不搜索 7z/7zz 命令。UnRAR 安装项仍使用 `unrar-cli` 和 `path` 指定可执行文件；自动发现沿用 PATH。关闭 `backends.auto_discover` 或显式禁用安装项仍然生效。`smartzip doctor --json` 可检查实际发现的后端及配置提示。完整分发布局见[原生 7-Zip 说明](native-sevenzip.md)。

关闭递归时不进行产物发现。`trash` 失败保留文件并提示，不降级成永久删除。资源限制在 `[limits]`：`max_files`、`max_output_bytes`、`min_free_bytes`、`max_nested_candidates`，默认 0（关闭）。条目和输出字节按实际写入申请累计，密码重试、后端切换和中间文件清理不归还额度。指定总字节限制时按输入顺序处理根组，避免多个大包并发耗尽预算却没有完整产物。扫描搜索窗口不等同于完整解析量或峰值内存限制。

## 持久化状态

GUI 密码管理页的输入框用于新增密码库条目；列表默认遮罩，可逐条显示/隐藏。排队任务的详情提供独立的临时密码输入，设置与清除只影响该任务，启动后不可修改；临时密码任务关闭成功密码保存与统计写入，不修改全局策略。运行时需要补充密码的交互仍在任务中处理。`passwords.mode="off"` 时不能使用临时密码。

`--no-config` 不读外部配置，仍可使用数据库。`--stateless` 等同于本次 `state.mode="off"`，仍读取配置并允许本批次内存密码复用，不删除已有状态。

- `state.mode="off"` 禁止运行状态读写，不打开数据库；`read-only` 以 SQLite 只读模式打开现行结构的已有库，不创建或修改库；`read-write` 允许按功能写入。
- `state.history=false`（或 `--no-history`）只关闭任务历史，不连带关闭密码保存、统计或已知文件缓存。
- `state.known_files="off/read-only/read-write"` 独立控制缓存，仍受全局状态模式约束。
- `state.database` 可指定数据库路径；数据库仅在当前任务启用的功能需要时打开。只读模式下拒绝修改密码等管理命令。

长期成功由 `state.known_files` 控制，和普通任务历史独立。历史待决策、目标上的增量跳过及密码/编码提示各自生效。`--force` 只绕过历史确认；若需重新解码相同目标文件，另设 `extraction.output.incremental="off"`。

v9 库首次可写打开时迁移至 v10。旧配置项 `extraction.reuse.skip_completed`、`extraction.embedded.dominant_min_ratio` 已移除；从独立 TOML 中删除这些项，按需要设置 `extraction.reuse.history`。迁移边界见[任务系统](task-system.md#状态数据库)。

## 解释与安全编辑

```bash
smartzip extract archive.zip --explain
smartzip extract archive.zip --dry-run
smartzip extract archive.zip --json
```

`--explain` 只解释配置。提取的 `--dry-run` 会打开归档，预览本层成员、实际路径及冲突，但不创建目标和任务记录。见[解压预览、整理和清理](extraction-planning.md)。

运行事件新增结构化 `Decision`，包含 `stage/action/reason/policy_key/source/detail`，用于策略跳过与需要确认的决定；已有路由、密码、编码、布局事件继续保留。任务记录保存一次配置快照，快照不含手动密码。完整事件可通过 JSON 或启用的任务历史查看。

编辑使用 `toml_edit` 保留未改字段与注释，经校验后在同目录临时写入并原子替换；通过锁文件和原文复核拒绝并发冲突。符号链接和只读文件可读取但拒绝保存。仅解析现行配置结构；缺失字段继承当前默认值，旧 `[extraction]` 资源限制布局按未知字段报错，资源限制统一放在 `[limits]`。

密码来源仅支持 `manual/known/batch/empty/database`，未接通的剪贴板来源及占位命令参数已删除；`logging.file=true` 暂不支持。逐输入输出目录、额外完整预测试、直接写最终目录均未提供配置开关。
