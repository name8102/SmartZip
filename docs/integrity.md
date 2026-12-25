# 校验与抢救

`smartzip integrity` 和 [Rust 接口](../crates/smartzip-engine/src/integrity.rs) 只读来源，不要求本地数据库。加 `--json` 得到一次完整报告。退出码 0 表示请求的范围通过，2 表示已有结果但有未通过、未检查或结构异常，1 表示无法完成命令，130 表示取消。

## 文件

```sh
smartzip integrity hash image.iso --algorithm sha256
smartzip integrity manifest ./files ./checksums --algorithm blake3
smartzip integrity verify ./files ./checksums
```

支持 SHA-256（默认）、BLAKE3 和 CRC32。清单以根目录为基准，按路径排序，记录普通文件，不跟随软链接，不覆盖已有清单。使用 GNU 风格的文本或二进制校验行；首行 `# smartzip blake3` 等用于指明算法。无声明的 64 位十六进制串按 SHA-256、8 位按 CRC32 处理。校验报告区分内容不符、缺失和不可读，不将清单之外的新增文件算作错误。拒绝重复路径、绝对路径、上级路径以及超过 10 万条或 64 MiB 的清单。

## 归档

```sh
smartzip integrity check --quick a.zip b.7z
smartzip integrity check a.zip --members 0,2
smartzip integrity check --recursive --max-depth 5 a.zip b.7z
smartzip integrity check /a/part-one --volume /b/part-two
smartzip integrity recover damaged.zip ./rescued --keep-incomplete
smartzip integrity recover damaged.zip ./rescued --retry
```

- 快速检查只确认卷序列、打开和读取目录，**不是数据校验**。完整校验按目录中的普通文件检查；用 `--members` 指定单个外层归档的零基原始索引，而非按名称匹配。递归只打开已验证的内部文件，结果的 `chain` 可定位各层。需要密码时用 `--password-stdin` 提供一行已知密码，不写入报告、不传给内层归档。普通批次中其他归档会继续。
- 只给一个卷时按本地相邻文件收集；跨目录或改名时给首卷，再按物理顺序重复 `--volume`。缺失、不可读、确认损坏和疑似组分别报告；疑似组不表示组内所有卷均坏。更详细的物理范围说明见[分卷诊断](volume-diagnosis.md)。
- 递归默认最多 8 层，可设至 32 层。一次检查最多调度 1024 个归档、10 万个普通成员，默认按 8 GiB 解码规模限制检查或抢救，CLI 可用 `--max-output-bytes` 调整（0 不限）。递归使用自动清理的私有暂存目录。远端服务不可将此本地自动发现入口当作文件授权，必须使用显式卷映射的会话。
- 首次抢救要求输出目录不存在。验证成功的文件进 `verified/`，映射和摘要见 `recovery.json`。目录结构已损坏但仍可读取局部记录时，只有原生逐项成功、明文长度和 CRC 再次匹配才可保留，并报告结构异常；无法证明目录完整。目录彻底不可读、没有可解码记录时不会臆造数据。
- 显式加 `--keep-incomplete` 后，只有明确未加密且解码器报告数据、CRC 或末尾截断错误的非空字节，才隔离为 `incomplete/索引.partial`。它们可能损坏或不安全，不计为成功。密码不确定、流读取失败、未检查、取消等不保留残片。
- 在原位置替换或补齐分卷后使用相同输入和目录加 `--retry`。只复用上次恢复中索引、路径、大小、CRC 仍匹配的明文文件，并重新读取核对 BLAKE3 和 CRC；其余重新解码。新结果以 `retry-000001/` 等独立代次提交，旧文件和隔离区均不覆盖。只有部分成功时仍应保留原始卷；工具不会修写或删除它们。

## 为什么不自动重建缺失卷

这里的抢救只提取已有数据，不使用 RAR 恢复记录、REV 或 PAR2。当前 7-Zip 后端没有提供这些专用修复操作。需要借助其他工具时，请先复制原始卷和冗余文件，在副本上修复，再校验或提取。

- **RAR / REV**：实查本机 UnRAR 7.30 beta 2，没有独立的修复或重建命令。[UnRAR 的 REV 实现](https://github.com/pmachapman/unrar/blob/master/recvol3.cpp)会按命名规则查找卷，并可能重命名和创建文件，不能直接对用户原目录调用。完整 RAR 的试用包也不能默认嵌入分发，见[官方许可第 3 条](https://www.rarlab.com/license.htm)。
- **PAR2**：[par2cmdline](https://github.com/Parchive/par2cmdline)已有独立的校验和修复命令，是更可行的外部工具候选。但当前包不含该工具，也没有隔离副本、限制其可访问的文件、核对恢复结果及验证真实冗余样本的集成。只加一次进程调用不足以保证不改动原件，本轮不引入。
