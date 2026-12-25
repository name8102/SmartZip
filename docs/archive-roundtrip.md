# 写入和提取边界实测

2026-12-25 在 macOS 27.0.1、7-Zip 26.06 动态库、真实 debug worker 下运行[端到端测试](../crates/smartzip-engine/tests/archive_roundtrip.rs)。测试只用新建的临时目录和归档。

- **输出卷写满**：用容量仅 32 MiB 的空白 HFS+ 镜像写入 36 MiB 文件（存储模式）。ZIP、7z 分别测试新建和原地更新，四次都从操作系统收到空间不足，SDK 返回 `StorageFull`。新归档未发布、旧归档逐字节不变、没有暂存残留。这是编码过程中写满，不代表多卷最后提交阶段的所有故障；后者见[写入恢复](writing.md#失败与恢复)。
- **解压中途写满**：同一镜像解压先小后大的 ZIP，只发布第一项，第二项和任务报告均为 `no_space`，整体为 `Partial`。即便开启保留不完整文件，写满时也不再保留占用空间的半份数据。未触发回收，源 ZIP 摘要不变；换有空间的目录重新提取成功。
- **文件属性**：ZIP、7z、TAR、tar.zst 创建后添加目录并重新保存，再经完整解压工作流核对。文件可执行位（0751）、目录模式（0750、0755）、整秒修改时间、空目录、相对文件和目录软链（含指向同一归档内父级目录下的目标）均保留。未验证纳秒精度、软链自身时间、ACL 和扩展属性。外部 tar 生成的硬链接提取后指向同一 inode；保留此成员的更新被拒绝，原件不变。磁盘硬链接作为输入时另行验证两个名称下的内容和一次降级提示。

## 复测

在开发环境内运行，Unix 属性用例需要 `tar` 制样：

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo build --locked -j3 -p smartzip-archive --bin smartzip-archive-worker
export SMARTZIP_ARCHIVE_WORKER="${CARGO_TARGET_DIR:-$PWD/target}/debug/smartzip-archive-worker"
cargo test --locked -j3 -p smartzip-engine --test archive_roundtrip
```

磁盘不足测试默认忽略。只在 macOS 上额外运行下列子 shell，不要把测试变量指向已有卷。测试会检查临时路径、设备号和卷容量；没有测试变量时不会尝试写满磁盘。

```sh
(
  set -eu
  base=$(/usr/bin/mktemp -d -t smartzip-limit)
  mkdir "$base/mnt"
  hdiutil create -quiet -size 32m -type SPARSE -fs HFS+ -volname SZLimited "$base/test.sparseimage"
  hdiutil attach -owners on -nobrowse -mountpoint "$base/mnt" "$base/test.sparseimage"
  trap 'hdiutil detach "$base/mnt" && unlink "$base/test.sparseimage" && rmdir "$base/mnt" "$base"' EXIT
  SMARTZIP_TEST_SMALL_VOLUME="$base/mnt" cargo test --locked -j3 -p smartzip-engine \
    --test archive_roundtrip full_volume -- --ignored
)
```
