# 当前实现

- 智能解压、有限归档预览和分卷完整性测试共用 engine 与 7-Zip 原生运行时。
- 提取按目录提前规划，支持部分成功、混合密码、历史重复决定和目标增量。队列仅保存未执行草稿；已启动任务不跨进程续传。
- 当前架构与接口参阅[后端设计](design.md)、[任务系统](task-system.md)及 [CLI](cli-beta.md)。
- 当前实测、验证范围及后续问题记录在[后端重构验收](../.trellis/tasks/11-29-backend-refactor/implement.md)。原生 GUI 不属于自动视觉验收范围。
