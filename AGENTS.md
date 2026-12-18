# AGENTS.md

## 项目定位与目标

tape-vault（Rust 包及工具名 tape-rs 等）是 Linux 磁带库管理与归档系统。项目自行实现 SCSI 和 LTFS，通过 HTTP/SDK、S3 和 FUSE 提供服务，不依赖 GPFS 或 IBM EE。面向用户的帮助、状态和错误说明使用中文。

数据完整性、持久性、业务一致性、设备安全、执行权和 LTFS 兼容性优先。先保证故障隔离和可恢复性，再优化吞吐、延迟和资源利用。以现行 ADR 和规范为准，设计目标和历史记录不能替代验收证据。

## 核心架构约束

- FoundationDB（FDB）是受管目录、版本、布局、摘要、归属、任务、预约和回执的唯一共享业务事实源。实际介质、位置和落带结果须有设备证据。
- 普通 GET（含冷读）固定 FDB 已发布的版本、布局和摘要，直接定位正文，核验介质身份、策略、执行权、长度和摘要。禁止扫描 LTFS 索引定位正文、逐请求对账或在 FDB 不可用时回退到磁带目录。
- Raft 多数派许可、设备持久预留（PR）、FDB 和 Serving 守护各自生效。保留逐 CDB 许可，不得扩大正文准入协议限定的读窗口或缓存范围。
- 先持久化原意图并原子准入，再执行设备操作。禁止在 FDB 可重试事务内执行外部副作用。取得持久性与校验证明后，原子发布业务状态和回执。物理持久性和发布条件全部满足后才能报告归档成功。
- 超时、断网、失权、进程退出或回执丢失后，保留原操作 ID、物理绑定、代次、预约和检查点。先结清原尝试，禁止盲目重发、换带或释放占用。无法证明安全时隔离受影响范围。
- 多副本新归档固定原成员集合。全部必要成员取得原持久证明且没有未结清尝试后才能原子发布。历史副本导入按 ADR 0004 处理。
- LTFS 增量索引仅写 DP，IP 仅写完整索引。磁带释放须取得必要的 DP/IP Full 与持久性证明。整库交还只处理排空后仍在驱动器中的受管卷，不召回槽位或 I/E 磁带，全部证明封存后才能主动释放设备。按[三层释放职责](docs/design/media-and-index.md#三层释放职责)区分带库逻辑释放、磁带释放和设备交还。HA 失权后禁止继续写带。

## 性能与资源约束

- 标准连续传输时，单文件读写各自的目标为驱动器与介质原生非压缩标称速率的 90%。标准顺序聚合时，多文件读写各自的目标为同总量单文件业务吞吐的 90%。按[性能基线](docs/design/performance.md)计时和验收。
- 同一机械手串行调度，同一驱动器的位置相关操作有序执行，同卷冲突操作互斥。无冲突的驱动器、卷、池和带库独立并行。
- 大文件流式处理。限制并发、队列、正文与索引内存、暂存、聚合和预读。聚合保留请求身份、文件边界和提交语义，资源紧张时保留待恢复的正文与证据。
- 优先复用已装载卷并顺序追加，避免预读引起无谓走带。后台 L3 同步只在对应资源没有在途或排队的前台读写时准入。强制同步遵循介质协议。
- FDB 按身份点查，使用有界分页和短事务。保持同一决策所需的一致读版本和冲突保护。

## 设备安全与授权边界

- GitHub 提交、实验室验证和正式部署分别授权。默认仅在已授权的隔离测试集群部署。替换正式服务、修改正式集群或扩大设备访问范围须另获明确授权。
- 访问 `/dev/sg*` 或操作真实设备前，确认授权、主机、设备、介质、库存与预期结果。写带、写文件标记、装卸、搬带、初始化、导入导出及 MAM 写入前说明影响。格式化和擦除须说明影响并显式确认，禁止隐式破坏性清理。
- 默认测试不得接触硬件。硬件用例用 `#[ignore]` 或显式环境变量启用。无实测证据不得缩短机械超时。软件、隔离 FDB、模拟器、Holo/VTL 和物理带库分别验收。
- SG_IO=0x2285、ioctl_readwrite_bad!、repr(C) ABI/指针/方向保持正确。CDB 依据 T10 SPC/SSC/SMC 核对，解析先验证边界，保留原始 status/sense/ASC/ASCQ/残差。changer 操作先加载 address map，不混用 element 地址。区分变长块字节数与固定块块数。

## 按需读取：任务路由

| 任务 | 入口 |
| --- | --- |
| 新会话、接续、兼容性、交付与现场验证 | [工作树与交接](docs/agents/workflow.md) |
| 模块边界、术语 | [模块地图](docs/reference/module-layout.md)、[CONTEXT](CONTEXT.md)、[ADR](docs/adr/) |
| FDB、库存、HA、故障恢复、管理任务 | [一致性与可靠性](docs/design/consistency.md)、[FDB](docs/foundationdb.md)、[管理模型](docs/management-model.md)、[资源边界](docs/adr/0003-logical-library-resource-boundary.md)、[逐驱动器 HA](docs/adr/0005-drive-level-ha.md) |
| 读写流水线、聚合、预读、暂存 | [数据面与资源](docs/design/data-plane.md)、[受管对象的正文布局与摘要准入](docs/adr/0006-managed-tape-read-layout-admission.md) |
| 多副本归档与导入 | [多副本归档](docs/design/replication.md)、[ADR 0004](docs/adr/0004-physical-and-replicated-pools.md) |
| LTFS、索引、选带、容量、换带 | [介质与索引](docs/design/media-and-index.md)、[SCSI/LTFS 参考](docs/reference/scsi-ltfs.md) |
| SG_IO、CDB、sense、超时、硬件操作 | [SCSI/LTFS 参考](docs/reference/scsi-ltfs.md)、[最新交接](.scratch/ltfs-ha/handoff-to-codex.md) |
| 介质移动与设备交还 | [移动](docs/fdb-tape-move.md)、[交还](docs/reference/library-handoff.md) |
| CLI、HTTP、S3、FUSE | [CLI](docs/cli-reference.md)、[FDB](docs/foundationdb.md)、[S3](docs/s3.md)、[文件客户端](docs/file-client.md) |
| Issue 工作流 | [Issue tracker](docs/agents/issue-tracker.md)、[分流标签](docs/agents/triage-labels.md) |

## 分批审查与合入

- 从最新 GitHub `main` 按可独立构建、验证和回退的业务范围拆分批次，每批使用独立分支和工作树。记录基线、来源提交、依赖及验收条件。持久格式、跨节点协议、设备守护和相关调用方须保持兼容，无法安全拆分时一起交付。
- 每批审查与主线共同祖先以来的全部差异，含未提交和未跟踪文件。分别核对工程规范和需求，沿调用链排查同类问题。修复后执行回归测试和独立复审，按影响范围完成现场验证并记录证据。审查或必要验证未通过的批次保留待办，无依赖的批次继续推进。
- 获得合入授权后，核对远端仓库、主线和已验证的提交，逐批合入并确认 GitHub `main` 的实际结果。保护原分支和本地改动，将剩余批次依赖顺序理清后依次 rebase 到最新主线。复查冲突和跨批次调用，重跑受影响的验证。已合入且未受影响的内容退出常规差异审查。

## 项目专项 Review 规则

- 安全机制变更须独立审查和验证。检查失权、回执丢失、取消及接管时是否越权发令、重复执行、提前释放或错误发布。调整安全检查须说明保护条件、成本和等效证明。
- 核对设备地址、CDB、ABI、残差、超时、索引代次和收尾容量。用同条件实测、事务记录和 CDB 跟踪排查普通 GET 扫描索引、冗余访问、队头阻塞和无谓换带。
