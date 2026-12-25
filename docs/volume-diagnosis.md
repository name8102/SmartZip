# 分卷诊断：如何判断哪一卷损坏

目标命令：`smartzip t movie.part03.rar`。可输入任意一卷，自动收集同组并选正确后端入口。输出示例：

```text
movie · RAR · Integrity failed; diagnosing volumes…
Confirmed damaged: movie.part02.rar
  Reason: packed-data checksum failed within this volume.
Suspected group A: movie.part04.rar, movie.part05.rar, movie.part06.rar
  One or more may be damaged; a failed data range spans these volumes.
Missing: movie.part07.rar
Coverage: partial; some data depends on the missing volume.
Next: replace part02 and restore part07, then test again.
```

这是示意，不是实际实验结果。建议不触发自动修复或下载。

| 结论 | 要求 |
| --- | --- |
| 确认损坏 | 证据明确属于该物理卷，例如可信边界内局部校验失败、确定的结构截断、可靠后端卷级诊断 |
| 疑似组 | 给出失败对象涉及的完整依赖范围；不能宣称组内每卷都坏 |
| 缺失 | 目录、卷序列、头部或后端明确需要的成员不存在 |
| 无法读取 | 文件存在但不能打开/读取，不直接归为内容损坏 |
| 未检查 | 因密码、缺卷、依赖、取消或预算无法检查，不等于通过 |
| 已检查范围 | 明确检查的是头部、分段或完整工作流；局部通过不等于整卷完好 |

日志中的入口路径、正在读取的卷和错误百分比均不是坏卷证明。尺寸异常只作线索；末卷较小或合法不等长卷不能被判坏。

疑似组保留 members、relation、evidence_ids 和 affected_entries。完整依赖闭包使用 `one_or_more`，仅启发式关联使用 `possible` 并保留未知范围。两个失败组 `{2,3}`、`{3,4}` 不能取交集断言 3：也可能是 2 和 4 同时坏。按依据与范围排序，不展示无校准的“损坏概率”。

RAR partNN/旧 rar+r00 与字节切分通常从首卷打开；原生 split ZIP 从末段 .zip 打开。缺首卷或目录时总卷数可能未知，不因不存在下一个编号就虚构缺卷。任意 .001 文件仍需内容证据才能认作归档。

不先跑一次同样昂贵的 probe/test 再完整 test。密码轻量验证只在后端可靠支持时使用；否则 test 可承担验证。损坏报告必须保留已检查对象和范围，发现第一处错误后继续其他独立检查；有缺卷时仍可校验现存卷的独立部分。

## 格式策略

### RAR

RAR5 有头部 CRC，非末尾跨卷文件分段可有本卷 packed-data 校验；末段与加密场景的校验语义不同，不能统一计算“整卷 CRC”。[RARLab 规范](https://www.rarlab.com/technote.htm)

保留 UnRAR 原始卷级诊断，使用有界只读 RAR5 结构/分段校验器生成确认依据。外部日志可能包含伪造文件名，首版不单凭文本提升为确认坏卷。局部确认前验证 block 边界、split 标记、元数据和加密前提。坏头导致长度不可信时停止该解析链，不能用错误长度继续归责别的卷。RAR4 首版保留后端完整测试和原始诊断，本地不解析 RAR4 校验；不能建立可靠范围时输出候选或 unknown。

某跨卷文件在读取末卷时出现总校验错误，不足以证明末卷坏。只有局部证据才能确认具体物理卷。

### 7z

7z 描述 packed streams、folder/coder 关系与可选 digest，这些不是物理卷边界。[7-Zip 格式说明](https://raw.githubusercontent.com/ip7z/7zip/main/DOC/7zFormat.txt)

用只读虚拟分卷 reader，避免合并整套大文件。验证头部后解析 packed ranges，将失败流映射到卷；独立校验范围完全位于单卷且参考元数据可信时才确认该卷。多输入 stream 必须全部纳入依赖。

solid 文件共享解码依赖，只有坏文件名时应扩大到相关 folder，而非按解压大小或进度比例猜压缩偏移。元数据加密/缺失导致无法映射则报告 unknown。缺卷或原始分段长度不确定时，不能直接把当前文件大小前缀和套入原始逻辑偏移，误指后续健康卷。

### ZIP

原生 split ZIP 有磁盘号和 local header 偏移，通常末段名为 .zip，且规范允许不同段长；与 .zip.001 的字节切分不同。[PKWARE APPNOTE](https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT)

结合目录、ZIP64、local header、descriptor 定位 entry 的压缩数据范围。跨卷失败给候选组。还须考虑参考 CRC 本身所在的目录可能损坏：不能证明元数据可靠时，把其所在卷纳入候选。目录不可恢复时诚实报告无法建立完整范围。

## 证据归约与密码边界

Evidence 至少记录 id、kind、adapter/版本或校验器来源、对象身份、逻辑/物理范围、参考校验值位置、密码前提、元数据可信度、可脱敏摘要。

kind 包括局部校验失败、头 CRC 失败、结构截断、后端卷校验错误、entry 校验错误、解码错误、缺失引用、读取失败、尺寸异常；各类证据能提升到的强度必须明确编码。

- 缺卷后的级联 CRC/Data Error 保留在后端 pass，归约时按 missing 阻断，不额外确认其他卷损坏；允许独立局部证据发现并存损坏。
- 密码错与损坏无法区分时保留 indeterminate，不保存密码、不记猜测失败；独立于密码的坏卷证据仍可输出。
- 两后端同意不自动升级为 confirmed，冲突也不能静默覆盖；不同路径的 7z 可能共享同样限制。
- ZIP 使用 directory disk/offset/raw-name 与 local header 校对；7z 对同名文件保留所有匹配 folder 的依赖组，不挑一个猜测。乱码或名称无法匹配时扩大范围并标记原因。
- 文本解析按已验证版本与日志上下文进行，路径须对应组内成员；未识别文本保留原始诊断。文件名伪造日志不能生成确认损坏证据。
- 成员大小、mtime、身份在诊断中变化时标 input_changed，相关跨阶段结论失效。

## 手工补卷和跨目录读取

先看候选，不用改名、复制或拼接文件：

```sh
smartzip detect 配图②.png --parts --json
smartzip list 首页.jpg --volume ../其他目录/中段.dat --volume tail
smartzip test 首页.jpg --volume ../其他目录/中段.dat --volume tail
smartzip x 首页.jpg --volume ../其他目录/中段.dat --volume tail -o 解压结果
```

`--parts` 只报告分组证据，编号顺序、7z 声明的总长度、ZIP 盘数、裁掉的无关前后缀、编号跳跃或多个假设，不代表数据已校验。常规自动识别支持中间卷、全角/圈号/中文序号和下载副本。已显式指定时，位置参数必须是唯一的物理首卷，后续 `--volume` 按物理顺序重复，包含 ZIP 最后一盘；不再发现相邻来源，其他目录也可以。原生跨盘 ZIP 从末盘打开；7z 和 ZIP 等按字节切分的归档在读取时虚拟拼接。重名、硬链接别名、符号链接及选后替换的卷不能当成不同成员使用。

明确缺卷和无法消歧的普通解压分别返回 `incomplete_volumes` / `ambiguous_volumes`，不把首卷当独立 Split 文件复制。补齐后再试，或转到[损坏内容抢救](integrity.md)。TAR、Zstd、gzip、bzip2、xz 等通用字节流一般没有物理卷表，连续编号只能辅助识别；请核对末卷。无法证明总长时保留所有源卷，成功列目录不保证全部可解压。

SDK：`smartzip_engine::volumes::ExplicitVolumes::ordered(paths)` 按物理顺序绑定，`.volume_set()?` 提供源快照及结构问题，普通任务用 `SmartZipEngine::with_explicit_volumes`。GUI 可用 `root_inputs::group_root_inputs` 的 `candidates` 保留物理顺序，`members` 是去重后的并集，不能当分卷顺序。桌面 SDK 的 `OpenOptions::local` 允许同目录发现；服务用 `OpenOptions::authorized(paths)` 或 CLI `session`，只读取调用者提供的文件。标准卷名可任意顺序（包括主卷 .zip 在先），改名组按显式顺序。低层 `OpenOptions::new` 直接接受有边界的源视图，供已规划的读取和诊断使用，不代表完整性已经确认。改名组、非标准跨目录卷组和载体不可直接写回。

用户指定的文件不因扩展名或内嵌载荷占比小而排除。递归时根据根部清单和必要成员区分 Office、OpenDocument、EPUB、APK、JAR、Windows 应用包；把普通 ZIP 改名为文档或图片不阻止展开，备份目录内散落的清单也不算业务容器。已确认的分卷组优先于卷内裸露的归档签名。
