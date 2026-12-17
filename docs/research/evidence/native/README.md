# Linux 7-Zip ABI 探针

## 复现

从 SmartZip 仓库根目录执行，下例临时目录可自行替换：

```bash
git clone --depth 1 --branch 26.06 https://github.com/ip7z/7zip.git /tmp/7zip-research
git -C /tmp/7zip-research rev-parse HEAD

make -C /tmp/7zip-research/CPP/7zip/Bundles/Format7zF \
  -f makefile.gcc -j"$(getconf _NPROCESSORS_ONLN)" \
  CFLAGS_WARN=-Wno-error=array-bounds

R=docs/research/evidence/native
LIB=/tmp/7zip-research/CPP/7zip/Bundles/Format7zF/_o/7z.so

# 首选方案：编译过程没有 C++ 编译/链接步骤。
rustc --edition=2021 -O "$R/native_probe.rs" -o /tmp/smartzip-native-rust-probe
python3 "$R/run_probe.py" /tmp/smartzip-native-rust-probe "$LIB" --plain-only

# ABI/密码行为对照：官方 C++ 头文件，不是拟增加的产品桥接层。
c++ -std=c++17 -O2 -I/tmp/7zip-research "$R/native_probe.cpp" \
  /tmp/7zip-research/CPP/Common/MyWindows.cpp -ldl -o /tmp/smartzip-native-probe
python3 "$R/run_probe.py" /tmp/smartzip-native-probe "$LIB"
```

## 原型边界

- Rust 原型手写 x86-64 Linux 最小 ABI，C++ 原型密码仅 ASCII。两者只验证必要接口，不是可复用的生产实现。
- 动态库在进程生命周期内保持加载；生产实现需完整模块/COM/variant RAII、panic 边界、原始 I/O 分类及 ABI layout 验证。
- 原型按 handler 顺序尝试、从 offset 0 打开，不包含产品所需的 SFX/格式候选策略。
- 原型读取/丢弃载荷，不创建输出文件。未验证分卷、RAR、旧编码、非 BMP 名、worker、超时硬终止、Windows/macOS 或性能。

### ABI 差异

| 项目 | Windows | Linux/其他 Unix |
| --- | --- | --- |
| 调用约定 | `extern "system"` 对应 Windows API | 平台 C ABI；本轮 Rust 原型使用 `extern "C"` |
| HRESULT / ULONG | 32 位 | 仍为 32 位，不使用 LP64 的 `c_long` 代替 |
| BSTR 元素 | 16 位 OLECHAR | 7-Zip 使用平台 `wchar_t`；本机为 4 字节 |
| PROPVARIANT | 使用对应目标的 Windows SDK/Rust Windows 绑定布局 | 使用官方 `MyWindows.h` 的简化布局；本机 size=16 |
| BSTR/属性释放 | 配对 Windows OLE 分配/清理函数 | 调用所加载库导出的 `SysAllocStringLen` / `SysFreeString` / `VariantClear`，不交给 Rust allocator |
| IUnknown vtable | QI / AddRef / Release 开始 | 26.06 默认相同，无虚析构槽；拒绝旧 p7zip 布局 |

加载后先用 `GetModuleProp` 校验版本和 `kInterfaceType`，再创建 COM 对象。`kClassID` 是 BSTR 包裹的 **16 字节二进制 GUID**，按 byte length 复制，不当文字解码，也不假设其满足 GUID 对齐。

本轮 Rust ABI 定义针对 x86-64 Linux。生产实现须覆盖 Windows SDK 布局、macOS、aarch64、非 BMP 文本及各格式宽字符转换；不能仅凭 `wchar_t` 宽度假定所有文字都是无损 Unicode scalar 序列。[MyWindows.h](https://github.com/ip7z/7zip/blob/26.06/CPP/Common/MyWindows.h)、[MyWindows.cpp](https://github.com/ip7z/7zip/blob/26.06/CPP/Common/MyWindows.cpp)、[模块类型/版本](https://github.com/ip7z/7zip/blob/26.06/CPP/7zip/ICoder.h)。
