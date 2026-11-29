## Architecture Decisions

### ADR-001: Thin engine with caller injection

CLI 与 GUI 共用 engine、配置解析和原生后端接口。归档格式差异由 archive 和 sevenzip 处理；前端负责交互。

### ADR-002: Real-time event streaming via mpsc

实时观察使用 `TaskEvent` 和 listener。前端如需跨线程队列，应在统一事件流之后接入，不要求数据库接收进度。

### ADR-003: Capability-aware mixed backend routing

后端按容器与操作能力路由。原生 7-Zip 提供目录及成员级执行；额外 UnRAR 可用于独立完整性诊断。权限、取消和本地资源失败不应当作猜错密码。

### ADR-004: Incremental implementation

按实际行为和测量验证改动。历史阶段记录是依据，不是运行时兼容要求。

### ADR-005: Smart output layout with plan-execute separation

目录清单决定布局与名称映射，再按实际路径做增量和冲突判断。避免为语义评分重复遍历输出树。

### ADR-006: Collision handling after layout planning

已验证成员以同盘文件重命名发布。覆盖替换单个普通文件，目录合并，成员不可用不回滚其他已验证成员。

### ADR-007: Best-effort task history via injected recorder

任务记录失败不阻断归档执行。长期成功、密码关联及人工编码独立于普通任务日志。

### ADR-008: Single TaskEvent timeline, route events included

阶段、路由和结果共用事件类型。事件流不是持久事务日志。

### ADR-009: Single extraction staging owner

每次候选试验有唯一暂存所有者。只有验证通过的成员可以发布；候选卷组之间隔离。源回收以实际成功的逻辑根为单位，不取决于其他根的结果。
