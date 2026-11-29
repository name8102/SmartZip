# 存储拓扑原生检查

使用当前 `smartzip-platform::storage` 源码编译临时探针，读取已有路径和挂载信息，不读归档内容、不创建测试挂载。耗时从调用 `StorageProbe::probe` 开始，不包含启动、编译或打印；下表为 debug 构建、宿主暖缓存下的观测，不是归档吞吐量。

| 主机与路径 | 识别结果 | 探测耗时 |
| --- | --- | ---: |
| Linux 桌面 `/home` | Btrfs、本地 SSD；完整设备集 `259:0` (`nvme0n1`) 和 `259:2` (`nvme1n1`)，与 `lsblk` 相符 | 189 µs |
| Linux 桌面 `/nix`、`/nix/store` | 不同挂载，与 `/home` 同一 Btrfs 文件系统；保留两个底层设备，不把两个 subvolume 当成独立盘 | 5、4 µs |
| Linux 桌面 `$HOME` 内未创建的两级目标 | 使用最近存在祖先，仍识别为 `/home` 的双 NVMe Btrfs | 6.5 µs |
| Homelab `/mnt/data1`、`/mnt/data2` | 两个独立 Btrfs HDD：`8:16` (`sdb`，文件系统位于 `sdb1`) 与 `8:0` (`sda`) | 209、89 µs |
| Homelab `/mnt/data1`、`/export/data1` | 不同挂载，同一 Btrfs 文件系统 | 后者 14 µs |
| macOS `/`、工作目录、`/nix` | APFS、不同卷、共享同一 SSD `disk0`。普通 APFS 取自原生 IOKit，不调用 `diskutil` | 629、303、267 µs |
| macOS `/tmp` 内未创建的两级目标 | 跟随实际卷，使用工作目录已探测的 Data 卷 | 17 µs |
| macOS 两个 NFS export | 挂载点不同，服务端相同；不是两套独立设备 | 2.9、3.4 ms |
| macOS 已挂载 HFS 磁盘映像 | 可识别挂载点，未将虚拟设备当成独立物理盘 | 0.8 ms |

macOS APFS 行取 15 个进程各自新建探针的中位数，其他行为单次观测。macOS 平台测试 10 项通过；Linux 桌面与 Homelab 分别运行隔离探针的 5 项存储测试。Linux 的堆叠设备、混合介质与缺失成员另用 sysfs 测试夹具覆盖；macOS 多 store 的 plist 解析有夹具，未在真实 Fusion Drive 上运行。
