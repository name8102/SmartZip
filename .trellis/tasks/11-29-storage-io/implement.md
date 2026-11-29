# 存储感知与网络 I/O：5942995 对照实验

**主要结果：Linux NVMe → NFSv4.2（Homelab HDD），3,000 个 128 字节 ZIP 成员，默认递归，39.14 → 10.91 秒，约 3.59 倍吞吐。** 三对交替样本范围为 37.94–39.42 秒和 10.25–11.67 秒。初次独立基线 43.00 秒；未重现历史的 90 秒超时，但重现了同一工作负载上的串行写瓶颈。进程 CPU 中位数从 0.14 增到 0.27 秒，最大单进程 RSS 中位数为 35.0 → 33.9 MiB，并非进程树合计。[最终配对数据](data/small-3000.json)

## 为什么快了

- **传输等待，而非解码算力。** 初始 120 成员整次 1.53 秒，120 次 NFS WRITE 的累计 RTT 达 1.37 秒。客户端原来逐成员创建暂存、写、设时间、设模式、关闭；原生验证成功后尝试排他 rename，失败后 link/unlink。RPC 不是逐 syscall 一一对应。[定位记录](data/trace-base.json)
- **验证与发布分开。** 适用时 worker 将最多一个协议帧（64 KiB）内的成员留在内存；只有原生结果为成功时才交给写线程。实际数据超出窗口就转为常规流式暂存，不限制可提取大小。有显式预算或需要解析暂存链接载荷时不启用缓冲发布。写入在目标文件系统的私有数字路径完成；在原写句柄上检查数据同步结果再以最终名称发布，包括识别为远程的常规原生输出。无需跨进程事务或重跑恢复。若提前直接写到可见最终名称，即使创建是排他的，中断仍可能留下能通过大小检查的文件，因此没有采用。
- **有界并发。** 300 成员的初选，2/4/8/16/32 个 writer 的中位秒数为 4.04/2.31/1.10/1.11/1.14。选择 8 而非增加配置项。交付版用异步许可限制排队与进行中的总量，暂停时先排空已接收的数据，再让出联合资源；取消和正常退出都在释放暂存前收尾。这是写入并发，不是 8 个归档并行解码。
- **减少多余往返。** 建立文件时请求归档模式，只对确实未达到的权限补设。对本次输出实际不支持排他 rename 的文件系统，在首次成功回退后复用 hard-link 路径。仍不使用普通 rename 模拟“不覆盖”。3,000 文件的 OPEN/WRITE/LINK 各仍为 3,000，REMOVE 约 3,001；SETATTR 6,000 → 3,000，ACCESS 约 3,005 → 4–8。120 文件配对 strace 中，失败的 renameat2 从 120 次降至 1 次。该配对首个样本的 GETATTR/LOOKUP/READDIR 分别为 2/2/2；CLOSE 和 RENAME 没有可见 RPC 增量，但进程确实执行了 close。委托延迟归还及后台活动不一定发生在采样窗口内。新路径并未把每次 WRITE 的 RTT 降低；多个请求的累计时间可以远大于 wall。[syscall 和 RPC 分类数据](data/trace-paired.json)
- **增量规划。** 对有较多候选的现存 NFS 目录，边读目录边获取条目属性，让内核利用 READDIRPLUS；不把跨交互可能过期的正向大小证据存入应用缓存。预取量不超过该目录的计划需求；不可列目录仍可逐路径查询。新前缀、已知缺失或空目录无需逐项检查，最终排他创建仍处理竞争。服务端预建、客户端首次看到的 1,000 文件树，真实 CLI 增量 **0.157 → 0.057 秒**，LOOKUP **1,002 → 2**（首对样本），均确认 1,000 项增量、0 写入。[目录机制对照](data/directory.json) · [冷目录 CLI](data/cold-reuse.json)

## 其余路径：哪些收益不能外推

release、官方 7-Zip 26.06；以下为同路径同负载中位秒数，箭头左边均为 5942995。Linux 的 Store 为 128 MiB 单成员，源只对本次夹具尝试 DONTNEED（不清服务器或其他文件缓存）。小文件行以各自标注的成员数为准；NFS 跨挂载是同服务器不同 export。

| 实际输入 → 输出 | 小成员/批次 | 128 MiB Store |
|---|---:|---:|
| [macOS SSD/APFS](data/apfs-repeat.json) → 同卷 | 3,000 成员七对：0.431 → 0.403 | [热源](data/apfs.json) 0.184 → 0.178 |
| [Linux NVMe/Btrfs](data/local.json) → 同卷 | 3,000：0.136 → 0.137 | 0.138 → 0.139 |
| [HDD → 同 HDD](data/same.json) | 8 × 16 MiB：0.683 → 0.696 | 0.653 → 0.641 |
| [HDD → 独立 HDD](data/cross.json) | 8 × 16 MiB：0.637 → 0.675 | 0.653 → 0.662 |
| [SSD → HDD](data/ssd-hdd.json) | 8 × 16 MiB：0.125 → 0.122 | 0.149 → 0.154 |
| [NFS → 本地 NVMe](data/nfs-local.json) | 3,000：0.138 → 0.135 | 0.500 → 0.504 |
| [本地 NVMe → NFS](data/ssd-nfs.json) | 120：1.625 → 0.475 | 1.170 → 1.227 |
| [NFS → 同一挂载](data/same-nfs.json) | 120：1.634 → 0.505 | 1.574 → 1.591 |
| [NFS → 另一挂载](data/cross-nfs.json) | 120：2.413 → 0.477 | 1.509 → 1.516 |

本地首解、固实、密码和批次没有一致的端到端加速。APFS 采磁盘计数的三对样本，3,000 成员为 0.476 → 0.533 秒，另跑七对的方向相反；不把它解释成稳定提升。APFS 12 个独立包复测 0.115 → 0.114 秒。网络输出的小文件收益不适用于单个大文件。macOS NFS 仅完成拓扑探测；该机在挂载内创建测试目录返回 RPC 错误，没有改挂载或将 Linux 吞吐当作 macOS 数据。

## 输入、设备与取舍

- Linux 以 mountinfo/statx、sysfs 和 Btrfs FS_INFO 识别文件系统、分区背后的设备集合与服务器；macOS 用 statfs 和 IOKit，不能通过普通 APFS 父链证明单盘时才查容器拓扑。真实桌面 Btrfs 得到两块 NVMe；APFS 的不同卷映射到同一 SSD；两个 NFS export 归到同一服务器。未知关系不推定独立。[探测耗时与实际设备](topology.md)
- 扫描、列目录、校验占源资源；解码同时申请 CPU、源卷及目标资源，所有设备键一次去重准入。沿用每资源两席，不按“SSD/HDD”硬编码另一套工作流。设备识别用于分配真实共享资源，不承诺单包提速。
- 共享分卷目录索引，按目录修改时间失效，不缓存实际内容验证。含 2,400 个无关文件的实际三卷提取，源目录的 getdents64 从 8 次（两次读到 EOF）降至 4 次（一次）。归档探针复用句柄和头尾，按偏移合并原生签名读取。ZIP 扫描只有在连续本地记录与目录共同证明边界时才跳过载荷；普通 128 MiB Store ZIP 的 APFS detect 源读取 129.1 → 1.06 MiB；带注释的归档仍保留完整扫描。历史指纹仍按实际已解析的范围/卷采样，没有用文件名或大小代替验证。[扫描与分卷数据](apfs-input.md) · [目录索引跟踪](data/volume-index.json)
- [NFS 输入预读实验](nfs-input-buffer.md)：96 MiB 顺序 Store 在原始、64 KiB、1 MiB 缓冲、内核 SEQUENTIAL 下为 0.384/0.387/0.390/0.386 秒。1 MiB 减少 READ RPC，但 1,200 个小成员的应用读取由 0.72 MiB 放大到 406 MiB，服务端返回数据并未减少。不采用通用区间缓存、全包本地复制或额外预读层。官方 26.06 源码的 IArchive.h 要求 Extract 索引有序；对物理布局与索引顺序不一致的 ZIP，不为重排另开逐项会话。固实归档保留后端块语义。
- 普通 worker 写文件已经利用内核写回。使用现成 IPC 数据帧让父进程写、worker 解码作为显式流水线对照：[同盘](data/same-pipe.json)大文件 0.649 → 0.655 秒，[异盘](data/cross-pipe.json) 0.625 → 0.635 秒；8 包分别 0.703 → 0.717、0.709 → 0.715 秒。没有保留强制搬运，也不为单 HDD 引入整包分阶段读写。大文件仍受实际介质和延迟写回约束：同盘 HDD 更新版末样本，CLI 0.678 秒、盘读约 128 MiB、当时无可见盘写；随后仅同步本次输出另用 0.592 秒、约 128.5 MiB 盘写。不能以 CLI 返回时间计算落盘带宽。

## 复现与指标

从基线和当前提交各建独立源码目录；在各自 Nix 环境构建 `cargo build --locked --release -p smartzip-cli -p smartzip-archive`。两套 CLI 旁放各自的 worker、使用相同 `SMARTZIP_7Z_LIBRARY`。HDD 数据在 Homelab 原生执行，只调整传过去的临时 ELF 副本的 loader 和库搜索路径。所有夹具用私有临时目录。

```sh
# 从仓库根执行；BASE、NEW 指向两套 release/smartzip，SCRATCH 位于本地 SSD
bench=.trellis/tasks/11-29-backend-followup/storage.py
python3 "$bench" "$BASE" "$NEW" --source "$SCRATCH" --dest /mnt/data1 --nfs /mnt/data1 \
  --device nvme0n1 --device nvme1n1 --samples 3 --timeout 300 --cases small
python3 "$bench" "$BASE" "$NEW" --source "$SCRATCH" --dest /mnt/data1 --nfs /mnt/data1 \
  --small-count 120 --samples 2 --cases small --trace
python3 "$bench" "$BASE" "$NEW" --source /mnt/data1 --dest /mnt/data2 \
  --device sda --device sdb --cold --sync-data --cases store,batchio
task=.trellis/tasks/11-29-storage-io
python3 "$task/directory.py" /mnt/data2 homelab /mnt/data2 --binaries "$BASE" "$NEW"
python3 "$task/volume-index.py" "$BASE" "$NEW"
```

换源/目标即可复测表内路径；跨 NFS export 可重复指定 `--nfs`，macOS 设备用 `--device disk0`，不加 Linux 的 `--cold`。缓冲、原生读取和错误隔离各有独立复现脚本。流水线对照在临时 checkout 应用 [单条件实验补丁](pipeline.patch) 重建；并发档位只在实验 checkout 替换 network_writer 中的 WRITERS 常量，300 文件 `--cases plain --samples 2`。生产代码没有这些实验开关。

原始 JSON 的 wall/CPU 为秒，rss_kib 是 time 报告的最大单进程 RSS；设备数组为观测期间主机设备级读/写字节（可能含后台流量），不等于单进程 I/O。rpc_* 数组为次数、累计 RTT 毫秒、累计执行毫秒；NFS bytes 来自客户端 mountstats，不代表服务器物理盘。strace 单独运行，汇总的 syscall CPU 时间不是 RPC 往返耗时。大文件最后一对另记仅同步本次产出的 fsync。跨机器、冷热源及未同步的数字不可直接比较。

## 正确性与实现成本

[真实 NFS 发布验收](nfs-publication.md)覆盖错误密码、坏 CRC、保留有效成员、重名/覆盖、权限/时间以及小成员和常规大成员的延迟写入失败。已有 archive、engine、scanner、sevenzip 和 platform 的 macOS 相关测试 264 项通过、7 项按原标记忽略；另在 Linux 原生运行 5 项存储和 10 项准入测试。没有部署服务或改挂载。

跟踪 Rust 源码（含测试）50,632 → 53,133 行；新增平台识别为 1,295 行（含测试），准入模块包含统一队列及其多设备、取消、暂停/排空测试，移除了旧单目标队列。Cargo.lock 没有新增包。快速复杂度扫描（非覆盖率）：最高仍为分卷解析 122，原生帧分派 103 → 110，目标规划 67 → 71，成员提取 57 → 59，ZIP 目录校验为 84。剩余主要瓶颈是 NFS 每文件必需的创建、写回、LINK/REMOVE 以及服务端延迟；不以放宽覆盖和可见性保证换取更低的数字。
