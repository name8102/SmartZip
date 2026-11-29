# NFS 暂存发布验收

Linux NFSv4.2/TCP（`/mnt/data2`），本地卷上的 ZIP 和官方 7-Zip 26.06。每个用例使用独立临时目标，显式断言进入 `parallel_verified_write` 路径，关闭目标增量跳过。检查可见文件集合、逐文件内容、权限和纳秒 mtime；结束后不留暂存。

- 混合 0、1、65,536、65,537 字节成员全部正确。重名正确保留原文件并改名发布；覆盖正确替换内容、模式和时间。
- 修改一个 Store 成员的载荷而不更新 CRC，报告 `checksum_mismatch` 并不发布该成员；另外两项独立有效结果保留。混合明文和 AES 加密成员的 ZIP 输入错误密码，两个明文成员仍正确发布，加密成员报告 `wrong_password`，没有出现在目标目录。
- 用 `strace -ff -e inject=fdatasync:error=EIO:when=1` 注入每个 writer 线程第一次数据同步错误。缺失目标及覆盖已有目标分别测试；各得到 9 个明确的 I/O 错误（8 个小成员和 1 个走常规流式路径的大成员），其余 4 个小成员均正确发布。追踪中没有对任一失败最终路径的发布 syscall；新目标未出现，覆盖失败保留原有内容、模式和时间。故障注入验证错误处理，不是服务器掉电持久性测试。

在 Linux 安装 `strace`、`findmnt`、`7zz` 和 Python 3.9+，让 CLI 与 worker 同目录：

```sh
SMARTZIP_7Z_LIBRARY=/path/to/7z.so python3 nfs-publication.py /path/to/smartzip /path/to/nfs
```

[脚本](nfs-publication.py) · [实测结果及二进制指纹](data/nfs-publication.json)
