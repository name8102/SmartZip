# SmartZip 开发约定

[领域上下文](CONTEXT.md)列出产品范围和设计决策。[README](README.md) 提供开发、安装与命令入口。跨会话跟踪见[任务记录](docs/agents/issue-tracker.md)。

- 让 CLI 与 GUI 共用 engine 的执行语义。格式、密码和编码差异在后端处理，前端负责交互和呈现。
- 解压时检查归档路径和输出碰撞，暂存目录只由一方管理。提交失败时保留恢复途径。按实际成功的卷组和用户策略回收源归档，不能只看整批任务的状态。
- 根据实际输出和工作负载控制资源。密码不得进入日志、事件或 worker 命令行。
- 改动[原生 7-Zip 后端](docs/native-sevenzip.md)时，用代表性真实归档验证独立 worker。外部 7-Zip CLI 可生成测试素材，不能代替运行时动态库。按需用 `scripts/crap-scan.sh` 分析复杂度和覆盖风险。
