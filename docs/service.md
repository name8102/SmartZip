# 从服务调用 SmartZip

需要密码记忆、分卷、递归、目录布局、成员报告时，调用安装包的 `smartzip --db /绝对路径/history.sqlite service`。每个进程从标准输入读一个 UTF-8 JSON 对象（上限 4 MiB，写完关闭），标准输出是对应 CLI 命令的 JSON；必须检查退出码。内部使用同一执行器，固定为非交互模式，不加载桌面设置和外部后端，不回收源文件。不要记录请求正文。不同调用方可以使用独立的[本地密码库](archive-memory.md)，也可以直接共用同一主机上的数据库。

```json
{
  "protocol": "v3",
  "op": "extract",
  "inputs": ["/in/bundle.7z.001", "/in/bundle.7z.002"],
  "output": "/out/staging",
  "rules": {
    "recursive": true, "max_depth": 4, "keep_extensions": ["cbz"],
    "max_files": 10000, "max_output_bytes": 21474836480, "min_free_bytes": 1073741824
  }
}
```

Rust 服务优先用与安装包同版本的 [smartzip-sdk](../crates/smartzip-sdk/src/lib.rs)，无需链接解码器、数据库或引擎。Unix 下按需求启用特性：

- `client`：[Client](../crates/smartzip-sdk/src/client.rs) 使用 Tokio 监督进程，`Client::new(私有状态目录)` 对应目录内的 `history.sqlite`。用 `.with_database(绝对路径)` 指定其他私库，或 `.with_shared_database(绝对路径)` 连接[预置共享库](archive-memory.md#同机共享)，工作目录和 HOME 仍是调用方自己的。先将获准的规范路径交给 `groups`。直接解整包使用 `extract` 和 `Extraction`，布局与展开层次分别设置。选取内嵌载荷时，先用 `discover` 取得候选，再将选中的载荷交给 `catalog`，通过 `Target::Members { catalog, indices }` 绑定原始成员序号和目录版本。不要用显示行号、文件名或自行猜测的偏移代替。
- 每次尝试都有独立暂存目录，退出状态、清单及实物全部匹配才返回 `Delivery`。成员的 `present` 表示清理后仍应在盘，`deliver` 表示交付给接收方。保留的载体仍要核对，但不自动成为成品。登记完成调用 `keep()` 接管目录，否则随对象释放。不要把路径单独传给后台任务后丢弃对象。
- 单层模式下，单根归档的 `Delivery.root` 仍是该归档的输出目录。一个文件中若有多个独立归档，服务会为它们分别返回 `depth: 0`、`source: "EmbeddedFinding"` 的结果。SDK 只在各项均对应唯一所选载体、字节范围已知且互不重叠、输出目录相互独立、清单和实物逐项吻合时整体交付。此时 `Delivery.root` 是公共暂存根，保留各自子目录；不同归档可有同名成员和相同的成员索引，不能按索引合并。递归模式仍只交付叶子文件。
- 需要进度时给 `Client` 注册 `on_progress`。回调只含当前阶段、从 0 开始的嵌套深度和可选的阶段百分比；切换阶段或归档时重新计量，不能当作整批完成度。直接调用 `service` 时，解压请求设 `"events": true` 复用 CLI 的 JSON Lines 流，最终 `result` 记录内的同名字段才是报告，仍需核对进程退出状态。
- SDK 默认沿用服务的密码记忆。调用 `Client::with_temporary_password()` 后仍可读取已有候选，显式传给解压的密码不再保存或同步；这不关闭操作历史，也不影响显式 `add_password`。用 `error.downcast_ref::<ArchivePassword>()` 区分 `Required`、`Wrong` 和 `Indeterminate`，最后一种也可能是加密数据损坏。
- 需要逐层业务判断时用 [`Client::expand`](../crates/smartzip-sdk/src/client/traversal.rs)。固定与宿主驱动在同一来源内按层广度优先，兄弟按清单首次出现顺序，不按暂存路径排序。同层分组由服务在已写出成员中完成；`output_groups[].members` 是按报告顺序拼接各清单中 `written` 成员后的零基位置，必须恰好覆盖每个文件一次。回调可保留、探测、展开或保留并展开一组。每个结果叶子保留原始选区索引。只需去掉一个作品的外包装时用 `peel`；`Boundary::Layer` 拆一层，`SingleChain` 遇到多个独立组或目录分支即停。返回 `None` 表示保留来源。
- 自动递归和宿主逐层处理均用 `with_limits` 约束整个操作。根的深度为 0；`depth: 0` 只拆外包，`depth: 1` 再拆一层，边界上的内容作为叶子保留。每次打开后代候选、创建条目和写出字节都会累计计费，释放暂存不退还预算。只有遇到密码挑战才执行传入的凭据 future，之前已完成的层不会因补密码而重解。不可恢复的错误会撤销未接管的暂存；需要各自确认的作品应各自发起操作。
- `Client::with_stage_limit` 限制一次调用持有的已解码文件逻辑字节。单次服务进程内按累计写出保守准入；跨层按核验后的在盘文件扣除，单链成功清掉上一层才返还空间。它不是磁盘块配额，不含解码器内部临时文件。累计写出上限仍独立生效。
- `error.downcast_ref::<ServiceFailure>()` 提供稳定类别、问题所属阶段、范围与建议下一步，不依赖错误文本。需要把探测未命中视为失败时，`Evidence::require_archive()` 区分有限探针未覆盖（`scan_incomplete`）和深入探测无证据（`not_found`）。
- `stream`：[Decoder](../crates/smartzip-sdk/src/stream.rs) 通过原生成员流将指定成员交给调用方。写入暂存，`finish()` 成功后再发布。可通过 `SMARTZIP`、`SMARTZIP_STREAM` 固定两个可执行文件；默认在 PATH 查找。

默认特性只有序列化契约，供自行监督进程的调用者使用 `Request::selected` 和 `Report`。直接嵌入时用 `smartzip_engine::root_inputs::group_selected_inputs`、`ExplicitVolumes` 和 `CompiledRunPolicy::without_root_discovery`。

- `protocol: "v3"` 必填，服务请求和会话首帧均拒绝旧版本。升级时同步更新调用方与服务端；旧请求缺少逐层计费语义，不能改写版本号重放或尝试整包回退。默认 `inputs_mode: "authorized"` 表示一个按物理顺序授权的卷组，即使单文件也不补读相邻文件。`groups` 对绝对规范路径分组，逐组检查 `category`。`selection` 用于一次处理多个来源，仅从选区配卷；只有受信任的本地调用才能指定 `discover` 从同目录补卷。
- 用 `detect` 取得 `payloads`，探测的 `not_found` 表示没有归档证据，不等于文件损坏。一个载体有多个独立归档时，`list` 返回 `ambiguous_payload` 和候选，重试时传 `payload: 候选.id`。不要传偏移量。用 `test` 校验显式来源。
- 成员选取必须把 `list` 的 `catalog_id` 和非空 `members` 一起传给 `extract`，索引来自 `entries[].native.reference.index`。选中目录会包含严格后代，不包含同名文件。选定了载荷，还需传相同 `payload`。收到 `stale_catalog` 后重新列出，请用户确认，不要重放旧索引。全选也可带目录版本。递归仅从选中的成员出发，索引不传给下一层。
- 仅 `extract` 需要输出目录。使用新的私有目录，检查进程与 `status == "completed"`、`failed_count == 0`、根身份及 `archive_results[].manifest` 再发布。失败时可能已写入部分文件。使用 `category`、卷组的 `error_category` 和 `member_failures[].category`，不要解析自然语言。输出策略 `destination` 可选 `parent`、`exact`、`merge`，与 `layout` 分开设置。
- 默认只解一层。用 `recursive` 展开后代；`keep_extensions` 保留指定后缀；`keep_nested: false` 才删除完整交付的内部归档。`root_scan`、`nested_scan` 分别控制外层与内层隐藏扫描（`off`、默认 `auto`、`deep`）；命中后用 `root_action`、`nested_action` 选择 `all`（默认）或 `largest`。关闭扫描不接受命中动作，单层不接受后代策略。只报告用 `detect`；询问由宿主完成，传回 `payload` 或目录选区时不要另传 `root_action`。桌面和 CLI 的 `largest` 预设相当于深入扫描后取最大。`max_nested_candidates` 限制候选数。默认拒绝链接和特殊成员。详见[配置](configuration.md)与 [Rules 定义](../crates/smartzip-sdk/src/lib.rs)。
- `detect` 的 `scan_coverage` 给出输入大小、允许搜索的前缀长度、扫描器实际读取量及是否触及命中数上限；跳过隐藏扫描时为空。搜索范围不是读量：元数据回读要重复计费，已确定归档内部则可跳过。CLI 的 `--max-scan-bytes` 只裁剪搜索前缀。
- `detect`、`list`、`extract` 可设 `max_scan_read_bytes`（缺省无限，0 禁止扫描读取）。超额报 `resource_limit`，不会当成没有命中。解压计量回执 `usage.scan_read_bytes` 包含候选头和隐藏扫描的实际读取量；SDK 的 `with_scan_read_limit` 还累计一次展开中的本地探针、探测请求和失败重试。不是总 I/O 限额：分卷解析、历史指纹、后端列目录和解码不计入。
- 启用输出计量时，报告 `usage` 中的 `files`、`bytes`、`nested_candidates` 包含未交付尝试的消耗；未计量的直写路径为 null。SDK 会在补密码重试前扣除用量，耗尽后不得把剩余 0 当作无限额度发给服务。宿主逐层处理时，SDK 以 `nested_layer: true` 请求仅从获准输入中打开下一层，每个独立载荷分别占用候选额度；这不授予清理输入或发现邻近卷的权限。
- `require_name_decision: true` 或 `Client::require_name_decision()` 遇到混合或可疑名称会返回 `needs_name_decision`。检查后用 `encoding` 或 `Client::with_encoding` 指定编码，或在确认后接受自动判断。通用字节识别、文本和元数据修复不需要启动归档进程，见[名称判断](name-encoding.md)。
- `list`、`test`、`extract` 的可选 `password` 是非空单行字符串，空格原样保留。仅在验证成功后保存并建立归档关联；`temporary: true` 不保存新密码。无需持久状态时用 `--stateless` 代替 `--db`。

## 控制正在执行的解压

为一次顺序工作流创建一个 `smartzip_sdk::client::Control::default()`，将克隆交给 `Client::with_control`。使用另一份句柄调用 `request_pause()`、`resume()`、`cancel()` 并检查 `state()`。`request_pause()` 立即发送请求，返回的 Future 仅在本次暂停确认后返回 true；恢复、取消或丢弃全部句柄可使等待提前返回 false。释放外部许可前仍需在调度锁内复核状态。不要跨并发任务复用。正在识别、分组、验证交付的工作会在下个安全边界停下；解压时保留原解码会话和输出锁，等待原生 worker 停止、写入排空、释放调度名额后，才从 `Pausing` 变为 `Paused`。恢复会重新竞争资源。取消不可逆，仍需等待工作流返回，由调用方决定已经交付的内容如何处理。重启后不能从原解码位置继续。

直接监督子进程时用 `service --controlled`，只支持 `op=extract` 且 `events=true`。将请求写成单行 JSON 加换行，保持标准输入打开，随后每条指令写一个字节（无换行）：`p` 暂停、`r` 继续、`c` 取消；断开或无效指令也会请求取消。持续读取标准输出，避免阻塞进度、控制和报告。新增的 `control` 事件中 `sequence` 是本进程内从 1 开始的指令序号，`state` 为 `pausing`、`paused`、`running`（解除暂停）或 `cancelling`。只认最新指令的确认。已完成的工作可能先于控制请求返回；最终以唯一的 `result` 和退出码为准，130 表示取消。原始协议调用者自管暂存，不以取消代替回收。

只需要按索引把成员交给自有 writer 时，不必引入上面的任务模型。可在隔离进程里直接使用 `smartzip-sevenzip`，或使用同一包的 [smartzip-stream](../crates/smartzip-archive/src/bin/smartzip-stream.rs) 协议。两者共用一份原生库，不需要解析 7z 文本输出。

`smartzip-stream PATH --zip` 只接受 ZIP。`smartzip-stream PATH --tar-limit BYTES` 将 gzip、xz、bzip2、zstd 包装的 tar 作为一个目录读取；外层写入有实际字节上限的匿名临时文件，验证通过后才打开内层 tar。其他容器直接读取。临时文件位置由调用方的 `TMPDIR` 决定。

## 私有目录会话中的解压控制

`smartzip session` 在同一进程保留调用方显式授权的卷和目录。首帧为 `{"protocol":"v3","op":"open","inputs":["/in/data.zip"]}`。若只返回 `payloads`，当前尚未打开目录；选择候选，在同一请求中加上 `payload` 后再打开。默认无状态。用 `smartzip session --default-db` 接入桌面配置指定的库，或在子命令之前传 `--db /绝对路径/history.sqlite`（组共享再加 `--shared-db`）。数据库由运行进程的主机选择，不从请求接收。遇到密码挑战才读取库内候选；显式 `password` 不用其他候选代替。会话默认 `temporary: true`，只有明确设为 `false` 才在头密码或加密成员验证通过后保存，单纯列出明文目录不算验证。显式指定的编码在成功打开后记忆；未指定或 `auto` 使用已有记忆，`backend` 绕过记忆。普通 `read`、`extract` 和 `extract_partial` 不发控制事件。要在本次解压期间接收命令，将请求换为例如：

```json
{"op":"extract_partial_controlled","members":[0,1],"output":"/tmp/work"}
```

`extract_controlled` 要求整组选项都验证成功；`extract_partial_controlled` 只发布验证成功的文件，仍须逐项检查 `failed`。两者都要求绝对路径且目标不存在。每个请求和命令各占一行，保持标准输入打开。依次发送 `p` 暂停、`r` 继续或 `c` 取消。与单次 `service --controlled` 不同，这里命令也必须换行。

每次提取独立计数。例如 `{"event":"control","sequence":1,"state":"paused"}` 表示本次第一条指令已在解码器实际停下后确认；继续确认是 `running`。收到 `cancelling` 仍须等待清理。以最终一行 `{"ok":true,"files":[...],"failed":[]}` 或 `{"ok":false,"error":"cancelled"}` 等结果为准。若先完成发布，可能直接收到终态而不再有控制事件。旧指令在两次请求之间被丢弃；调用方须停止发送旧指令后再启动下一次提取。取消不关闭目录，可继续读成员或重新提取，不从上次解码偏移续跑。

## 导入选区的隐藏包探测

SDK 客户端用 `with_detection` 选择 `auto`、`deep` 或 `skip`，再对尚未确认为作品的卷组调用 `inspect`。可用 `with_nested_detection` 单独覆盖后代策略。正常包装、分卷及文件头能识别的改名包不受隐藏检测开关限制。`Evidence::should_open()` 为真只表示应交给解码器，仍须校验解包终态。单层模式适合每开一层重新判断边界的调用方。

`probe::probe` 也可直接在已打开的可定位文件上使用。自动模式只对至少 10 MiB 的文件检查头尾及有限的媒体结构边界；不命中并非完整排除。隐藏头尾均无明显标记、任意填充或超出检查范围时，请用 deep。对大量普通文件无需逐件启动探测进程。
