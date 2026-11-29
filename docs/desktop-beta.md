# SmartZip desktop beta

首发目标为 Linux x86_64（Ubuntu 24.04+）与 macOS arm64（macOS 14+），提供 GUI 与 CLI。产品聚焦智能解压、归档浏览/有限内容预览、会话任务控制和待执行队列；不提供压缩创建。Windows 不在本次发布承诺内。

工作流通过表示自动验证完成，不代表原生 GUI 已验收。发布候选的拖放、窗口、输入法、显示和系统集成由用户手工验收；创建 beta 标签前须完成。当前结果与未验证边界见仓库中的 `.trellis/tasks/09-19-beta-release/implement.md`。

## 解压后回收源文件

GUI 快速选项“解压后删除”由共享引擎执行，实际行为是对应逻辑归档及其递归结果完整成功后移入回收站。分卷归档按实际成功使用的卷组回收全部成员，支持只投入首卷、中间卷或整组投入；重复投入同组分卷不会阻止回收。未使用的候选卷和无关文件保留。失败、取消、空输出或源文件发生变化时保留原包，回收失败显示警告。历史跳过不会回收源包。

共享 API 为 `SmartZipEngine::with_source_recycling(true)`，默认关闭，回收操作可通过 `with_archive_recycler` 注入。CLI 暂未新增对应参数。

## 下载与依赖

NixOS 使用仓库的 Nix 构建，运行 `nix run .#smartzip-gui` 或通过 `nix profile add .#smartzip` 安装。该包同时提供 CLI、GUI、7-Zip 和运行依赖；迁移旧安装与开发方式见 [Nix 指南](nix.md)。下述 Ubuntu 下载包仍按原基线发布。

桌面包名为 `smartzip-desktop-<version>-<target>.tar.gz`，包含 CLI、GUI、安装脚本、说明、版本清单和动态依赖清单。只需要 CLI 时可选择 `smartzip-<version>-<target>.tar.gz`。下载后先验证 `.sha256`：

```sh
# Linux
sha256sum -c smartzip-desktop-*.tar.gz.sha256
# macOS
shasum -a 256 -c smartzip-desktop-*.tar.gz.sha256
```

不捆绑 7-Zip，也不自动下载后端。Linux Ubuntu 24.04 运行依赖：

```sh
sudo apt-get install 7zip liblzma5 libbz2-1.0 libxcb1 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 libvulkan1 mesa-vulkan-drivers fontconfig
```

需要可用的桌面会话、GPU 驱动和字体。`release.json` 记录实际构建系统与 libc；只有 Ubuntu 24.04 runner 构建并验证的包才具有该基线承诺，本地其他发行版生成的包仅供对应环境测试。实际链接库记录在 `dynamic-dependencies.txt`；`ldd bin/smartzip-gui` 可检查缺失库。这里不承诺任意发行版、无显示服务器环境或所有 GPU 上可运行。

macOS 先执行 `brew install sevenzip xz`。应用包仅做 ad-hoc 签名，未做 Developer ID 签名或 Apple 公证；下载的包可能被 Gatekeeper 拦截。确认来源后，通过系统设置中的“隐私与安全性”处理明确的单应用许可，不关闭全局保护。`otool -L SmartZip.app/Contents/MacOS/smartzip-gui` 可检查链接路径。Finder 启动的精简 PATH 由后端发现补充常见安装目录，也可在设置中配置绝对路径。

安装脚本需要 Python 3.11+；支持安全解包过滤器的版本用于自动包验收。

## Linux 安装、升级与卸载

解包后在包目录执行：

```sh
python3 install-linux.py
~/.local/opt/SmartZip/bin/smartzip doctor
~/.local/opt/SmartZip/bin/smartzip-gui
```

可用 `--destination /完整路径/SmartZip` 指定专用安装目录。安装器先复制再替换；更新时校验旧目录归属及文件内容，发现用户修改或额外文件就拒绝覆盖。替换失败恢复旧版本。它不修改 PATH、文件关联或桌面默认程序。

升级前退出应用，再从新版解包目录执行同样命令。卸载：

```sh
python3 install-linux.py --uninstall
```

卸载只删除安装目录，不删除配置、数据库、用户输入或解压输出。不要把用户资料存进安装目录。

## macOS 安装、升级与卸载

从解包目录运行，默认安装到 `~/Applications/SmartZip.app`：

```sh
python3 install-macos.py --source ./SmartZip.app
./bin/smartzip doctor
open ~/Applications/SmartZip.app
```

安装器验证签名，仅更新相同标识应用，失败回滚；不自动设置默认打开方式。CLI 可单独复制到用户 PATH。升级前退出应用，从新包重复安装。卸载时删除该 `.app`；配置和数据库保留。若曾在应用中安装 Finder 服务，先在系统集成页面移除，避免留下指向旧路径的服务。

macOS 文件关联和 Finder 快速操作已有实现，需在真实系统由用户验收。Linux 支持注册打开方式、设置默认程序和桌面快速解压操作；具体文件管理器的右键扩展未提供。

## 数据与队列

配置和数据库位置以 `smartzip doctor` 为准。升级前关闭使用该库的应用再复制备份；回退时使用匹配版本的备份。SQLite v9 在首次可写打开时自动升级，保留密码、成功记录和待执行草稿；不会重新启动曾经执行到一半的任务。

等待队列保存顺序和非秘密配置，不保存临时密码。运行中的暂停保留当前 worker，仅在会话内有效。取消保留已发布成员；重启后手动重新解压按现有目标增量判断。调度及迁移契约见[任务系统](task-system.md)。


## 发布验证

`Beta release` 工作流在两平台运行 workspace 测试、GUI worker 后端测试和安装器测试，并对解包后的 CLI 运行常规、交互与资源检查。桌面包做临时目录安装、升级与卸载检查；自动验证不会打开原生窗口。

创建匹配版本号的 `v*-beta.*` 标签会在两平台自动门禁均通过后发布 prerelease。版本标签应在用户完成 GUI 验收后创建；构建脚本和 CI 定义本身不证明该版本已在两平台成功运行。

## 文件级任务中心

任务中心以批次分组、以根归档为操作单位；可筛选进行中、待处理、完成和失败/取消，查看根归档及其卷组、阶段、输出与结果。子项失败不会抹掉父归档已成功提交的事实。

根归档支持暂停、继续和取消。暂停请求在当前阶段安全结束后生效，已暂停时释放执行资源；取消覆盖该根的嵌套文件，并等待后端退出及清理。其他根仍可继续。任务中心通过工具栏“解压选项”打开默认配置侧栏，普通拖入会按当前配置自动启动；“更多 → 添加并配置”创建暂存任务，单独调整后点击“开始任务”。工具栏“暂停自动启动”只阻止后续任务自动启动，排队任务仍可逐项手动开始，也可点击“开始全部等待任务”。失败/部分完成/取消的根可在原批次结束后单独重试，保留原尝试记录；重试覆盖该根子树，输出冲突继续遵循既有策略。

分卷作为一个逻辑归档控制，物理卷只显示为成员。多个互不重叠的组各自独立；疑似组共享成员时合并控制范围，保留全部入口和候选，后端按既有规则依次验证。详情分别列出候选组与实际采用组。缺卷或验证失败保留诊断与源文件，不将未确定的候选当成成功组。

根任务状态和暂停只在当前会话可用，待执行队列可在重启后手动启动。未完成工作不自动重放。
