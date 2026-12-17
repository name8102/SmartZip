# 目标卷名称兼容设计

这是跨平台设计目标，并不表示每种卷和后端都能自动修复。当前提交规则见[任务系统](../task-system.md)。危险路径不能通过清洗变成合法输入。先区分名称分量过长、完整路径或 API 限制、后端无法唯一选择成员三种情况。在其他目录解压再改名不能解决分量过长。

## 目标策略

### 配置和探测

新增统一配置 `output.path_mode = "native" | "portable"`，默认 `native`，随任务策略快照冻结。CLI/GUI 复用配置解析；策略是命名约束，不承诺输出可被所有旧应用打开。

对实际输出父目录打开句柄后探测，而不是按当前操作系统猜文件系统。不存在的输出父目录先由可信的用户输出根逐级创建。允许用户选择的输出根本身经系统解析到真实目录，此后固定根身份；归档提供的分量不得重新选择根。

记录目标卷/根身份、文件系统类型、大小写/规范化规则、限值来源和置信度。staging 建在最终父目录所在卷；提交前复核根身份。目录级大小写规则按实际父目录求值，新建子目录也需要确认，不能只缓存一个卷级布尔值。

| 目标 | 分量预算 | 名称比较与访问 |
| --- | --- | --- |
| Linux/Btrfs | 255 **字节**，探测实际目录作为证据 | 精确输出字节；受控路径采用目录 FD 相对访问。[Linux 定义](https://github.com/torvalds/linux/blob/master/include/uapi/linux/btrfs_tree.h) |
| macOS/APFS | v1 采用 255 UTF-16 单元作为**应用保守预算** | 有效 UTF-8；分别考虑大小写与规范化等价；创建结果是最终依据。[Apple DTS](https://developer.apple.com/forums/thread/726970) |
| Windows/NTFS | `GetVolumeInformationW` 的最大分量长度，按 W API 的 UTF-16 单元计 | 目录大小写规则；不主动把 NFC/NFD 合并。内部使用绝对 verbatim 路径。[卷信息](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getvolumeinformationw)、[目录大小写](https://learn.microsoft.com/en-us/windows/wsl/case-sensitivity) |
| 未知 POSIX/网络卷 | `fpathconf` 的已知字节限值，未知则保守预算并保留探测状态 | 不假定大小写敏感；受控排他创建验证。无法提供所需语义时明确失败 |

`fpathconf` 前清零 errno：返回 -1 且 errno 为 0 表示“不确定”，不能转成巨大无符号上限；探测失败与未知分开记录。[接口说明](https://man7.org/linux/man-pages/man3/pathconf.3.html)

APFS 的 UTF-16 预算是本应用选择，不是 Apple 的正式底层计量规则。普通 Unicode 库的比较键也只是预筛选，不能代替文件系统比较；Apple 的 APFS 指南是历史资料，应结合支持版本上的实测确认。[APFS 文件名说明](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html)

`portable` 在实际卷限制上叠加：有效 UTF-8、每分量不超过 255 UTF-8 字节、Windows 安全名称、保守大小写和规范化等价检查。实际卷有更小限制时取交集。它降低中文/emoji 可用长度，且不保证完整路径或未知网络卷通用。

### 最小模型

以下为类型草案，不是可直接编译的接口；最终字段随实现测试收敛。

```rust
struct TargetPathPolicy {
    version: u32,
    mode: PathMode,
    target: TargetIdentity,
    fs_kind: FsKind,
    component: ComponentBudget, // 值、计量单位、来源、置信度
    access: PathAccessStrategy,
    comparison: NameComparison, // 可按父目录求值
    invalid_names: InvalidNameRules,
}

enum LengthMetric { Utf8Bytes, Utf16Units }
enum PathAccessStrategy { PosixDirRelative, WindowsVerbatim }
enum PolicyConfidence { Known, Conservative, Unknown }
```

文件系统约束和后端/API 能力分开建模。不能因为 POSIX writer 可逐级访问，就声称外部 `7z`、扫描器或 GUI 打开动作也能接受任意完整路径。

Windows 名称清洗包括非法字符、控制字符、尾部空格/句点、带扩展名的设备名；覆盖官方列出的 `COM¹`、`COM²`、`COM³`、`LPT¹` 等形式。`:` 不能在成员中变成 ADS。即使 verbatim API 接受某些 Shell 不友好的名称，v1 也应用上述应用层规则。[Windows 名称规则](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)

## 确定性映射

### 路径树与冲突

先构建整包逻辑 trie，包括隐式目录，父节点只映射一次。目标比较只作用于输出名称，不能先按目标大小写把两个不同的归档目录合并。

处理顺序为安全解析、结构冲突、名称清洗/长度、目标等价冲突、完整路径/API 检查。普通同名文件/目录类型矛盾（如 `a` 是文件，同时存在 `a/b`）返回 `name_collision`，不悄悄改变层次或丢文件。

v1 的重复**文件**路径一律拒绝为 `name_collision/duplicate_entry`，包括安全规范化后的重复；重复目录声明仅在类型及元数据兼容时合并。即使 ZIP 能按索引读取，也暂不引入 first-wins / last-wins 策略。两个不同名称在目标上等价时，则分别加确定性后缀保留两份。

碰撞组中所有相互等价的原始节点都改名，避免“枚举第一个保留原名”的顺序依赖。未改名的兄弟名称先保留；生成候选若撞到它们，继续扩展自己的哈希。每轮均重新检测兄弟节点等价性。

### 名称算法 v1

输出形式：`<stem>~<hash><extension>`。

1. BLAKE3，域 `smartzip-path-v1`，输入采用长度前缀编码的来源类型、组件序列和节点类型；真实 raw name 可得时用原始组件前缀。不包含 staging 名、枚举序号、密码或随机数。
2. 哈希先取 80 bit，小写 Base32 16 字符；遇到冲突依次扩展到 96、128、256 bit。每次扩展重新计算 stem 预算。
3. 清洗发生变化、超预算或目标语义冲突均添加哈希。所有后缀、点和扩展名计入限制；不能先截到 255 再追加后缀。
4. 按扩展字素簇边界保留最长 stem；绝不使用 Rust `chars().take(n)` 代表字素簇，也不切断 UTF-8。一个字素簇都放不下时使用纯哈希名称。
5. 目录无扩展名特权。文件优先保留最后一个扩展名；`.gitignore` 视作完整 stem。v1 不猜测复合扩展名。扩展名自身过长时先在其字素边界缩短，再必要时丢弃；记录变更原因。
6. 非法字符替换、尾部清洗及保留名处理完成后再次验证，确保不产生空名、`.`、`..` 或新的设备名。
7. 连最小可用哈希名也放不下，返回 `name_too_long`。满长哈希仍发生碰撞则返回 `name_collision`；不退化为随机后缀或覆盖。

纯规划器可注入哈希实现，方便验证人工构造碰撞。正常输出 Unicode 不强制改写成 NFC/NFD；规范化主要用于比较。v1 输出使用可靠解码后的 Unicode，POSIX 原始非 UTF-8 字节保真属于另一个显式能力，不能通过 lossy 解码默默合并。

### 创建时确认和回退

对于保守/未知比较语义，在隔离 staging 中先按稳定节点顺序创建目录和零长度普通文件，验证实际命名空间；文件内容尚未解压。记录节点对应的真实文件身份，FD 数量有界，重新打开时不跟随链接并检查身份。

预筛选未发现的 `EEXIST` 必须按原计划追踪的对象确认：如果是同一已知目录可复用；若是两个节点的实际等价冲突，重新规划该碰撞组；来源未知的文件/链接属于环境变化，不能直接信任或覆盖。重规划命名空间时尚无数据，可关闭句柄、清空并重建，最多 4 轮；超限明确失败。

单分量创建得到 `ENAMETOOLONG` 时，以稳定预算阶梯重试：原预算的 3/4、1/2、1/4，再到 ASCII 哈希名（扩展名能放下才保留）。失败原因必须确认为名称限制；权限、磁盘、取消、普通 `EINVAL` 等不得误判为“再截短”。每次变化都重新校验兄弟碰撞。错误码表按平台/操作建立，不通过一条本地化 stderr 猜测。

实际创建接受的映射冻结后才生成批量选择/排除集合。运行中出现新环境冲突时丢弃 attempt 并有限重试，不在已写好的树中随意修改祖先。事件记录的是实际最终映射，预检计划需要标明 tentative。

## 验证场景

### 规则测试

- UTF-8 字节与 UTF-16 单元、字素簇、组合字符/ZWJ emoji、超长扩展名、纯哈希退化。
- Windows 设备名/扩展名/上标数字、尾部空格/句点、ADS；portable 与目标更小限值交集。
- 共享长目录、隐式目录、不同 raw 名解码同名、规范化及大小写等价、生成名与原名相撞、人工哈希碰撞。
- 重排清单后结果稳定；重复文件/目录与文件作为祖先；GBK/Shift-JIS 的分隔字节边界。
- 实际创建反馈导致重规划，次数有上限；磁盘/权限失败不触发缩短。

### 真实文件系统与后端测试

| 环境/行为 | 必须验证 |
| --- | --- |
| Btrfs | 255/256 ASCII 字节；85/86 个三字节字符；63/64 个四字节字符，以上均计入扩展名；实际检测卷类型 |
| APFS | 长中文、代理对预算、NFC/NFD、大小写敏感/不敏感卷、实际创建回退；不以 Linux 模拟替代 |
| NTFS | 255/256 UTF-16 单元、emoji、保留名、目录大小写标志、UNC、超过 260 的路径；真实 W API |
| 深路径 | Linux/macOS 超单次路径参数限制后的写入、遍历、递归发现、输入提取、提交和清理；Windows 接近扩展路径边界 |
| 7-Zip | ZIP/7z solid/non-solid、唯一选择/排除、空目录、整棵长目录、特殊选择器、重复名称、多选 stdout、实际大小/CRC、输入变更 |
| 事务 | 内容中途失败、错误密码、取消、磁盘写满、目录碰撞、外部替换、清理失败；失败不得暴露未验证内容，已发布成员保留 |
