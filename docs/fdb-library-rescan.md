# 原生 FDB 带库扫描

`library rescan` 是持久异步管理任务，刷新设备库存和巡检结果。它使用当前带库 owner 的受管设备线程，不调用 EE，不搬带、不装卸、不格式化，也不导入 LTFS 文件索引。`library list/show` 和 `tape list/show` 查询扫描缓存；文件索引导入由 `tape import` 负责。

```bash
ltfsctl -e NODE:7411 library rescan -l SERIAL
ltfsctl -e NODE:7411 task show TASK_ID
ltfsctl -e WRITER:7411 task cancel TASK_ID
```

省略 `-l` 会逐库提交所有已配置带库。多库扫描时，每个库一旦返回新任务或在途任务的号码，CLI 立即将该库的状态和任务号写到 stderr，最后在 stdout 输出汇总 JSON。同一库发生冲突时继续提交其他库。只要有库未确认创建新任务，命令最终以非零状态退出。

HTTP 客户端可直接发送空正文的 `POST /libraries/SERIAL/admin/library/rescan`。服务端在 FDB 登记任务后返回 `202 Accepted` 和 `{"task_id":"NAMESPACE:SERIAL:EPOCH:OPERATION"}`，设备扫描随后执行。已有排队或运行中的扫描时返回 `409 Conflict` 和 `{"error":"rescan_in_progress","task_id":"…"}`，其中任务号指向现有任务。同一事务检查在途扫描并登记新任务。当前任务到达终态后，可再次提交新扫描。Rust SDK 的 `FdbClient::rescan_library` 使用同一入口。

`task show` 查询至 `succeeded`、`failed` 或 `cancelled`。HTTP 查询用 `GET /libraries/SERIAL/admin/tasks/EPOCH/OPERATION`。`owner-readonly` 端点可以提交和查询扫描。取消排队任务须使用挂载该库的 `owner-writable` 端点，向同一路径加 `/cancel` 发送 POST。查询和取消均通过 `x-tapers-catalog-namespace` 请求头携带任务号中的 namespace。已经运行的扫描须等待原回执。

提交响应丢失或成功回执无法核验时，可用 `task list -l SERIAL` 核对受理结果。再次发送空正文是一次新提交，仍受同库在途检查约束。

兼容客户端可以继续提交包含 `version`、`library`、`namespace`、`epoch`、`operation` 和 `change: {"kind":"library-rescan"}` 的完整 JSON，并携带 `x-tapers-catalog-namespace`。同一原请求返回原任务及原回执，新的完整请求也受同库在途检查约束。 SDK 提交旧版保存的扫描请求时也使用该入口，并沿用原 namespace、epoch 和 operation。旧客户端向 `/admin/requests` 提交原请求时，元数据只读端点可在查询路由前明确拒绝派发。

所有扫描受理节点升级后，同库单任务限制才对集群所有入口生效。升级前已登记的扫描任务沿原队列执行。元数据只读入口允许查询任务，提交由 owner 服务受理。 元数据只读端点返回 HTTP 503、`error: "writer_route_unavailable"`、`dispatched: false` 和 `reason: "metadata_only"`。SDK 在本次提交中跳过已确认只读的端点，继续尝试其他端点。所有端点都明确只读时立即返回拒绝。 扫描提交在查询带库路由或读取管理窗口时若遇到临时 FDB 故障，服务端同样返回 `dispatched: false`，SDK 可以尝试其他端点。开始入队后，结果不确定的请求须先核对任务记录。

执行时先持久化 `running`，再采样完整库存。成功时在同一个 FDB 事务中提交库存、巡检和任务终态。失败时保留设备诊断及尝试时间，沿用上一次完整库存和 `last_success`。当前 owner 提交回执未确认时保留原样本，优先确认原提交。

执行需要同一库、路由、冻结点和 owner 轮次，实际 Serving 多数派许可及同源设备守护。FDB 超时、失权或回执未知不等于未提交；保留原意图，按原身份核对。元数据等待预算为5秒并每25毫秒复核资格，失败退避并加入抖动。持久损坏停止当前轮次，保留诊断，不自动修复。

新 owner 可以接管原 queued/running 的 library-rescan 并重新采样，因为此任务只读取设备状态；已终结任务返回原回执，不重新扫描。这个接管规则不适用于写带、搬带、格式化或其他介质变更。

EE 命令文档说明 rescan 刷新带库资源，show 读取缓存。本实现复用现有完整 READ ELEMENT STATUS 采集，不声称复制 EE 内部尚未观测的完整 SCSI 调用序列。

## 真实 B 库验收（2026-11-06）

实际部署源码 `4e2e63431fd2591c8d7362c3f262ded961159e16`，三节点使用原 B-only 配置、新三节点 FDB 和既有 namespace。非 owner 208 入口的 CLI 与 HTTP 均完成异步扫描，得到提交后的 8 盘磁带、2 个驱动器新观测；三节点查询和原请求重放返回相同终态。完整新增事件范围为六条任务状态事件，没有新增库存或巡检事件。负 namespace、未知字段及错误任务种类在 208 入口被拒绝。

真实任务已 succeeded 后，受限代理才破坏202正文；CLI 报告结果未定，原文件字节不变，随后查询和原请求重放恢复同一终态。真实 queued 取消及重复取消在三节点返回相同 cancelled，原检查点保留。计划停止 owner 1 / epoch 207055 后，16个原请求全部成功，事先观察为 queued 的15个由 owner 2 / epoch 208225 完成；原服务正常恢复。这是计划交接，不是断电或进程崩溃测试。

在 CLI 请求文件已持久保存、POST 尚未送达后端的边界，实际停止新 FDB 208、209 的原服务，确认读取1031、真实管理 POST 返回503及 CLI 结果未定。故障期间三台设备的 PR generation、注册键和 holder 保持不变。恢复原 FDB 服务与数据后，原请求成功完成，此前已提交任务、56/57事件原字节及首个未确认通知批次保留。旧 FDB 的故障期间和恢复后健康检查均通过，属于离散核对。

专属任务订阅的21个原任务与62条状态事件逐身份、逐状态完全匹配，无重复或整组遗漏；原库存订阅仅收到空过滤批次。先保存完整批次再显式 ACK，两个自有消费者在三节点均确认至119、pending为空，事件和消费者仍保留。最终严格 SDK 与独立控制面/FDB/三设备 PR 审计一致：owner 2 / epoch 209476、key `0x4c02000000033244`，三节点就绪；三节点 HTTP 显式确认 pool lto8 revision 6、零磁带归属。

软件检查含393项全特性单元测试、完整默认测试、全目标全特性检查、严格Clippy与格式检查。隔离 FDB / 模拟设备另测扫描失败保留旧库存、running回执未知前不发CDB、原样本重试不再采样、终态回执未知阻止周期覆盖、传输失权与原running任务接管。物理测试没有构造介质错误、断电或故障恰逢设备命令执行的精确瞬间；这些结果不能互相替代。日志写盘失败不阻断恢复的边界通过实际 finally 及远程恢复代码的模拟 OS 测试验证。

本片未执行 MOVE、装卸、格式化或介质文件读写。A 库及 B 的备用6070预留域继续隔离。LTFS 索引导入、单盘健康采集与 S3/FUSE 写入仍需独立接线及实物验收。原始证据位于维护主机 `/work/tmp/tape-native-library-rescan-physical-20261106/`。
