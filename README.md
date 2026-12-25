# SmartZip

SmartZip 是可独立运行的归档管理器。Desktop、CLI、Rust 调用方及 FileFlux 使用同一套归档操作，不需要 SmartZip 常驻服务。

## 开始使用

- **打开归档**：双击或用「浏览」打开。方向键切换，空格放大，F11 全屏。内层归档只读。可修正名称编码、比较归档、导出成员清单。
- **修改**：添加、替换、移动、重命名或外部编辑文件，撤销、重做后一次保存。另存可转换格式、重新压缩、分卷或调整加密。见[写入能力](docs/writing.md)。
- **新建归档**：按预设合并、分别或按所在目录压缩。脚本可用 `smartzip presets --json`、`smartzip write --preset zip -o out.zip input`。以实际预设名为准。
- **解压**：可直接执行或[预览路径、处理同名、排除和改名](docs/extraction-planning.md)。缺卷、损坏或中断不删除已交付的独立成员。见[校验与恢复](docs/integrity.md)。
- **服务**：[轻量 Rust SDK 与进程协议](docs/service.md) 支持限定输入、分卷、探测、递归和密码记忆，不需要链接本地解码库或数据库。
- **嵌入**：`smartzip-archive::session` 提供目录、范围读取、缓存、成员验证与交付；`smartzip-engine` 负责可选的智能整理、历史与交互。参见[会话测量](docs/archive-browsing-baseline.md)、[壳层接口](docs/cli-pipes.md)和 [FileFlux 远端接口](https://github.com/name8102/FileFlux/blob/main/docs/archive-endpoints.md)。

## 使用指南

- [密码与归档记忆](docs/archive-memory.md)：管理接口、离线使用、通过 FileFlux 同步及备份。
- [CLI](docs/cli-beta.md)：成员级增量解压、扫描与产出预算、Ctrl+C、非交互策略、退出码、JSON 和 `doctor`。
- [桌面版](docs/desktop-beta.md)：安装、升级、快速与完整模式、归档浏览和预览。任务排序、暂停、重试和未执行队列的保存边界见[任务系统](docs/task-system.md)。
- [统一配置](docs/configuration.md)：CLI 与 GUI 共用的策略和单任务设置。
- [分卷诊断](docs/volume-diagnosis.md)：证据规则与格式边界。

## 快速开始

NixOS 使用仓库的 Nix 包，包含 CLI、GUI、运行库、7-Zip 后端和应用菜单入口：

后端使用官方 7-Zip 26.06 全格式动态库（包含 RAR 解码器），归档操作在独立 worker 中执行，运行时无需安装 `7z` / `7zz`。构建、加载路径和许可证见[原生 7-Zip 说明](docs/native-sevenzip.md)。

```bash
nix run . -- --help
nix run .#smartzip-gui
nix profile add .#smartzip
```

开发时执行 `nix develop`，再使用 Cargo、Python 或 `just`。Nix 依赖由 `flake.lock` 固定；迁移旧安装、桌面入口和升级方式见 [Nix 指南](docs/nix.md)。

构建、打包并安装当前平台的 CLI 和 GUI（默认 release，需要 Python 3.12+、GNU make 和 C/C++ 编译器）：

```bash
just install
# 可选：just install debug
smartzip --help
smartzip doctor
```

安装器构建并一起分发 CLI、GUI、归档 worker、固定版本 7-Zip 原生库、许可证与源码包；首次构建库会下载并校验固定源码。CLI 和归档运行库安装到 Cargo 的用户级 bin 目录。Linux GUI 安装到 `~/.local/opt/SmartZip` 并加入应用菜单；macOS GUI 安装到 `~/Applications/SmartZip.app`。`just install release /自定义/GUI路径` 可指定 GUI 位置。构建使用当前平台工具链，打包产物位于 Cargo 实际输出目录下的 `bundle/`，兼容自定义 `CARGO_TARGET_DIR`。

查看帮助：

```bash
cargo run -p smartzip-cli -- --help
```

运行归档命令前，先执行 `cargo build -p smartzip-archive` 构建 worker；非 Nix 环境还需[准备原生库](docs/native-sevenzip.md)。

常用命令示例：

```bash
cargo run -p smartzip-cli -- detect <path>
cargo run -p smartzip-cli -- list <path>
cargo run -p smartzip-cli -- list <path> --encoding gb18030
cargo run -p smartzip-cli -- enc <path>
cargo run -p smartzip-cli -- extract <path>
cargo run -p smartzip-cli -- test <任意一卷>
cargo run -p smartzip-cli -- t movie.part03.rar other.zip --json
cargo run -p smartzip-cli -- password list
cargo run -p smartzip-cli -- password add  # 在终端隐藏输入
```

常用短别名：

| 命令 | 短别名 |
| --- | --- |
| `extract` | `x` |
| `list` | `l` |
| `detect` | `d` |
| `test` | `t` |
| `password` | `pw` |
| `history` | `hist` |

编码预览使用 `smartzip enc <path>`。短别名与完整命令使用相同参数，例如 `smartzip x archive.zip`、`smartzip pw list`、`smartzip hist files`。

`extract` 支持常见参数，例如：

- `--output <dir>`：指定输出目录
- `--deep`：启用深度扫描
- `--encoding <name>`：指定文件名编码
- `--password-stdin` 或 `-p -`：从标准输入读取已知密码，不接受命令行明文。密码库列表默认遮挡，显式 `pw list --reveal` 才显示值。

`test` 接受多个归档或任意分卷，同组输入只校验一次。默认 `--diagnose auto`，失败后追加只读校验和至多一次不同后端复核；`--diagnose off` 关闭追加诊断，`--diagnostic-timeout 30` 限制追加阶段为 30 秒，`--no-history` 不保存任务记录。JSON 模式不提示输入，可用 `--password-stdin` 提供已知密码。

RAR5 的独立局部校验可以确认具体坏卷；跨卷 ZIP 数据、7z solid 依赖或无法解密的元数据通常只能给候选组或未知范围。疑似组不代表组内每卷都坏。退出码为 `0` 全部完整、`1` 无组完整、`2` 部分组完整、`130` 取消；参数错误仍使用 `2`。

`--config` 可在子命令前后使用；`--db`、`--backend`、`--verbose-routing` 放在子命令前。例如指定数据库：

```bash
cargo run -p smartzip-cli -- --db ./smartzip.db extract <path>
```

`list --pick-encoding` 只显示编码名称。需要文件名对照时先使用 `enc`，再通过 `--encoding` 指定。

启动原生 GUI：

```bash
cargo run -p smartzip-gui
# 打开归档，默认预览内容
cargo run -p smartzip-gui -- /path/to/archive.zip
```

仅构建、打包并安装 GUI（Linux/macOS；macOS 14+）：

```bash
just install                          # GUI 和同版本 CLI；不覆盖已有自管 CLI
just install-gui                      # 只安装 GUI
just install-gui debug                # 安装 debug 版
just install-gui release /Applications/SmartZip.app  # 自定义安装位置，需有写入权限
# 不使用 just：
python3 scripts/install_desktop.py --gui-only
```

macOS 会校验签名并替换同标识的旧应用，Linux 会更新已管理的安装目录；替换失败会恢复旧版，不会自动更改默认程序或右键菜单。`just install` 会同时安装 CLI 和 GUI。

macOS 仅打包、不安装：

```bash
cargo build -p smartzip-gui -p smartzip-archive -p smartzip-cli --release
python3 scripts/package_sevenzip.py --output target/release/lib
python3 scripts/package-macos.py --profile release
```

把生成的 `target/release/bundle/SmartZip.app` 放到固定位置（例如 `/Applications`），从该应用启动后进入“系统集成”：

- “注册打开方式”将 SmartZip 加入系统候选程序；按格式点击“设为默认”可配置 ZIP、7z、RAR、TAR、GZ、BZ2、XZ、ZST。
- “安装右键菜单”添加 Finder → 快速操作 → SmartZip 快速解压，支持多选；同页可移除。若系统未显示该项，可在系统设置的扩展/快速操作中启用。
- 普通启动进入任务中心；系统打开归档进入预览；右键快速解压将当前窗口切换为快速模式，沿用队列与快速配置。右上角可切回完整模式，保留原页面、归档标签与设置草稿。
- 外观页支持跟随系统、浅色、深色、列表密度和字号；桌面偏好独立保存，不改变解压策略。完整性校验和内嵌检测先打开归档，再从「归档操作」菜单执行。
- 等待解压队列在启用可写历史时自动保存，重启后等待手动开始；临时密码不会保存。正在执行的任务不会在重启时恢复，重新解压使用目标增量判断。
- 归档预览按内部目录浏览，支持面包屑和返回上级；点击文件可预览受支持的文本或图片。密码管理用于持久密码库，临时密码在排队任务详情中设置。

打包与启动不会自动更改默认程序。Finder 右键菜单绑定应用当前位置，移动应用后需重新安装该菜单。Linux 支持注册归档打开方式、设置默认程序与桌面快速解压操作；FileFlux Browser 可直接读取自定义菜单及预设。Windows 不在本轮范围内。

## 工作区结构

- `crates/smartzip-cli`：命令行入口
- `crates/smartzip-files`：Desktop、FileFlux Browser 共享的文件目录、选择和预览组件
- `crates/smartzip-engine`：解压与扫描编排
- `crates/smartzip-archive`：压缩包后端抽象
- `crates/smartzip-scanner`：嵌入式压缩包/伪装数据扫描
- `crates/smartzip-passwords`：密码候选与排序逻辑
- `crates/smartzip-db`：密码数据库
- `crates/smartzip-config`：配置加载
- `crates/smartzip-core`：共享类型、错误与进度事件
- `crates/smartzip-platform`：平台相关能力
- `crates/smartzip-gui`：图形界面
- `docs/`：需求、设计、实现进展等文档

## 开发

Linux 和 macOS（Apple Silicon / Intel）可通过 Nix 获取 Rust 工具链、C 编译器、原生 7-Zip 库、Python 和 just：

```bash
nix develop
cargo build --workspace --locked
cargo run -p smartzip-gui
# Linux：验证 Nix 包的实际后端操作
nix flake check
```

开发 shell 默认使用 `target/nix`，显式的 `CARGO_TARGET_DIR` 仍优先。使用 direnv 时，安装 direnv 和 nix-direnv、启用 shell hook 后执行 `direnv allow`。SmartZip 的 Nix 安装包面向 Linux；macOS 可在开发 shell 中使用 `just install` 安装 `.app` 和 CLI。

构建：

```bash
cargo build
```

测试：

```bash
cargo test
```

复杂度/覆盖风险扫描：

```bash
scripts/crap-scan.sh
```

说明：

- 默认只针对 `smartzip-engine` 和 `smartzip-cli` 收集覆盖率并运行 `cargo-crap`
- 使用临时 XDG 目录，避免平台路径测试把扫描流程直接打断
- `scripts/crap-scan.sh --quick` 可跳过覆盖率采集，只看复杂度热点
- 当前建议把它作为调查/重构前的辅助检查，不作为全 workspace CI 阻塞门禁

## 设计与研究

- [产品范围](docs/requirements.md) · [后端架构](docs/design.md) · [领域决策](CONTEXT.md)
- [CLI 交互设计草案](docs/cli-interaction.md) · [桌面体验目标](docs/desktop-interaction.md)
- [研究与验证边界](docs/research/README.md)

## 许可证

MIT

服务接入与独立成员流见[服务接口](docs/service.md)。
