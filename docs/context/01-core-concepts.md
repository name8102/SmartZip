## Core Concepts

| Term | Definition |
|------|------------|
| **ArchiveExecutor** | 面向 `SmartZipEngine` 的归档执行接口，定义 `probe` / `list` / `test` / `extract`。`BackendRouter` 实现此接口，封装 adapter 发现、能力选择和 fallback。 |
| **ArchiveAdapter** | 面向 `BackendRouter` 的后端 adapter seam。每个官方 7-Zip 原生库或 Unrar 外部程序实例都是独立 adapter，并保留自己的身份和能力，不在进入路由前合并。 |
| **7-Zip 格式能力** | 注册时通过原生库接口枚举 handler 与 decoder；缺少 RAR handler 或解码器的构建不参与 RAR 路由。7-Zip 的 `Rar`、`Rar5` 均映射为 `ArchiveFormat::Rar`。 |
| **AdapterCapabilities** | 路由实际消费的 adapter 元数据：支持的 operation、读取容器，以及密码和字符集覆盖能力。运行时 UnsupportedCodec/UnsupportedContainer 仅进入任务级负面缓存，不持久化假设性的 profile 规则。 |
| **ArchiveFacts** | 路由需要的归档事实：容器和可选 codec 字符串。事实不包含假设性的后端策略。 |
| **ArchiveRequirements** | 当前调用方的具体路由要求：是否提供密码、是否覆盖文件名字符集，以及已观察的 codec 字符串。 |
| **RoutePlan** | 针对单个归档和 operation 生成的可解释 adapter 顺序，记录容器、候选、排除原因与 fallback 规则。list/test/extract 分别规划；同一任务复用 facts 和 extract 顺序。 |
| **SmartZipEngine** | 解压、检测、浏览和完整性校验的工作流编排器。自身不持有后端、密码服务等依赖——由调用方（CLI/GUI）注入。 |
| **ExtractionCandidate** | 待解压候选条目。包含路径、深度、来源类型、检测格式、内嵌偏移等。 |
| **CandidateSource** | 候选来源枚举：`RootInput`（用户直接输入）、`ExtractedFile`（解压产物中找到的）、`EmbeddedFinding`（扫描器在二进制偏移处发现的）。 |
| **Root scan** | 用户直接输入的文件应尽可能解压。空搜索窗口后继续扫描直到文件末尾；命中归档头后完整解析其范围，再从归档末尾继续搜索。窗口不限制前缀、归档间隔或已命中归档的长度。默认不设载荷最小值、嵌套扫描字节数或 finding 数量上限；业务容器跳过只用于自动嵌套发现。解压资源预算独立生效。 |
| **PayloadRef** | 在一个获准来源快照内标识一个归档。显示的偏移和长度不构成打开授权；使用时重新解析不透明 ID。 |
| **目录版本和成员** | `catalog_id` 和原始成员序号绑定一个版本的选区；同路径的文件和目录仍然是不同成员。切换名称视图不能把旧序号套用到不同来源。 |
| **Recursive extraction** | 只从当前层可用成员继续发现；根的序号不传给子包。载体内并列的物理范围不增加深度，打开已提取的子归档才增加深度。 |
| **VolumeSet** | 按顺序组成同一逻辑归档的一组文件；它与同一载体中的多个独立载荷不同。 |
| **DestinationIntent** | 目标是父目录、最终根、已有合并位置，还是每个来源旁边。它与内部包装层是否折叠相互独立。 |
| **ExtractionPlan** | [规划器](../../crates/smartzip-engine/src/planning/mod.rs) 在写入前确定选区、包装、目标及冲突动作。预览不是覆盖授权；提交前仍需重验目标。 |
| **输出与回收** | 已验证成员可独立发布，不能将非空输出视为整组成功。显式回收还需检查来源版本、选区、复用证据和后代结果。见[提取策略](../extraction-planning.md)。 |
| **Delivery** | SDK 独占私有暂存，按 `present` 核对实物、按 `deliver` 提交给宿主；接管前须登记业务意图。见[服务接口](../service.md)。 |

### 原生归档数据流

`ArchiveInput` 描述文件范围和选定卷映射；库直接读取视图，只有 Unrar 才按需物化路径。`EntryRef` 绑定来源快照、库实例与原生索引，编码切换只重建名称视图。原生 worker 一次打开后共享目录、安全规划和批量解码；父进程控制写出、显式预算和 manifest，engine 不再重复扫描原生输出树。完整性报告 schema 2 区分 Native、Process 与 Host 证据。
