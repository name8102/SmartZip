# 从服务调用 SmartZip

需要密码记忆、分卷、递归、目录布局、成员报告时，调用安装包的 `smartzip --db /绝对路径/history.sqlite service`。每个进程从标准输入读一个 UTF-8 JSON 对象（上限 4 MiB，写完关闭），标准输出是对应 CLI 命令的 JSON；必须检查退出码。内部使用同一执行器，固定为非交互模式，不加载桌面设置和外部后端，不回收源文件。不要记录请求正文。不同调用方可以使用独立的[本地密码库](archive-memory.md)，也可以直接共用同一主机上的数据库。

```json
{
  "op": "extract",
  "inputs": ["/in/bundle.7z.001", "/in/bundle.7z.002"],
  "output": "/out/staging",
  "rules": {
    "recursive": true, "max_depth": 4, "keep_extensions": ["cbz"],
    "max_files": 10000, "max_output_bytes": 21474836480, "min_free_bytes": 1073741824
  }
}
```

Rust 服务用 [smartzip-sdk](../crates/smartzip-sdk/src/lib.rs) 的 `Request::selected` 和 `Report`，与安装包锁在同一版本。它只依赖序列化库，进程和取消由调用方管理，不把解码器和 SQLite 链接进宿主。直接嵌入时用 `smartzip_engine::root_inputs::group_selected_inputs`、`ExplicitVolumes` 和 `CompiledRunPolicy::without_root_discovery`。

- **只授权部分文件**时，用 `{"op":"groups","inputs":[...]}` 按实际分卷顺序划分选择。输入是互不重复的绝对规范文件路径，不扫描相邻目录。检查每个组的 `category`，将同组的 `inputs` **按返回顺序一起**传给 `detect` 或 `extract`，带 `"selected_only":true`。即使只选了单个文件也要带此标志，才能禁止通过文件名补读其他卷。输出内部的分卷仍按策略自动整理。没有这个选项时沿用本地目录的自动发现。
- `detect` 和 `list` 接收单个归档。探测的 `not_found` 表示没有归档证据；损坏、缺卷、后端故障不能当普通文件。列表内的 `entries[].native.reference.index` 是归档原始成员编号，不是显示行号。用 `test` 校验，读取各文件的报告。
- 仅 `extract` 需要输出目录。使用新的私有目录，检查 `status == "completed"`、`failed_count == 0` 及 `archive_results[].manifest`，再由调用方发布。中途失败可能已写入部分文件。先看 `category`、卷组的 `error_category` 和 `member_failures[].category`，不要解析自然语言错误。原始布局 `layout: "raw"` 仍可按归档名生成子目录。
- 单归档可指定非空的 `members: [0, 3]`，不再递归。默认只解一层；递归时除 `keep_extensions` 外还默认保留展开后的内部归档，显式设置 `keep_nested: false` 才删除本次完整交付的内部归档，用 `max_nested_candidates` 限制候选数。默认拒绝链接和特殊成员；确有需要可显式设 `reject_links: false`。可指定 `scan_embedded`、`encoding`、`layout`，规则名和取值见[配置](configuration.md)与 [Rules 定义](../crates/smartzip-sdk/src/lib.rs)。服务配置不包含特定业务的扩展名或发布策略。
- `list`、`test`、`extract` 的可选 `password` 是非空单行字符串，空格原样保留。默认先作为候选保存，验证成功再建立归档关联；`temporary: true` 不保存新密码。无需持久状态时用 `--stateless` 代替 `--db`。

只需要按索引把成员交给自有 writer 时，不必引入上面的任务模型。可在隔离进程里直接使用 `smartzip-sevenzip`，或使用同一包的 [smartzip-stream](../crates/smartzip-archive/src/bin/smartzip-stream.rs) 协议。两者共用一份原生库，不需要解析 7z 文本输出。


`smartzip-stream PATH --zip` 只接受 ZIP。`smartzip-stream PATH --tar-limit BYTES` 将 gzip、xz、bzip2、zstd 包装的 tar 作为一个目录读取；外层写入有实际字节上限的匿名临时文件，验证通过后才打开内层 tar。其他容器直接读取。临时文件位置由调用方的 `TMPDIR` 决定。
