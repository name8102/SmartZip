# NFS 输入：页缓存与用户态缓冲

Linux x86-64，NFSv4.2/TCP 的 `/mnt/data2` → 本机 NVMe/Btrfs，release + 官方 7-Zip 26.06。比较同一个实验 worker：默认原始 `InputReader`，外包 64 KiB/1 MiB `BufReader`，以及仅在源文件描述符上设置 `POSIX_FADV_SEQUENTIAL`。CPU、调度和输出路径不变。每项 3 次，交替正逆运行；每次只用 `DONTNEED` 尝试清除此夹具的**客户端**数据页，不清服务器缓存或其他应用的缓存。耗时到 CLI 返回，不包含目标额外同步。

| 实包负载 | 原始 | 64 KiB | 1 MiB | SEQUENTIAL |
| --- | ---: | ---: | ---: | ---: |
| 96 MiB Store ZIP，中位秒 | 0.384 | 0.387 | 0.390 | 0.386 |
| 同一源，NFS READ RPC | 390 | 392 | 104 | 199 |
| 1,200 × 128 字节 Store ZIP，中位秒 | 0.077 | 0.080 | 0.087 | 0.085 |
| 同一源，NFS 客户端应用读取 MiB | 0.72 | 151.46 | 405.77 | 0.72 |
| 7z 加密头，6 错密码 + 正确密码，中位秒 | 0.083 | 0.079 | 0.078 | 0.080 |
| 同一源，NFS 客户端应用读取 MiB | 0.26 | 8.26 | 15.73 | 0.26 |

- 顺序 Store：独立 strace 的 worker 主线程记录到原始模式 **770 次 128 KiB** 请求；64 KiB 包装仍发出 770 次此大小请求，顺序大读基本走直读。1 MiB 包装发出 113 次 1 MiB 请求，RPC 明显减少；客户端返回 113.2 MiB，对比原始 96.3 MiB，四种策略的 NFS 服务端载荷均为 96.0 MiB。此处服务端载荷是客户端 NFS 统计，不代表服务端物理读。
- 小项 ZIP 及加密头：陌生签名偏移、成员头与载荷间的定位会驱逐普通 `BufReader` 的窗口，用户态多次拉取同一段。小项 ZIP 每种策略的 NFS 服务端载荷都是 278,422 B；加密头是 131,298 B。页缓存消化了多余的读取，并没有减掉用户态复制。调小或调大缓冲都没有给三种场景带来一致的端到端收益；本轮不引入额外用户态缓冲或内核提示。
- syscall 跟踪另跑，不计入耗时。请求大小分布统计 exec 了 worker 的主线程；客户端 `mountstats` 的读字节和 RPC 统计覆盖全部线程。无服务端冷盘、随机 I/O 延迟或高 RTT 推断。

[实验补丁脚本](patch-input-buffer.py) · [测量脚本](nfs-input-buffer.py) · [原始值](data/nfs-input-buffer.json)

复现时仅对带当前同步实现的临时 checkout 执行 `python3 patch-input-buffer.py /path/to/checkout`，再构建 `cargo build --locked --release -p smartzip-archive --bin smartzip-archive-worker`。用未修改的同版本 CLI、实验 worker、`SMARTZIP_7Z_LIBRARY`、`7zz` 和 `strace`：

```sh
python3 nfs-input-buffer.py /path/to/smartzip /path/to/patched/smartzip-archive-worker /path/to/nfs /path/to/local --trace
```
