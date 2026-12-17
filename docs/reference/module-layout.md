# 代码组织与领域边界

[领域词汇](../../CONTEXT.md) · [逐驱动器 HA](../adr/0005-drive-level-ha.md)

## Crate

| Crate | 职责 |
| --- | --- |
| `tape-rs-domain` | 逻辑带库资源、驱动器角色和多副本归档的领域模型。依赖 UUID 与值的序列化。 |
| `tape-rs` | HTTP SDK、挂载语义、应用用例、目录持久化与直连设备工具。运行服务时启用 `fdb`。 |
| `tape-rs-server` | `ltfsd` 的 CLI、启动预检、离线运维和节点组装。该 crate 固定启用 FDB。 |
| `tape-fuse` | 命令行和内核 FUSE 适配。通过 SDK 访问 `ltfsd`，可独立构建。 |

依赖从 `tape-rs-server`、`tape-fuse` 指向 `tape-rs`，再由用例、目录和 SDK 使用同一套领域规则。部署入口仍以现有二进制交付。硬件封装、LTFS 证据以及 FDB 事务留在共享实现 crate，业务规则独立编译和测试。

## 限界上下文

| 上下文 | 权威记录和一致性 | 协作方式 |
| --- | --- | --- |
| 带库与池资源 | 物理库提供资源全集及观测，逻辑库记录排他归属，池绑定业务范围。 | 配置变更在 FDB 核对原修订、库存和资源占用，资源类型与差集由领域模型计算。 |
| 归档与目录 | 路径版本和原归档任务由 FDB 发布。多副本归档是聚合，按原成员集合结清。 | 用例向各设备执行器提交落带工作，通过卷提交证明收敛。发布、释放路径占用和写终态在同一事务完成。 |
| 集群控制与设备执行 | Raft 管理执行轮次，设备用持久预留约束访问，目录记录设备当前工作和原操作。 | 每台驱动器与机械手分别证明执行资格。调度、交还和双驱回收按各设备权限与原检查点协调。 |
| LTFS 介质与恢复 | 卷的已持久化索引与正文支持重建、校验和恢复。 | 设备适配器提供 SCSI，LTFS 解释索引和介质证据。回收同时依赖目录引用证据和源带证据。 |
| SDK、S3 与 FUSE | 对外文件版本、原请求日志和挂载 inode 具有各自的身份语义。 | HTTP 将线协议转换成用例输入和结果。SDK、FUSE 负责本端原请求恢复，使用服务端原回执确认归档。 |

## 入口与实现

| 领域 | 从哪里读 | 约束由哪里执行 |
| --- | --- | --- |
| 服务启动 | [ltfsd](../../server/src/bin/ltfsd/main.rs) → [带库组装](../../server/src/bin/ltfsd/libraries.rs) | FDB owner 可空库启动并在线纳管。绑定的只读控制与业务服务使用独立的启动模式。启动设备前核对活动路由和设备集合。 |
| HTTP | [监听](../../src/daemon/http.rs) → [控制](../../src/daemon/http/control.rs)、[目录](../../src/daemon/http/catalog.rs)、[S3](../../src/daemon/http/s3.rs) | 转发只发送一次。共用下载保留并发许可，普通和多副本上传都校验正文。HTTP 负责正文和转发目标的解析，并将两种协议的成员写入交给同一归档用例。 |
| 多副本归档 | [领域状态](../../domain/src/archive.rs) → [成员写入用例](../../src/daemon/application/replica_member.rs) → [FDB 归档事务](../../src/managed_catalog/control/replicated_pools/archive.rs) | 成员执行核对原任务、卷和许可。事务收集原提交证明，按领域决策等待、取消或发布。 |
| 控制与设备 | [Raft](../../src/daemon/node.rs) → [运行上下文](../../src/daemon/runtime.rs)、[驱动器](../../src/daemon/drive.rs)、[机械手](../../src/daemon/changer.rs) | 每台设备核对自己的运行许可、持久预留和目录执行身份。驱动器和机械手共用[设备交还与取得](../../src/daemon/device_handoff.rs)的执行逻辑。目录分别记录[驱动器所有权](../../src/managed_catalog/drive_ownership.rs)和[卷写入绑定](../../src/managed_catalog/volume_write_binding.rs)。双驱回收沿用两台设备的独立许可及原任务检查点。 |
| 权威目录 | [ManagedCatalog](../../src/managed_catalog.rs) → [控制事务](../../src/managed_catalog/control.rs) | 库、池及介质管理、[索引导入](../../src/managed_catalog/control/tape_import.rs)、[文件系统节点修改](../../src/managed_catalog/control/fs_node_tasks.rs)与[路径改名](../../src/managed_catalog/control/path_rename.rs)、回收和副本发布由各自的事务模块持有。请求准入与持久化策略解码共享[策略校验](../../src/managed_catalog/control/management_policy.rs)。文件版本、上传回执及卷提交继续使用现有持久化协议。 |
| 本地目录与缓存 | [直连 CLI 目录](../../src/catalog/mod.rs)、[卷 extent 缓存](../../src/catalog/volume_extents.rs)、[Raft 日志与快照](../../src/daemon/raft_store.rs) | SQLite 用于直连工具目录、可重建的索引缓存、Raft 持久化等本地用途。空库初始化还从本地控制状态生成审计证据。现役归档目录由 FDB 管理。 |
| LTFS 与设备协议 | [LTFS](../../src/ltfs/mod.rs)、[磁带驱动器](../../src/tape/commands.rs)、[机械手命令](../../src/changer/commands.rs)、[SCSI](../../src/scsi/mod.rs) | LTFS 负责索引、[卷路径投影](../../src/ltfs/index_projection.rs)及恢复，命令模块负责设备语义。真实 SG_IO 和模拟器实现同一个 SCSI 传输接口。 |
| 客户端与挂载 | [HTTP SDK](../../src/client/fdb.rs) → [请求传输](../../src/client/fdb/transport.rs) → [挂载语义](../../src/tapefs.rs) → [内核适配](../../fuse/src/adapter.rs) | [普通池](../../src/tapefs/tape_pool.rs)和[多副本池](../../src/tapefs/replicated_pool.rs)共用[日志目录租约](../../src/tapefs/journal_store.rs)。挂载内的 [inode 映射](../../src/tapefs/inodes.rs) 维护名字、内核 inode 和持久目录身份，改名后保留已打开的原 inode。 |

`/v1/fdb/…`、CLI 参数和持久化键值属于对外运行协议。公共 Rust 类型和模块是编译期接口。

## 测试入口

- 领域单测覆盖驱动器角色组合、资源释放、多副本全成员发布及未结清尝试的取消门槛。
- 适配层单测覆盖 TCP 协议、响应体截断、超时后许可保留、空库初始化确认，以及 SDK 对原操作的重试。
- [模拟磁带](../../src/scsi/sim.rs) 覆盖 LTFS 提交、掉电、截断及恢复。[目录项修改](../../tests/sim_node_mutation.rs)使用同一设备模拟器。集成测试共享 [格式化磁带夹具](../../tests/support/formatted_tape.rs)，保留各场景的故障注入。
- [FDB 和设备集成](../../tests/fdb_media.rs) 通过同一 [TCP 夹具](../../tests/support/http_server.rs) 驱动真实路由和模拟设备，覆盖独立驱动器、机械手、S3、原生 HTTP 与回收。
- [挂载语义测试](../../src/tapefs/tests.rs) 校验路径和 inode 行为。[内核挂载测试](../../fuse/src/tests.rs) 覆盖操作系统入口。进程崩溃与接管测试继续从原日志恢复回执。
- 真实设备场景保留原环境门槛和测试标记。模拟器、隔离 FDB、内核 FUSE 与物理带库各自产生验收证据。
