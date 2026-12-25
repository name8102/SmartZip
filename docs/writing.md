# 创建和修改归档

桌面程序、CLI 和 Rust 调用方共用 [write](../crates/smartzip-archive/src/write/mod.rs)。内容由独立的 `smartzip-archive-worker --write` 进程处理：[官方 7-Zip 动态库](native-sevenzip.md)负责读、写和校验，Zstandard 编码使用 libzstd。只需部署现有 worker 和库，无需安装 7z 命令。

## 创建

```sh
smartzip a 照片 说明.txt -o 旅行.7z --level 5 --solid true
smartzip write 项目 -o 源码.tar.zst --exclude '**/target' --contents-only
smartzip write 图集/* -o 输出目录 -f zip --group separate
smartzip write 甲/*.jpg 乙/*.jpg -o 输出目录 -f zip --group by-directory --template '{index}-{name}.{format}'
smartzip write --list-formats
```

- 默认合并为一个文件，保留各输入的名称及目录结构。`separate` 每个输入单独压缩，`by-directory` 按直接父目录分组，后两种要求已有输出目录，默认文件名为 `{name}.{format}`，格式默认 7z。同名组先报错，可用 `{index}` 区分。各组独立提交；部分失败退出码为 2。
- `--include` 和 `--exclude` 可重复，匹配带输入根名称的归档路径。用 `**` 跨目录；匹配目录也匹配其子项，排除优先。过滤后用 `--contents-only` 去掉输入目录本身，或用 `--flatten` 只保留文件名。再用 `--prefix` 加相对目录。重名不静默覆盖。
- 7z、ZIP、TAR、WIM、tar.gz、tar.bz2、tar.xz、tar.zst 可装多个成员；gz、bz2、xz、zst 只能装一个文件，不保证保留名称、时间与权限。纯 TAR 和 WIM 不提供压缩等级。ZIP、7z 和 TAR 系列保留空目录、普通权限、执行位以及指向本次所选内容的安全相对软链；不跟随软链。硬链接有两种情况：本地多链接文件按独立文件写入，在报告中提示；已有 TAR 中的硬链接可以解压，但不支持保留该关系的重写，更新时拒绝把它变成空文件。越界、悬空、链式软链和特殊设备会明确失败。WIM 不保证保留 Unix 权限。
- 用 `--list-formats` 查看[能力表](../crates/smartzip-archive/src/write/capabilities.rs)。按格式选择 `--method`、`--level`、`--dictionary-bytes`、`--threads` 和 `--solid true|false`。字典等设置还取决于具体算法。可重复传递 `--property NAME=VALUE` 指定对应格式的原生 ISetProperties 参数，例如 7z 的 `--property 0fb=64`。不是 shell 或 7z 命令行，保留参数和不支持的组合会报错。Zstandard 支持等级 0–22（0 为库默认）及线程数。
- `--dry-run` 只输出计划清单，不会写归档；它不试运行编码器。`--json` 返回各组结果数组，`--events` 按行输出进度和结果。实际创建始终在发布前重新打开并校验，不自动删除输入。

## 编辑和转换

```sh
smartzip manifest 原件.zip --digest
smartzip u 原件.zip --rename '0=图片/封面.jpg' --replace '2=编辑后的文件' --delete 3 --mkdir 空目录 --comment '第二版' --dry-run
smartzip u 原件.zip 更新内容/ --mode newer -o 新版.zip
smartzip convert 新版.zip -o 传输.7z --volume-bytes 104857600
smartzip u 传输.7z.001 --volume-bytes 209715200
smartzip convert 传输.7z.001 -o 合并.7z
smartzip compare 新版.zip 合并.7z
```

`manifest` 返回原件的零基 `original_index`，与界面排序及同名成员无关。`--digest` 校验内容并附带 BLAKE3。`compare` 比较成员名、文件或目录类型和解压后的内容，重复名称按组比较，不比较压缩方式和时间。

`update`（`u`）省略 `-o` 时更新原件；创建和另存默认不覆盖，需显式 `--overwrite`。只读格式、嵌入归档或有无法确认的尾部数据时，另存为受支持的格式。可用 `--recompress` 强制重编码；`convert` 总是重编码。`--comment` 编辑 ZIP 整包注释，空字符串清除；不编辑则按原字节保留。一般添加按归档内路径匹配，`--mode` 可选 `add-or-replace`、`newer`、`existing-only`、`new-only`，不会镜像删除本地不存在的成员。

有顺序要求时用 `--edits changes.json`，例如：

```json
[
  {"op":"rename","index":0,"name":"新位置/文档.txt"},
  {"op":"copy","index":0,"name":"副本.txt"},
  {"op":"replace","index":0,"path":"已编辑.txt"},
  {"op":"add","path":"本地目录","name":"附件"},
  {"op":"delete","index":1}
]
```

编辑引用的是原件索引，不会因删除其他项而改变；移动目录树需把所有受影响的原始成员作为一组修改。保留同名冲突时不会保存，先重命名或删除相关项。Rust 调用方在打开原件时 `Source::capture`，用 `EditHistory::push` 记录每组编辑，支持 `undo` / `redo`。将 `edits()` 放入 `WriteRequest`，用 `preview` 查看结果，`execute` 一次提交。仅成功后清空待保存操作、重新读取索引并释放已用完的外部编辑副本。

### 加密和集成

`--source-password-stdin` 从标准输入读原件密码，`--password-stdin` 读输出密码；同时使用时依次各一行。比较时 `--passwords-stdin` 按左右顺序各一行。不要把密码放入命令行、任务快照或日志。ZIP 写 AES-256；7z 可加 `--encrypt-headers true`。默认延续加密；明确传 `--decrypt` 才可将已加密内容另存为明文。

`smartzip write --json-stdin` 只创建单个新归档：从 stdin 读取一份 JSON（上限 64 MiB），不支持编辑、覆盖、分卷或额外动作。路径相对于进程工作目录，宿主先授权输入和目标位置。例：

```json
{"inputs":["报告.pdf","附件"],"output":"结果.zip","options":{"format":"zip","level":5}}
```

成功时 stdout 只有一个对象，包含 `outputs`、`members`、`bytes` 和 `warnings`；失败时非零退出，错误写 stderr。设置 `options.files_only=true` 禁止目录和链接。服务如需加密，在 stdin 请求的 `options.password` 传入用户提供的密码。请求仅用于运行时；同步配置使用 `WriteOptions::preset()` 和 `from_preset()` 的白名单，后者拒绝未知字段、密码和本地路径设置。

## 失败与恢复

原件在写入前和提交前核对版本。普通文件在目标目录的私有暂存中编码、校验，再原子发布。写入中取消会停止 worker；已进入最终发布时不会强行中断提交。转换、复制和压缩 TAR 可能需要额外临时空间；默认中间解压预算 64 GiB，可用 `WriteOptions.max_unpacked_bytes` 调整。

目标卷空间不足时，写入 SDK 返回 `io::ErrorKind::StorageFull`。如果在生成新归档时写满，未提交的输出不会替换原件，释放空间或换目标卷后重新保存即可。解压则可能只完成部分成员；见[实测与复现](archive-roundtrip.md)。

分卷为连续字节切片，从 `.001` 开始；重分卷请显式传入原第一卷和新卷大小。分卷发布需要目标文件系统可创建硬链接。多文件不能一次原子替换，发布前保留原卷和恢复日志，最后才发布第一卷。常规错误会尝试回滚；若进程在提交中断或自动回滚失败：

1. 停止对此卷组的写入，保留目标旁的 `.smartzip-save-*` 目录和本机登记。不要只凭目录名、`new-0` 或 `journal.json` 判断可删除。
2. 仅在状态为 `Interrupted` 时用 `smartzip recover-write /完整路径/.smartzip-save-xxx` 回滚。回滚前核对每个目标、备份和暂存卷；有外部更改时拒绝覆盖。中断后恢复的是整组原卷，不会把编码中途的数据发布为成品。
3. 检查卷组后再显式清理。已发布的卷组不会回滚。缺少本机记录、旧版本遗留、登记或内容不匹配的目录须自行核实，可能包含解密后的临时文件。

宿主通过管道通知 worker 自己仍在运行；宿主被强制退出时，写入 worker 也会退出。宿主和 worker 各自持有共享文件锁；清理和回滚必须取得独占锁。私有登记位于应用数据目录的 `save-recovery`，显式设置 `SMARTZIP_CONFIG` 时改用该配置文件旁的 `.smartzip-recovery`。登记仅保存操作位置、文件身份、内部暂存标识和提交日志摘要，不写密码、成员清单或编辑请求。无 HOME 或登记目录不可用时仍可正常写入，使用当次操作的临时登记；异常中止后不能据此自动认领残留。

Rust 调用方使用 `smartzip_archive::write::known_residues()` 枚举已登记操作，或 `list_residues(parent)` 检查指定目录的直接子项。请在后台线程调用。仅 `SaveState::Discardable`、`Published` 和 `Restored` 满足 `can_cleanup()`；`Active` 不可操作，`Unverified` 仅提示。`recover(stage)` 和 `cleanup_residue(stage)` 均会重新取得锁并核对身份，不能用旧预览绕过检查。此功能只管理创建、更新和转换归档的暂存，不查找解压缓存、用户导出的文件或外部编辑工作副本。

### 本地验证

```sh
cargo build --locked -p smartzip-archive
cargo test --locked -p smartzip-archive --lib write::
cargo test --locked -p smartzip-archive --test write --test save_residues -- --include-ignored
cargo test --locked -p smartzip-cli --test write -- --include-ignored
```

真实读写测试需在带 7-Zip 动态库的开发环境运行。另可用独立读取器检查目标数据，例如 `7zz x -so output.7z` 或 Python 的 zipfile、tarfile；这些工具不是运行时依赖。
