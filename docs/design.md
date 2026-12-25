# SmartZip 后端架构

[产品范围](requirements.md)覆盖创建、修改、智能解压、浏览和预览。CLI、GUI 和服务不各自实现一套归档逻辑。当前任务和输出契约见[任务、输出与历史](task-system.md)，重构的目标及边界见[后端方案](backend-refactor.md)。早期跨平台重写草案仍可在提交 `1f3e411` 中查阅。

| crate | 职责 |
| --- | --- |
| `smartzip-core` | 跨模块归档输入、事件、错误和控制接口 |
| `smartzip-engine` | 发现、卷组、递归、目录规划、成员提取、资源准入与源回收 |
| `smartzip-archive` / `smartzip-sevenzip` | 原生会话和 worker 协议、受控读写、后端路由与独立结构诊断 |
| `smartzip-scanner` / `smartzip-encoding` | 物理签名搜索、范围验证和归档名编码判断 |
| `smartzip-config` / `smartzip-db` / `smartzip-passwords` | 运行策略、SQLite 状态和候选密码知识 |
| `smartzip-platform` | 安装路径、回收站和系统集成 |
| `smartzip-cli` / `smartzip-gui` | 命令或桌面交互；GUI 不执行后端阶段对账 |

## 关键边界

归档源统一为路径、可选物理范围及逻辑卷名。原生读取不创建归档切片或卷别名树。扫描置信度、后缀及目录线索用于排序或减少工作，不单独否决显式输入；额外结构解析保留原生后端未给出的诊断。

已经列过的归档优先在原 worker 和 session 中按索引解码。无显式通量预算时，字节直接落入单一受控暂存目录；要求逐写入预算时由主进程负责准入。原生 worker 只写数字索引文件，不解读最终输出路径。目录规划和成员发布由 Rust engine 负责。路径冲突、源身份和结果更新不依赖跨进程事务恢复。

[存储研究](research/README.md)说明发布和解码成本。原生库部署见[原生 7-Zip](native-sevenzip.md)。
