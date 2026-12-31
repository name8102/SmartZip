# ZIP 名称判断、预览和可逆修正

查看归档时直接用自动名称。遇到乱码，先看代表性样本或单个有问题的条目，不需要把整包用每种编码重开一次。

```sh
smartzip enc 下载.zip
smartzip enc 下载.zip --index 17,25 --explore-repairs --json
smartzip list 下载.zip --pick-encoding
smartzip x 下载.zip --pick-encoding
smartzip enc 下载.zip --decode-name 17=CP932 --repair-name 25=CP437:UTF-8 --save-name-rules 修正.json
smartzip list 下载.zip --name-rules 修正.json
smartzip x 下载.zip --name-rules 修正.json -o 输出
smartzip convert 下载.zip --name-rules 修正.json -o 改名后.7z
```

- 若同一文件含有多个独立归档，桌面浏览时按格式、大小和偏移选择其中一个。终端从 `smartzip detect 载体.bin --json` 的 `payloads` 取得目标的 `id`；`enc`、`list`、`x` 都传相同的 `--payload ID`。修改或替换载体后请重新选择。仅做交互提取时，`x --embedded ask` 可直接按显示的编号选择一项、全部或跳过。
- `enc` 默认展示不超过 8 个代表样本及显式修正项；按原件的零基序号指定 `--index`，或用 `--all`。JSON 为单个对象，含 `count`、`samples`（原始十六进制、自动结果、当前结果、候选和恢复建议）与 `rules`。非 ZIP 的 `rules` 为 null。默认只在有乱码迹象时推荐恢复，`--explore-repairs` 展开所有可逆的一步候选。个别名称无法解码时，其他样本仍可比较。`enc --password-stdin` 从标准输入读一行已知密码。
- `--pick-encoding` 在交互终端并排显示同一组样本，回车接受，或直接输入编号、编码名，输入 s 跳过。脚本用 `--encoding GB18030` 等显式参数。全局编码不改动校验通过的 Unicode Path 扩展、有效 UTF-8 标志名称和 ASCII。
- `--decode-name INDEX=CODEC` 直接重读指定成员的原始字节，包括被错误标记的名称。`--repair-name INDEX=FROM:TO` 适用于**名称已经变成另一串 Unicode 文字**的情形：按当时错误使用的 FROM 编回字节，再用正确的 TO 解码，两侧都必须能无损往返。含替换字符或丢失数据时不会猜测补字。推荐项只供确认，不自动改名。
- 规则由目录版本 `catalog_id`、`default` 和按原始索引记录的 `overrides` 构成，不含密码、文件名或路径。旧规则文件需重新生成；只接受同一版归档；不能凭相同序号认定两个版本是同一个成员。命令行局部规则仅接受单个根输入，不传给递归发现的归档。保存规则不覆盖已有文件。单纯预览和解压不修改原件；要固化名称，先用 `update --name-rules 修正.json -o 新版.zip` 另存。
- 只有 ZIP 提供此原始字节视图。非 ZIP 继续使用原生后端名称。短文件名可能在几种编码下都是合法文字，尤其是仅有两三个汉字、无假名的中日文。低置信度时请看样本或局部修正；不要把评分当成经统计校准的概率。

## 接口和边界

[smartzip-encoding](../crates/smartzip-encoding/src/lib.rs) 不依赖归档或文件系统。单个原始字段用 `detect`，一组元数据用 `Analysis::fields`，有目录结构的文件名用 `Analysis::paths`。按原顺序传入 `NameInput { raw, native }`，用 `analysis.decode(index, input)` 获取结果，不要只按编码标签重解：目录与叶名可能使用不同编码。声明可靠的名称不投票，重复字节只投一次。同目录的强证据可以纠正偶然合法但可疑的 UTF-8。若可疑的是第一个非 ASCII 祖先目录，还会比较同一原始前缀下的不同子目录：至少两支有一致的传统编码证据才重解前缀，保留正常 UTF-8 后缀。跨目录推断只认不会出现在多字节序列内的正斜线，不应用于元数据字段。历史选择只作提示。

需要解释单字段时用 `detect_with_profile`；需要同时查看所有严格解码结果时用 `decode_candidates`。ZIP 的 `NamePreview` 与 `enc --json` 提供 `scorer_version`（当前为 2）及可空的 `local_profile`。后者只比较局部 CJK 候选：`score` 是非 ASCII 字符平均频次档（0–7），`margin` 是相对第二名的差距（没有第二名按 0）。它不是总评分或正确率，也不计入目录投票。两个解码都合法时，分高并不保证作者使用该编码。只有不符合 UTF-8、至多 256 字节、其中 2–16 个非 ASCII 字节、原评分低于 0.70 的短字段，才可能据此改判；至少两个非 ASCII 字符、均分 ≥2.5 且领先 ≥1.25，改判后仅给 0.45。对已知来源优先使用显式指定，不要据此自动覆盖原名。

已解码字符串可用 `diagnose` 检查损坏迹象，用 `repair_candidates` 按 `Search::Suggested`、`ReadAs`（指定曾误用的编码）或 `Explore` 查询可逆候选。相同结果的其他路径存入 `aliases`。可逆并不代表正确。正文识别用 `probe_document`，可先用 `document_bom` 独立辨认 UTF-8/16/32 字节序；ISO-2022-JP 转义只参与正文探测。文本文件用 `decode_document` 传入允许的备用编码，BOM 优先；截断预览用 `Extent::Prefix`，只允许丢弃末尾未完成的序列。

[NameCatalog](../crates/smartzip-archive/src/zip_names/catalog.rs) 按原始索引提供 `raw`、`automatic`、`preview`、`name`、`names` 和 `representative`。从现有会话调用 `session.name_catalog()`，沿用已授权的卷、起点和长度。修改 `session.name_rules()` 返回的规则副本，把选项的 `transform` 写入 `overrides`；`session.with_name_rules(rules)` 返回共享同一内容缓存的新名称视图。它不替换旧视图，不改成员身份，便于还原。使用 `EncodingMode::PerMember(rules)` 提交工作流；`session.write_source()` 也带上选定规则。修正名称不能绕开解压路径检查。

## 验证记录

[可复现的合成样本](../crates/smartzip-encoding/examples/name_eval.rs) 包含 GB18030、Big5、Shift_JIS、EUC-JP、EUC-KR、Windows-1252、无标记 UTF-8。先记录旧版本（eb25535）的结果：把每条未标记名称字节后加 `/` 连接，调用当时的 `ArchiveEncodingDetector::detect`，再以选中编码逐条严格解码。更新后用相同原始字节调用 `Analysis::paths`。逐项比较完整字符串，不比较编码名；旧版选中非 UTF-8 时最高评分通常恰为 0.70，故同时记录 ≥0.70、≥0.90 的错误数。

| 场景 | 精确还原（前→后） | 评分 ≥0.70 的错误（前→后） | 整包全对（前→后） |
| --- | --- | --- | --- |
| 同编码目录 | 84/84 → 84/84 | 0 → 0 | 7/7 → 7/7 |
| 单个名称 | 77/84 → 81/84 | 7 → 0 | 77/84 → 81/84 |
| 每包混合 7 种编码 | 12/84 → 81/84 | 72 → 0 | 0/12 → 9/12 |
| 同编码目录中混入 1 项异类 | 49/91 → 90/91 | 42 → 0 | 0/7 → 6/7 |
| 第二组同编码目录 | 56/56 → 56/56 | 0 → 0 | 7/7 → 7/7 |
| 第二组混合目录 | 8/56 → 52/56 | 48 → 0 | 0/8 → 6/8 |

两版在这些场景中评分 ≥0.90 的错误数均为 0。各行有复用的名称，不能相加推断现实成功率；第二组曾暴露扩展字节与 Shift_JIS 混淆，已作为回归样本，并非独立盲测。尚未取得用户真实失败样本。手选方面，原 `list --pick-encoding` 只显示编码名，需另跑 `enc` 对照；现在 list、extract 在一次调用内显示候选和同一组样本。使用实际伪终端对两条 GBK 名称验证，均一次回车完成且返回正确名称。

```sh
cargo run --locked -p smartzip-encoding --example name_eval
cargo test --locked -p smartzip-encoding
cargo build --locked -p smartzip-archive
cargo test --locked -p smartzip-archive --test name_catalog --test legacy_names -- --include-ignored
cargo test --locked -p smartzip-cli --test encoding -- --include-ignored
```

原生用例需配置 [7-Zip 动态库](native-sevenzip.md)，覆盖混合 ZIP、带前后载体的有界输入、不同名称视图的索引读取、解压发布及独立 ZIP 读取器验证另存结果。

### 短字段的独立对照

`name_eval` 也由 `cargo test` 执行，限制完整还原数、整组全对数和高分错误数。两组短标题及元数据（含俄文）分别由 101/130 升至 107/130、79/96 升至 81/96；仍各有一处高分错误：韩文、日文的旧编码字节恰为合法 UTF-8。它们是回归样本，不是盲测。

[生成脚本](../crates/smartzip-encoding/model/generate.py) 读取 [GTK 4.24.1](https://download.gnome.org/sources/gtk/4.24/) 的 gtk40 简中、繁中、日、韩本地化目录（GTK 项目采用 LGPL-2.1-or-later，译文归各翻译者；脚本固定四个编译产物的 SHA-256）。只保留 1,967 个非 ASCII BMP 码位各自的四个频次档，档位取 floor(log₂(次数+1))、上限 7。7,868 字节的表不含原句、词组和出现顺序，构建和运行不依赖 GTK。重建用 `python3 crates/smartzip-encoding/model/generate.py "$GTK_PREFIX/share/locale"`。

[对照脚本](../crates/smartzip-encoding/model/compare.py) 从指定 gettext 目录按语种提取长度 2–8 的去重字符片段，用 Python 编码并剔除不可逆样本。探针只接收原始字节，不接收语言、来源或期望结果。对照版本为 e3b8300。开发时看过 coreutils 9.12 与 GLib 2.88.3 的结果：42,539 项中纠正 492 项、误改 14 项（俄文 7、韩文 5、繁中 2），另有 1 项从一种错误变成另一种错误。俄文净退步，不应据此推断俄文检测改善。

固定阈值后另取 GNU tar 1.35、findutils 4.10.0，依次由 6,309/6,783 升至 6,409/6,783、3,126/3,467 升至 3,182/3,467。共纠正 159、误改 3（韩文 2、繁中 1），未新增评分 ≥0.70 的错误；1,351 项真 UTF-8 无改动。各来源可能包含相同常用词；正则几乎不覆盖西欧词，GTK 与命令行工具也不是生产文件名。这些数字只反映单字段表现。固定 CPU 在 coreutils 上重复三轮 release 测量，取各轮五次中位数的中位数，单条 `detect` 约 2.22 → 2.58 µs，不含 I/O 和字符串渲染。

从仓库根目录构建两版独立探针；`LOCALE` 指向待评测软件的 share/locale，`DOMAIN` 为 tar、findutils、coreutils 或 glib20。脚本不上传或写出原文。

```sh
tmp=$(mktemp -d)
git archive e3b8300 | tar -x -C "$tmp"
cp crates/smartzip-encoding/examples/name_probe.rs "$tmp/crates/smartzip-encoding/examples/"
(cd "$tmp" && cargo build --locked --release --target-dir "$tmp/old" -p smartzip-encoding --example name_probe)
cargo build --locked --release --target-dir "$tmp/new" -p smartzip-encoding --example name_probe
python3 crates/smartzip-encoding/model/compare.py "$tmp/old/release/examples/name_probe" "$tmp/new/release/examples/name_probe" "$LOCALE" "$DOMAIN"
```
