---
title: Tape Vault 磁带库管理控制台（v1）
type: spec
labels:
  - ready-for-agent
status: open
---

# Tape Vault 磁带库管理控制台（v1）

> 此文保留初版需求。当前页面、资源边界和验收用例见[磁带库管理平台 UI 设计](../../docs/reference/tape-vault-ui-design.md)。

## Problem Statement

当前 `tape-vault` 的磁带库运维与日常管理完全依赖 `ltfsctl` 命令行和手工拼接 HTTP JSON 请求。运维人员在管理多台**物理带库**、划分**逻辑带库**资源、巡检**驱动器**与 HA 节点、维护**存储池**、执行**磁带**生命周期操作以及追踪异步**管理任务**时面临以下痛点：

- 缺乏统一的可视化控制台来总览集群健康度、带库库存、容量分布与任务积压，排查问题需多次切换命令并人工关联输出。
- `ltfsd` 管理接口具有严格的协议约束（**目录命名空间**请求头、**逻辑带库**作用域头、**管理代次**绑定、键按字典序紧凑序列化的规范 JSON 以及操作 UUID 幂等要求），手工调用极易出错。
- 格式化、**磁带回收**、**带库交还**与删除操作具有高风险或破坏性，命令行交互缺少直观的影响范围预览与二次确认保护。
- 当网络波动或请求超时导致结果未知时，运维人员容易误换新请求重放，违背“保留原操作 ID 核对状态或幂等重试”的一致性原则。

## Solution

提供一个与现有 Lustre 在线冷热分层控制台（`robinhood-tiering-console`）视觉与交互风格一致的 Web 磁带库管理控制台，作为独立静态前端应用部署，通过反向代理对接 `ltfsd` 现有管理 HTTP API（不修改后端 Rust 服务）：

- 以深色顶栏 + 可折叠白色左侧 7 项导航菜单 + 顶部**物理带库**切换器 + 圆角表格卡片 + 右侧详情/表单抽屉的统一布局，覆盖资源总览、**物理带库**、**逻辑带库**、**驱动器**与节点、**存储池**、**磁带**与**管理任务** 6 大核心管理能力。
- 在前端协议层自动封装**目录命名空间**、`x-tapers-logical-library` 作用域头、**管理代次**获取与规范 JSON 序列化，屏蔽底层协议复杂度。
- 对高危/破坏性操作强制实施显式二次确认门禁；对 `202 Accepted` 异步**管理任务**提供全局活跃任务角标轮询与完整游标分页账本；对超时/断连产生的**待核对意图**在浏览器本地持久化原操作 ID，支持刷新后核对终态或安全幂等重试。
- 当服务降级、处于只读模式或任务队列满时，通过顶部横幅与原始错误透传向用户如实呈现可用范围与失败原因。

## User Stories

### 集群总览与导航

1. As a tape operations engineer, I want to land on a Resource Overview page showing cluster readiness, node role/Leader status, VIPs, and a summary table of all **物理带库**, so that I can assess system health at a glance.
2. As a tape operations engineer, I want to switch the active **物理带库** from a global selector in the top header (defaulting to the cluster's `default_library`), so that all library-scoped pages immediately reflect the selected library.
3. As a tape operations engineer, I want to see a clear global warning banner whenever `/readyz` reports degraded/unready or a write operation fails due to read-only mode (`405 read_only`), so that I never mistake a degraded or read-only node for a healthy writer.
4. As a tape operations engineer, I want to collapse and expand the left navigation sidebar while keeping the visual styling consistent with the reference Lustre console, so that I have maximum horizontal space for dense inventory tables.
5. As a tape operations engineer, I want to jump directly from the Resource Overview summary cards or library rows to Drives, Pools, Tapes, or Tasks for that library, so that I can drill into issues in one click.

### 物理带库管理与带库交还

6. As a tape operations engineer, I want to view the list of all configured **物理带库** with their serial numbers, drive counts, active **目录命名空间**, and handoff status, so that I can monitor multi-library inventory.
7. As a tape operations engineer, I want to open a right-side detail drawer for a **物理带库** showing its detailed inventory summary, active **管理代次**, and handoff receipt details, so that I can inspect library state without leaving the list.
8. As a tape operations engineer, I want to trigger a physical inventory rescan (`Rescan`) on a **物理带库** and track the resulting asynchronous **管理任务**, so that newly inserted or moved media are reflected in the catalog.
9. As a tape operations engineer, I want to initiate a **带库交还** (`Release`) to hand a **物理带库** over to an external application after passing an explicit high-risk confirmation modal, so that I do not accidentally release a production library.
10. As a tape operations engineer, I want to re-acquire (`Acquire`) a released **物理带库** by referencing the original `release` receipt UUID (auto-filled when known, editable if needed), so that normal service can safely resume after external maintenance.
11. As a tape operations engineer, I want to query the live status and phase of any **带库交还** operation by its operation UUID, so that I can verify whether release or acquire is still in progress, blocked, or completed.

### 逻辑带库管理

12. As a tape operations engineer, I want to view all **逻辑带库** under the active **物理带库** alongside a summary of unallocated drives, storage slots, and I/E slots, so that I can plan resource partitioning accurately.
13. As a tape operations engineer, I want to inspect a **逻辑带库** in a right-side detail drawer showing its assigned drives, storage slots, I/E slots, revision number, and observed inventory, so that I can verify resource boundaries.
14. As a tape operations engineer, I want to create a new **逻辑带库** via a form drawer by specifying its name and selecting available drives, storage slots, and I/E slots, so that I can isolate workloads within a physical library.
15. As a tape operations engineer, I want to edit an existing **逻辑带库**'s name and resource allocation using its current revision number, so that I can adjust partitions safely with optimistic concurrency protection.
16. As a tape operations engineer, I want to delete an unreferenced **逻辑带库** after an explicit confirmation modal, so that idle physical resources are returned to the unallocated pool.
17. As a tape operations engineer, I want to track the change receipt and activation status of **逻辑带库** mutations by operation UUID, so that I know when resource reassignments take effect.

### 驱动器与节点管理

18. As a tape operations engineer, I want to view a Drives & Nodes page with separate tabs for **驱动器** and cluster participant nodes under the active **物理带库**, so that I can inspect hardware and HA membership in one place.
19. As a tape operations engineer, I want to filter **驱动器** by **逻辑带库**, status, or serial number search, so that I can quickly locate a specific drive.
20. As a tape operations engineer, I want to open a detail drawer for a **驱动器** showing its serial number, loaded tape barcode, enabled state, role (`m`/`r`/`g`), and current policy, so that I can diagnose drive issues.
21. As a tape operations engineer, I want to edit a **驱动器**'s policy (`enabled` toggle and `role` selection among `m`/`r`/`g`) via a form drawer that submits a durable management request, so that I can drain or repurpose drives safely.
22. As a tape operations engineer, I want to inspect each cluster node's status, role, and details in a right-side detail drawer, so that I can verify HA participation.

### 存储池管理

23. As a tape operations engineer, I want to view all **存储池** in the active **物理带库** and filter them by **逻辑带库** (using the native scope header) or pool name, so that I can manage pools within their resource boundaries.
24. As a tape operations engineer, I want to open a detail drawer for a **存储池** showing its UUID, name, file limit, policy attributes (such as `media_restriction`), revision, and assigned tape summary, so that I can inspect pool configuration.
25. As a tape operations engineer, I want to create an empty **存储池** via a form drawer specifying name and file limit, so that I can provision new storage groups quickly.
26. As a tape operations engineer, I want to create a **存储池** with pre-selected **磁带** barcodes and run a read-only dry-run preview (`Preview`) before submission, so that I can verify tape eligibility and formatting impact beforehand.
27. As a tape operations engineer, I want to be blocked by an explicit high-risk confirmation modal whenever creating a **存储池** with `confirm_format` enabled, showing the exact target barcodes, so that blank/reusable media are never formatted accidentally.
28. As a tape operations engineer, I want to track asynchronous tape-backed pool creation status by its creation UUID, so that I can monitor formatting and assignment progress to completion.
29. As a tape operations engineer, I want to modify a **存储池**'s policy attributes via an edit drawer, so that I can update restrictions or settings without recreating the pool.
30. As a tape operations engineer, I want to delete an empty **存储池** after an explicit confirmation modal, and see the exact backend refusal reason if the pool still contains tapes or directory entries, so that data is never orphaned.

### 磁带库存与生命周期操作

31. As a tape operations engineer, I want to view all **磁带** in the active **物理带库** (or scoped to a specific **存储池** / **逻辑带库**) with barcode search, status filters, and a toggle between decimal (TB/GB) and binary (TiB/GiB) capacity units, so that I can analyze media utilization accurately.
32. As a tape operations engineer, I want to open a detail drawer for a **磁带** showing its barcode, physical slot/location, pool ownership, online/offline and blacklist attributes, capacity breakdown, and policy, so that I can inspect full media state.
33. As a tape operations engineer, I want to move an unassigned or pooled **磁带** to `homeslot` or `ieslot` via a Move action drawer, so that I can load or export physical cartridges.
34. As a tape operations engineer, I want to assign a **磁带** into a **存储池** (`Assign`), with an explicit high-risk confirmation modal whenever formatting is enabled, so that media provisioning is both convenient and safe.
35. As a tape operations engineer, I want to unassign a **磁带** from its **存储池** (`Unassign`) after confirmation, so that zero-reference cartridges can be returned to the free pool without erasing media.
36. As a tape operations engineer, I want to import an existing LTFS index or refresh the FDB catalog for a pooled **磁带** (`Import`), so that external or existing LTFS volumes can be cataloged without formatting.
37. As a tape operations engineer, I want to take a pooled **磁带** offline (`Offline`) or bring it online with physical mount verification (`Online`), so that I can control media availability for maintenance.
38. As a tape operations engineer, I want to update **磁带** attributes (`Set`, such as blacklist and offline flags) via a form drawer, so that I can quarantine problematic cartridges.
39. As a tape operations engineer, I want to trigger non-destructive label/index/structure validation (`Validate`) on a **磁带**, so that I can verify cartridge integrity without reading full file payloads.
40. As a tape operations engineer, I want to initiate destructive **磁带回收** (`Reclaim`) on a pooled **磁带** only after passing a strict high-risk confirmation modal that displays the target barcode, pool, and irreversible re-initialization warning, so that reclaim is never triggered inadvertently.

### 管理任务、异步轮询与故障恢复

41. As a tape operations engineer, I want to see a non-blocking notification with the **管理任务** ID immediately after submitting an async operation (`202 Accepted`), and see an active-task badge/drawer in the top header that automatically polls running tasks every 3 seconds until they reach a terminal state, so that I can keep working while hardware operations execute.
42. As a tape operations engineer, I want to browse the cursor-paginated **管理任务** ledger (100 items per page) with status filters and open a detail drawer showing the full request intent, phase, receipt, and verbatim backend error details, so that I can audit and troubleshoot operations.
43. As a tape operations engineer, I want to cancel a `queued` **管理任务** from the task list or detail drawer (and see cancel disabled or explicitly explained for `running`/terminal tasks), so that I can abort pending operations safely.
44. As a tape operations engineer, I want any stateful management request whose HTTP outcome is unknown (timeout or network disconnect) to be persisted in browser storage as a **待核对意图** retaining its original `operation` UUID, `epoch`, `namespace`, target library, and canonical request body, so that reloading the page does not lose track of in-flight intent.
45. As a tape operations engineer, I want to inspect all **待核对意图** items in the Tasks view and explicitly choose "查询状态" (query status by original `operation` ID) or "按原操作 ID 重试" (idempotent retry with the exact same payload and UUID), and never have the UI silently generate a new UUID for an unknown-result operation, so that non-idempotent hardware actions are never duplicated.
46. As a tape operations engineer, I want to clear a **待核对意图** from local storage only after its terminal state is confirmed from the server (or via an explicit user-confirmed dismiss action when the server confirms it was never admitted), so that uncertain operations remain visible until resolved.

## Implementation Decisions

### 架构与部署边界

- **独立静态前端应用**：管理控制台作为独立 SPA 构建（Umi 4 + Webpack + React + TypeScript + Ant Design 5 + Ant Design Pro 布局/表格组件），输出静态资源部署于 `/console/` 路径下，不修改 `ltfsd` Rust 后端代码（参见 ADR 0007）。
- **反向代理接入**：开发环境通过 Umi proxy 将 `/api/*` 转发至可配置的目标环境变量（`LTFSD_TARGET`，默认本地端口）；生产环境提供标准 Nginx 反向代理配置模板，将 `/console/` 指向静态构建目录、`/api/` 转发至 `ltfsd` VIP 或节点。
- **视觉与主题对齐**：完整复刻参考控制台（`robinhood-tiering-console`）的设计令牌与布局结构——深蓝顶栏（`#001529`，64px）、白色可折叠左侧菜单（215px/64px，选中态 `#f0f9ff` 配 `#2a68bf` 文字与左边框）、浅灰底色（`#f0f2f5`）、主色 `#2a68bf`、语义化状态药丸标签（成功/警告/危险/中性）、圆角白色表格卡片（`1px solid #e0e7ef`）、等宽字体呈现条码/序列号/UUID，以及统一采用右侧 `Drawer` 承载详情展示与创建/编辑表单。

### 模块划分与职责

1. **协议与 API 客户端模块（API Client & Canonical Serialization）**
   - 提供统一的 HTTP 请求适配层，集中处理 `/api` 前缀、JSON 解析、错误模型归一化（保留 HTTP 状态码、后端 `error` 字段、中文 `detail` 及原始响应体）。
   - 实现确定性的**规范 JSON 序列化器**：递归按 Unicode 码点字典序排列所有对象键、去除空白、拒绝无效/重复键，确保满足 `ltfsd` 管理接口的规范 JSON 校验要求。
   - 自动注入作用域请求头：写操作与带库作用域查询注入 `x-tapers-catalog-namespace`；启用逻辑带库过滤时注入 `x-tapers-logical-library`。
   - 提供各领域 API 封装：集群与就绪查询、物理带库与 Context/Rescan/Handoff、逻辑带库 CRUD 与变更/激活查询、驱动器与节点查询及策略修改、存储池 CRUD/预检/建池状态、磁带查询与全生命周期操作、管理任务列表/详情/取消与统一管理请求预检/提交。

2. **全局带库上下文与健康状态模块（Library Context & Health）**
   - 应用启动时拉取集群状态（`/cluster`）、就绪状态（`/readyz`）与带库列表（`/admin/libraries`），默认选中 `default_library` 并拉取对应 `/admin/context`（缓存当前 `namespace` 与 `epoch`）。
   - 切换顶部**物理带库**选择器时刷新对应上下文，并在请求返回 `409 namespace_changed` 或代次冲突时自动提示并重新拉取上下文。
   - 维护全局降级/只读状态提示（`/readyz` 非就绪、`405 read_only`、`ManagementQueueFull`）。

3. **待核对意图账本与活跃任务轮询模块（Pending Intent Ledger & Task Poller）**
   - **意图持久化**：在发出任何有状态管理写请求前，先生成并固定 `operation` UUID（及规范请求体、`library_serial`、`namespace`、`epoch`、目标路由与摘要信息），存入基于 `Storage` 接口的本地账本；收到明确 HTTP 响应（如 `200`/`202` 或确认未接纳的 `400`/`405`）后更新或移除；遇到超时/网络中断/5xx 未知结果时标记为 `result_unknown` 并持久保留。
   - **安全恢复**：提供按原 `operation` 查询服务端状态（如 `/tasks/{epoch}/{operation}`、`/handoffs/{operation}`、`/pool-create/{id}`、`/logical-libraries/.../changes/{operation}`）及原样重发同一规范请求体（不更换 UUID）的能力。
   - **活跃任务轮询**：维护顶栏「运行中任务」集合，以 3 秒间隔轮询所有 `queued`/`running` 任务，到达终态（`succeeded`/`failed`/`cancelled`）后自动停止轮询并触发通知与当前视图数据刷新。

4. **高危操作确认门禁组件（Destructive Action Gate）**
   - 统一的二次确认弹窗组件，用于格式化（建池 `confirm_format` / 磁带 `assign` 格式化）、**磁带回收**（`reclaim`）、**带库交还**（`release`）、删除**存储池**与删除**逻辑带库**。
   - 弹窗强制展示操作类型、目标物理带库、目标条码/名称及不可逆影响说明，要求用户显式勾选风险确认或输入目标标识后才启用提交按钮。

5. **7 个业务页面模块**
   - **资源总览**（`/resources`）：集群健康卡片、物理带库汇总表与各资源模块快捷入口。
   - **物理带库**（`/libraries`）：带库列表、详情抽屉、Rescan 触发、Release/Acquire 交还抽屉与回执查询。
   - **逻辑带库**（`/logical-libraries`）：逻辑带库列表、未分配物理资源统计卡片、详情抽屉、创建/编辑资源分配抽屉（带 `revision`）、删除与变更回执追踪。
   - **驱动器与节点**（`/drives`）：双 Tab 视图（驱动器 / 集群节点）、逻辑带库过滤、详情抽屉、驱动器策略编辑抽屉（`enabled`、`role: m/r/g`）。
   - **存储池**（`/pools`）：池列表（支持逻辑带库筛选）、详情抽屉、建池抽屉（空池/选带建池 + `Preview` 预检 + 格式化门禁 + 建池进度追踪）、策略编辑抽屉与删除空池。
   - **磁带管理**（`/tapes`）：磁带列表（按池/逻辑带库/状态筛选、条码搜索、十进制/二进制容量单位切换）、详情抽屉、以及 Move / Assign / Unassign / Import / Online / Offline / Set / Validate / Reclaim 全套操作抽屉与门禁。
   - **管理任务**（`/tasks`）：服务端游标分页任务表（固定 100 条/页）+ 本地**待核对意图**专区（支持查询状态与按原 ID 重试）+ 任务详情/回执抽屉 + `queued` 取消操作。

### API 契约关键约定

- 统一管理请求走 `POST /libraries/{serial}/admin/requests/prepare`（可选预检）与 `POST /libraries/{serial}/admin/requests` 或对应的层级动作路由（如 `/tapes/{barcode}/move`、`/pools/{pool}/tapes/{barcode}/reclaim` 等），请求体均遵循规范 JSON 序列化。
- 磁带已分池与未分池的操作严格区分层级路径：未分池介质使用 `/libraries/{serial}/admin/tapes/{barcode}/(move|assign)`，已分池介质使用 `/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/(move|assign|unassign|import|online|offline|set|validate|reclaim)`。
- 磁带下线（`offline`）入口固定提交 `patch.online = false`；池分页与任务分页使用服务端返回的不透明 Base64URL 游标（`after` / `next`），切换物理带库或逻辑带库时必须清空游标重新翻页。

## Testing Decisions

### 什么是好测试

- **只测外部行为，不测实现细节**：测试通过真实渲染组件或调用领域客户端入口，从用户视角（点击、表单输入、抽屉/弹窗展示、状态变化、网络请求报文）断言结果，不耦合组件内部 state 结构或私有函数。
- **零硬件接触**：所有自动化测试均在纯软件环境中通过模拟 HTTP 响应运行，绝不连接真实磁带库或执行 SCSI 操作。
- **最小最外层接缝（仅 2 个边界）**：
  1. **HTTP 传输边界（`fetch` 拦截层）**：统一模拟 `ltfsd` 的正常响应、异步 `202` 推进、`405 read_only`、`409 namespace_changed`、`ManagementQueueFull`、`503` 及网络超时/断连，并在边界上直接断言发出的 URL、HTTP 方法、请求头（`x-tapers-catalog-namespace`、`x-tapers-logical-library`）与规范 JSON 请求体。
  2. **浏览器存储边界（`Storage` / `localStorage`）**：验证**待核对意图**写入、模拟页面刷新后的状态恢复，以及按原 `operation` UUID 查询或幂等重试时 UUID 与请求体完全不变。
  - 异步轮询时间推进采用测试框架 Fake Timers，验证 3 秒轮询节奏与到达终态后自动停止。

### 测试覆盖模块

1. **规范 JSON 序列化与 API 客户端**：验证嵌套对象键排序、特殊字符/空值处理、作用域请求头注入、错误透传（含只读与命名空间冲突）。
2. **待核对意图与任务轮询**：验证超时后持久化原意图、模拟刷新恢复、按原 ID 重试不换 UUID、活跃任务 3 秒轮询与终态停止、`queued` 取消与 `running` 不可取消行为。
3. **高危操作确认门禁**：验证格式化、Reclaim、Release、删除池/逻辑带库在未完成显式确认前无法发出写请求，确认后发出精确报文。
4. **6 大业务模块核心流程**：各模块覆盖列表加载/筛选、详情抽屉、关键写操作提交流程及降级/报错展示。

### 既有测试参考

- 本仓库此前无前端测试先例；后端已有大量的 HTTP 路由与协议边界测试（例如 `ltfsd` HTTP 控制面与目录路由测试，验证状态码、请求头校验、规范 JSON 与幂等语义），前端测试将沿用相同的“协议契约 + 故障注入 + 恢复验收”思路，确保与后端严格对齐。

## Out of Scope

- **多副本池管理**（`/admin/replicated-pools/*` 的创建、状态、文件副本分布与冲突裁决）——留作二期。
- **外部事件通知中心**（`/admin/notify/*` 消费者管理、SSE 实时事件流订阅与 ACK）——留作二期。
- **FDB 文件与对象浏览/上传/重命名**（`/v1/fdb/*` 数据面接口）——留作二期。
- **用户登录、鉴权与 RBAC 权限体系**——当前 `ltfsd` 管理接口无鉴权，首期作为内网/实验室运维控制台。
- **`ltfsd` Rust 后端改动与直连 SCSI 本地操作**——不修改任何 Rust 服务代码，不引入前端托管到 `ltfsd`。

## Further Notes

- 生产环境部署时，建议 Nginx 对 `/api/` 设置合理的代理超时并关闭缓冲（为后续二期 SSE 预留兼容性），前端对单次管理请求超时后应保守转入**待核对意图**而非盲目重发。
- 开发联调可直接将 `LTFSD_TARGET` 指向任意 Holo 模拟集群或实验室只读/测试节点；若涉及物理带库写操作验证，须严格遵循仓库设备安全规范并获得显式确认。
