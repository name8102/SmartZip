# SmartZip 测试夹具

外部编码、密码、7z 和 TAR 格式对照使用仓库中的小型归档，不需要先生成。多层 ZIP、同名父子与 TAR 的 ZIP 包装直接在临时目录构造。载体偏移、内包、伪后缀和文档边界由 [embedded_integration](../../crates/smartzip-engine/tests/embedded_integration.rs) 在临时目录构造。真实内容、目录、编码和密码对照见 [smartzip_integration](../../crates/smartzip-engine/tests/smartzip_integration.rs)。

在仓库根目录运行：

```sh
direnv exec . cargo build --locked -p smartzip-archive --bin smartzip-archive-worker
direnv exec . cargo test --locked -p smartzip-engine --test smartzip_integration --test embedded_integration
```

仅在修改语料时使用 `direnv exec . uv run tests/fixtures/generate.py`。脚本覆盖同目录下的具名样本，不扫描或清空其他文件。加密盐和 7z 时间戳会变化；只提交本次确实需要更新的文件。重新生成视频载体需要带 libx264 的 ffmpeg。传统编码 ZIP 使用真实 deflate 数据，并在写入前读回全部成员校验 CRC 和内容。
