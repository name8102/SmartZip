# Nix 开发环境与 NixOS 安装

SmartZip 的 flake 为 Linux（x86_64 / aarch64）和 macOS（Apple Silicon / Intel）提供开发 shell。CLI 和 GUI 的 Nix 安装包面向 Linux。`flake.lock` 固定 Nixpkgs nixos-unstable 的快照及内容哈希；Rust 1.101.0 通过同样锁定的 rust-overlay 提供，工具链下载也有固定哈希。Cargo 依赖仍由 `Cargo.lock` 固定。首次使用需要启用 Nix 的 `nix-command` 和 `flakes` 实验功能。

## Linux 运行、安装与升级

在仓库目录执行：

```sh
nix run . -- --help
nix run . -- doctor
nix run .#smartzip-gui
nix build .#smartzip
./result/bin/smartzip doctor
```

包内提供 `smartzip`、`smartzip-gui`、`smartzip-archive-worker`、`smartzip-stream` 和官方 7-Zip 26.06 全格式原生库（含 RAR 解码器），两个入口的 wrapper 设置库与 worker 的绝对路径，不依赖 7-Zip CLI。固定源码、许可证与本地重建方式见[原生 7-Zip 说明](native-sevenzip.md)。GUI 入口还提供 X11/Wayland、字体、Vulkan/OpenGL 动态库和桌面集成命令。归档媒体由 PATH 中的 mpv 或包内的 mpv 可执行文件打开；播放器禁用脚本和 yt-dlp，不需要额外的下载器或脚本运行时。桌面文件声明支持的归档 MIME 类型与快速解压操作，不设置默认文件关联。配置、数据库和任务历史继续使用原来的 XDG 路径。

Linux 的 `lib.mediaRuntime pkgs` 由 SmartZip、FileFlux 与 Browser 共用。每个应用用自己固定的 nixpkgs 生成 `mpv` 或 `libmpv`；不要跨版本替换动态库。播放器使用 PipeWire 时只做音频客户端，设备、会话和视频采集归宿主机管理。升级时检查原生音频输出、视频解码和运行闭包，避免把整套服务端及第二份编解码库带回来。

安装到当前用户的 Nix profile：

```sh
nix profile add .#smartzip
smartzip doctor
smartzip-gui
```

确认 `~/.nix-profile/bin` 在 PATH，`~/.nix-profile/share` 在桌面会话的 `XDG_DATA_DIRS` 中。NixOS 通常已配置这些路径；必要时重新登录桌面会话。运行 GUI 仍需主机提供桌面会话、字体和可用 GPU 驱动，NixOS 驱动通过 `/run/opengl-driver/lib` 使用。

源码更新后，查看 `nix profile list` 中 SmartZip 的名称，再执行 `nix profile upgrade <名称>`。回退最近一次 profile 变更使用 `nix profile rollback`；移除使用 `nix profile remove <名称>`。这些操作只管理程序，不删除配置、数据库或解压结果；旧程序是否支持当前数据库 schema 仍遵循[桌面 beta 指南](desktop-beta.md)的恢复边界。

## 从旧 Linux 安装迁移

传统发行版构建的 ELF 使用 `/lib64/ld-linux-x86-64.so.2` 等加载器路径，并依赖系统动态库。NixOS 的库位于 `/nix/store`，直接复制旧程序可能在进入应用前报加载器或动态库错误。Nix 包重新编译并保留运行依赖引用，不需要修改全局 `nix-ld` 配置。`nix develop` 提供新构建的开发环境，不负责修补旧二进制。

旧 `just install` 写入的 `~/.local/share/applications/org.smartzip.SmartZip.desktop` 会优先于 Nix profile 中的桌面文件。安装 Nix 包后，如该文件仍指向旧安装，将它移到应用目录以外备份，再重新登录。若设置了 `XDG_DATA_HOME`，检查对应目录下的 `applications`。不要覆盖用户自定义启动器或删除配置数据库。

使用 `command -v smartzip` 检查 CLI 是否仍被 `~/.cargo/bin/smartzip` 或 `~/.local/bin/smartzip` 遮蔽；可调整 PATH 优先级或备份旧入口。旧受管理的 GUI 目录可先保留，确认新版本后按原安装器卸载。

也可在 NixOS 或 Home Manager 配置中把本仓库作为 flake input，并加入 `inputs.smartzip.packages.${pkgs.stdenv.hostPlatform.system}.smartzip`，分别放在 `environment.systemPackages` 或 `home.packages` 中。使用配置的 lock 管理源码版本。

## 开发与验证

```sh
nix develop
rustc --version
cargo build --workspace --locked
cargo test --workspace --locked
cargo run -p smartzip-gui
python3 -m unittest discover -s scripts -p 'test_*.py'
```

开发 shell 提供 Rust/Cargo、rustfmt、Clippy、rust-analyzer、Clang、pkg-config、bindgen 所需 libclang、原生压缩库、7-Zip、Python、just 和常用验证工具。Linux shell 提供 GUI 所需的图形库；macOS shell 使用 Nix 的 Apple SDK 和系统框架，并将 `SMARTZIP_7Z_LIBRARY` 指向固定版本的 `7z.dylib`。开发不需要另装 Homebrew 依赖或通过 rustup 下载工具链。`rust-toolchain.toml` 继续供非 Nix 环境使用。

默认构建目录为 `target/nix`，可通过 `CARGO_TARGET_DIR` 覆盖。`nix develop -c cargo build --locked` 可以直接运行一次命令。仓库附带 `.envrc`；安装 direnv / nix-direnv 并启用 direnv 的 shell hook 后，`direnv allow` 可自动进入环境。

```sh
nix fmt flake.nix nix/*.nix
```

Linux 上的 `nix flake check` 在隔离环境中运行已安装的 CLI，使用真实 7-Zip 完成后端诊断、列出、完整性校验和解压，并比对内容。Nix 包构建不重复运行全 workspace 测试，需要时使用上面的开发 shell 命令。

### macOS 打包与本机安装

在开发 shell 内构建后运行打包命令，不安装、不启动 GUI、不更改关联：

```sh
cargo build --locked --release -p smartzip-cli -p smartzip-gui -p smartzip-archive
just package-macos release
```

产物为 `$CARGO_TARGET_DIR/release/bundle/SmartZip.app`。调试包使用已有的 debug 可执行文件和 `just package-macos debug`。打包脚本检查包内 CLI、原生库版本及源码，清空开发环境变量后做一次写包和回读。图标、签名和动态库布局见[原生后端分发说明](native-sevenzip.md)。

`just install` 构建并安装，macOS 默认目标为 `~/Applications/SmartZip.app`。它还在 `$CARGO_HOME/bin/smartzip`（默认 `~/.cargo/bin/smartzip`）创建指向包内 CLI 的链接；遇到旧的普通文件或不同目标的链接会提前停止。先自行保留旧文件，或用 `just install-gui` 只安装应用，不改终端入口，应用内仍含 CLI。已有签名包可用 `python3 scripts/install-macos.py --source /path/to/SmartZip.app` 安装。卸载时只删除应用和自己创建的 CLI 链接。拖放、输入法和文件关联需要桌面验收。

## 更新固定版本

```sh
nix flake update nixpkgs rust-overlay
nix develop -c rustc --version
nix flake check
```

更新 Rust 时同步检查 `rust-toolchain.toml` 中的版本号，检查工具链符合 `Cargo.toml` 的最低版本；完成受影响验证后提交 Nix 配置及 `flake.lock`。升级 Nixpkgs 稳定分支时，同时修改 `flake.nix` 的 input URL。不能只依赖设备的全局 channel 或 registry，否则不同机器的环境无法由仓库锁定。

打包方法采用 [Nixpkgs 的 Rust 构建支持](https://nixos.org/manual/nixpkgs/stable/#rust)；旧二进制的加载路径问题见 [NixOS 二进制打包说明](https://wiki.nixos.org/wiki/Packaging/Binaries)。

## 发布制品和诊断

服务器可用 `nix build .#smartzip-cli` 单独构建命令行、归档 worker 和原生 7-Zip 库，不引入桌面启动器。桌面包直接复用这三个程序，另编译 GUI。两组 Cargo 特性不同，各自按工作区清单、锁文件与工具链缓存第三方编译产物。只改 GUI、独立测试或 SDK 受管客户端不重编 CLI。添加构建脚本、修改目标布局或升级 Cargo 时，检查 [依赖层](../nix/native.nix) 的占位目标和 build 目录，并验证真实包装器。

Linux 包用原生启动器设置环境变量，并把函数符号与运行程序分开。需要定位崩溃时，取同一提交构建的符号表：`nix build .#smartzip-cli.symbols`（命令行和两个辅助程序）或 `nix build .#smartzip.symbols`（含 GUI）。例如用 `addr2line -fC -e result/smartzip.debug 0x地址` 查询相对于程序加载基址的地址。符号表保留函数名，不保证有源码行号和变量；调试源码使用 `cargo build --profile debugging`。

用 `nix path-info -rsS .#smartzip-cli` 区分每个路径自身的体积和包含全部运行依赖的闭包。多个服务引用同一个 store 路径时只存一份，不能把它们的闭包大小直接相加。
