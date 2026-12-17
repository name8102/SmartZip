# 本地磁盘与 NFS 对照

不同挂载点不一定对应不同设备。APFS 多个卷可能共用一块 SSD，多个 NFS 导出也可能来自同一台服务器。

网络盘写入小文件的瓶颈是往返延迟，不是解码。用不同写入并发度对比时，保持解码并发度不变。输入端额外套缓冲没有稳定收益：大块顺序读能减少请求，但读取小成员和加密头时反复定位会让缓冲失效。

- [APFS 输入](apfs-input.py)：单独运行[调用计数器](apfs-source-count.c)，避免拦截开销影响计时。应用读到的字节不是物理读盘量。
- [NFS 发布](nfs-publication.py)：校验或同步失败时，失败项不能覆盖原文件，也不应丢弃其他成功项。故障注入不能证明断电后数据仍在。
- [输入缓冲对比](nfs-input-buffer.py)：只在临时副本上应用[实验补丁](patch-input-buffer.py)。客户端缓存失效不等于服务端冷读。

## 复现与指标

从基线和当前提交各建独立源码目录；在各自 Nix 环境构建 `cargo build --locked --release -p smartzip-cli -p smartzip-archive`。两套 CLI 旁放各自的 worker、使用相同 `SMARTZIP_7Z_LIBRARY`。HDD 数据在 Homelab 原生执行，只调整传过去的临时 ELF 副本的 loader 和库搜索路径。所有夹具用私有临时目录。

```sh
# 从仓库根执行；BASE、NEW 指向两套 release/smartzip，SCRATCH 位于本地 SSD
bench=docs/research/evidence/publication/storage.py
python3 "$bench" "$BASE" "$NEW" --source "$SCRATCH" --dest /mnt/data1 --nfs /mnt/data1 \
  --device nvme0n1 --device nvme1n1 --samples 3 --timeout 300 --cases small
python3 "$bench" "$BASE" "$NEW" --source "$SCRATCH" --dest /mnt/data1 --nfs /mnt/data1 \
  --small-count 120 --samples 2 --cases small --trace
python3 "$bench" "$BASE" "$NEW" --source /mnt/data1 --dest /mnt/data2 \
  --device sda --device sdb --cold --sync-data --cases store,batchio
task=docs/research/evidence/storage
python3 "$task/directory.py" /mnt/data2 homelab /mnt/data2 --binaries "$BASE" "$NEW"
python3 "$task/volume-index.py" "$BASE" "$NEW"
```
