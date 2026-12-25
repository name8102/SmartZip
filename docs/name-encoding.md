# ZIP 名称判断、预览和可逆修正

查看归档时直接用自动名称。遇到乱码，先看代表性样本或单个有问题的条目，不需要把整包用每种编码重开一次。

```sh
smartzip enc 下载.zip
smartzip enc 下载.zip --index 17,25 --json
smartzip list 下载.zip --pick-encoding
smartzip x 下载.zip --pick-encoding
smartzip enc 下载.zip --decode-name 17=CP932 --repair-name 25=CP437:UTF-8 --save-name-rules 修正.json
smartzip list 下载.zip --name-rules 修正.json
smartzip x 下载.zip --name-rules 修正.json -o 输出
smartzip convert 下载.zip --name-rules 修正.json -o 改名后.7z
```

- `enc` 默认展示不超过 8 个代表样本及显式修正项；按原件的零基序号指定 `--index`，或用 `--all`。JSON 保留整包各候选的清单，并在首项附上 `samples`（原始十六进制、自动结果、当前结果、候选和恢复建议）与 `rules`。个别名称无法解码时，其他样本仍可比较。`enc --password-stdin` 从标准输入读一行已知密码。
- `--pick-encoding` 在交互终端并排显示同一组样本，回车接受，或直接输入编号、编码名，输入 s 跳过。脚本用 `--encoding GB18030` 等显式参数。全局编码不改动校验通过的 Unicode Path 扩展、有效 UTF-8 标志名称和 ASCII。
- `--decode-name INDEX=CODEC` 直接重读指定成员的原始字节，包括被错误标记的名称。`--repair-name INDEX=FROM:TO` 适用于**名称已经变成另一串 Unicode 文字**的情形：按当时错误使用的 FROM 编回字节，再用正确的 TO 解码，两侧都必须能无损往返。含替换字符或丢失数据时不会猜测补字。推荐项只供确认，不自动改名。
- 规则由 `default` 和按原始索引记录的 `overrides` 构成，不含密码、文件名或路径。仅给生成它的同一版归档使用；不能凭相同序号认定两个版本是同一个成员。命令行局部规则仅接受单个根输入，不传给递归发现的归档。保存规则不覆盖已有文件。单纯预览和解压不修改原件；要固化名称，先用 `update --name-rules 修正.json -o 新版.zip` 另存。
- 只有 ZIP 提供此原始字节视图。非 ZIP 继续使用原生后端名称。短文件名可能在几种编码下都是合法文字，尤其是仅有两三个汉字、无假名的中日文。低置信度时请看样本或局部修正；不要把评分当成经统计校准的概率。

## 接口和边界

[smartzip-encoding](../crates/smartzip-encoding/src/lib.rs) 不依赖归档或文件系统。`decode_name` / `encode_name` / `repair` / `repairs` 也可用于别的文本处理场景。`Analysis::new` 接受一批 `NameInput {raw, native}`。可靠的原生名称以及有效的无标记 UTF-8 不参与传统编码投票。其他项分别进行统计判断和严格解码，再以一批名称中的共同证据消除部分歧义；一种编码无法解释整包不代表每一项都应改用另一种编码。GBK 和 GB18030 的公共子集可产生完全相同的文字，界面按结果去重。

[NameCatalog](../crates/smartzip-archive/src/zip_names/catalog.rs) 按原始索引提供 `raw`、`automatic`、`preview`、`name`、`names` 和 `representative`。从现有会话调用 `session.name_catalog()`，沿用已授权的卷、起点和长度。修改 `session.name_rules()` 返回的规则副本，把选项的 `transform` 写入 `overrides`；`session.with_name_rules(rules)` 返回共享同一内容缓存的新名称视图。它不替换旧视图，不改成员身份，便于还原。使用 `EncodingMode::PerMember(rules)` 提交工作流；`session.write_source()` 也带上选定规则。修正名称不能绕开解压路径检查。

## 验证记录

[可复现的合成样本](../crates/smartzip-encoding/examples/name_eval.rs) 包含 GB18030、Big5、Shift_JIS、EUC-JP、EUC-KR、Windows-1252、无标记 UTF-8。先记录旧版本（eb25535）的结果：把每条未标记名称字节后加 `/` 连接，调用当时的 `ArchiveEncodingDetector::detect`，再以选中编码逐条严格解码。更新后用相同原始字节调用 `Analysis::new`。逐项比较完整字符串，不比较编码名；旧版选中非 UTF-8 时最高评分通常恰为 0.70，故同时记录 ≥0.70、≥0.90 的错误数。

| 场景 | 精确还原（前→后） | 评分 ≥0.70 的错误（前→后） | 整包全对（前→后） |
| --- | --- | --- | --- |
| 同编码目录 | 84/84 → 84/84 | 0 → 0 | 7/7 → 7/7 |
| 单个名称 | 77/84 → 80/84 | 7 → 0 | 77/84 → 80/84 |
| 每包混合 7 种编码 | 12/84 → 80/84 | 72 → 0 | 0/12 → 8/12 |
| 同编码目录中混入 1 项异类 | 49/91 → 90/91 | 42 → 0 | 0/7 → 6/7 |
| 第二组同编码目录 | 56/56 → 56/56 | 0 → 0 | 7/7 → 7/7 |
| 第二组混合目录 | 8/56 → 51/56 | 48 → 0 | 0/8 → 6/8 |

两版在这些场景中评分 ≥0.90 的错误数均为 0。各行有复用的名称，不能相加推断现实成功率；第二组曾暴露扩展字节与 Shift_JIS 混淆，已作为回归样本，并非独立盲测。尚未取得用户真实失败样本。手选方面，原 `list --pick-encoding` 只显示编码名，需另跑 `enc` 对照；现在 list、extract 在一次调用内显示候选和同一组样本。使用实际伪终端对两条 GBK 名称验证，均一次回车完成且返回正确名称。

```sh
cargo run --locked -p smartzip-encoding --example name_eval
cargo test --locked -p smartzip-encoding
cargo build --locked -p smartzip-archive
cargo test --locked -p smartzip-archive --test name_catalog --test legacy_names -- --include-ignored
cargo test --locked -p smartzip-cli --test encoding -- --include-ignored
```

原生用例需配置 [7-Zip 动态库](native-sevenzip.md)，覆盖混合 ZIP、带前后载体的有界输入、不同名称视图的索引读取、解压发布及独立 ZIP 读取器验证另存结果。
