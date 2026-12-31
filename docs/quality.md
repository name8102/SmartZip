# 定向验证

在仓库根目录执行。常规命令用 direnv 开发壳；Cargo 子命令、Verus 和 rustup 来自宿主。只有覆盖率壳额外启用生产 Rust 同版本的 LLVM 工具，不改安装包和默认工具链。

## 发布必须满足的契约

对已准备的 Linux 发布包运行 `direnv exec . just verify-sdk <包目录>/bin`，例如 `direnv exec . just verify-sdk "$(nix build --no-link --print-out-paths .#smartzip-cli)/bin"`。这只编译 SDK 测试；CLI 必须自行找到库和 worker。仅改 SDK 受管客户端时可复用原包，不能用旧 CLI 验证新的服务端实现。

`direnv exec . just verify-native` 与 Linux、macOS 的 Beta 作业共用脚本。先构建同一份源码的 CLI、worker 和成员流，再显式设置绝对路径；缺少原生库直接失败。该命令运行原生读取和名称视图、规划、CLI 的 ignored 集成测试（含多根目录身份），以及 SDK 全特性测试（含真实暂停、取消与凭据）。它补充而不替代 `cargo test --workspace --locked`。打包后应清除开发壳的 worker 与动态库覆盖，验证的是解包产物。

[契约工作流](../.github/workflows/contracts.yml)独立于 Beta 安装包，在 SDK 和证明内核等代码变化时检查固定版本的 Verus 与定向 SDK 变异。切换验证器时同时核对其 rustc 版本与发布包哈希。真实进程、文件系统和业务交付不在证明范围内。

## 找到值得改的判断

```sh
direnv exec . just modules smartzip-engine
direnv exec . just quick
nix develop .#coverage -c just coverage smartzip-encoding
nix develop .#coverage -c just coverage smartzip-cli native:planning
nix develop .#coverage -c just coverage smartzip-archive native:member_read
```

模块图在 `target/quality/<包名>.dot`。检查纯判断是否依赖文件系统或任务控制，不按环的数量拆模块。quick 没有覆盖数据，只看 CC。coverage 默认只跑指定包的库测试；`native:名称` 单独构建同一源码的 worker，运行指定集成测试（含 ignored），不统计该外部 worker 自身的覆盖率。每次采集后再用 cargo-crap 分析所选包，LCOV 按包和套件分存在 `target/crap/`。不同套件不要并发采集或直接比较总分。

## 检查错误是否会被发现

```sh
direnv exec . just verify-ranges
direnv exec . just verify-sdk-mutants
direnv exec . just mutants crates/smartzip-engine/src/container.rs
direnv exec . bash -c 'export SMARTZIP_ARCHIVE_WORKER="$CARGO_TARGET_DIR/debug/smartzip-archive-worker"; just mutants crates/smartzip-engine/src/container.rs --re "replace classify_zip_listing .* with None" --cargo-test-arg=--test --cargo-test-arg=embedded_integration'
```

`verify-sdk-mutants` 要求“绕过共享的 `Archive::verify_selection`，放行缺失或越权的成员”和“把迟到的暂停确认当作当前确认”两种改动都被测试发现；空匹配不算成功。`just mutants` 默认只列候选；最后一条在 `verify-native` 后运行，检查错误展开文档容器是否会被实际落盘测试发现。使用独立构建目录，避免污染正常测试产物。

Verus 直接验证生产区间函数的非空、有界、全体有序不重叠和端点溢出；无需再为同一不等式逐个添加整数样例。仍要验证调用方如何排序、映射来源，及使用前如何核对实际文件。

## 模糊测试

独立的 `fuzz/` 工作区使用 rustup 的 `nightly-2026-10-20` 和 cargo-fuzz。默认每次 1,000 轮，指定参数会替换默认上限。

```sh
direnv exec . just fuzz zip
direnv exec . just fuzz names -runs=5000
direnv exec . just fuzz volumes
```

ZIP 从小型 ZIP/ZIP64、截断和重复签名出发，检查扫描结果不越界；名称对照标准 UTF-8 完整与截断解码，检查每个修复路径（含别名）可逆、相同字节重复投票不改变结果、权威文本不被覆盖。CP437 的全部 256 个字节以 Python 标准库独立码表核对。猜测质量另见[名称回归与独立对照](name-encoding.md)。分卷按输入顺序逐字节展开小样本，对照实际物理范围映射，不代替真实卷组发现、乱序拒绝和文件身份测试。语料和失败输入分别在 `fuzz/corpus/`、`fuzz/artifacts/`，均不自动提交。将失败输入缩小后连同触发条件放入对应模块的回归测试。
