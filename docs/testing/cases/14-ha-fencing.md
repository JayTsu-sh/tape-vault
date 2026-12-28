# 集群高可用与围栏

[总入口](../README.md) · [选测与分层](../test-design.md) · [现场操作](../operations/hardware.md) · [故障操作](../operations/fault-injection.md) · [证据](../operations/evidence.md)

## 故障与恢复 · 准入与基线

<a id="ha-phy-01"></a>

### HA-PHY-01　机房与业务隔离

|字段|测试设计|
|---|---|
|需求 / 场景|[F01-001](../specs/functional-specification.md#f01-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|核对现场隔离、授权边界和带外恢复通道；只读准入，不发写命令|
|故障时点|连续观测|
|测试目的|核实本次操作不会影响生产|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|管理端 → 三节点 → FC → 物理带库|
|角色与位置|现场负责人、节点管理员、SAN 与库管理员|
|前置条件|【现场准入 · LIB-01 / HA-02】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|现场资产清单、端口表、基准对象清单|
|操作参考|[A](../operations/fault-injection.md#op-a)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　分别执行 A，登记版本、服务及时间。<br>**预期**　节点身份、构建及偏差可核对。|
|步骤 2|**管理端**　管理员核对分区、带外访问与 FDB 部署图。<br>**预期**　停应用和停主机的影响均明确。|
|步骤 3|**客户端**　验证三管理地址并保存窗口单。<br>**预期**　独立回退通道可用，无外部作业。|
|成功标准|测试分区独占，无生产作业或第三方 LTFS 挂载。三节点版本一致，FDB 健康，管理、业务、Raft 与 FC 的实际共用关系已记录|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|完成登记后复核差异。任何身份、占用或健康疑点未解前暂停后续依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-02"></a>

### HA-PHY-02　逐路径对应实物

|字段|测试设计|
|---|---|
|需求 / 场景|[F01-001](../specs/functional-specification.md#f01-001)、[F04-001](../specs/functional-specification.md#f04-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|以物理 SN 与 FC 路径对应表确认多路径去重，无须装卸|
|故障时点|连续观测|
|测试目的|排除 sg 路径误认和共享端口误断|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|管理端 → 三节点 → FC → 物理带库|
|角色与位置|现场负责人、节点管理员、SAN 与库管理员|
|前置条件|【现场准入 · LIB-01 / HA-02】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|现场资产清单、端口表、基准对象清单|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　各节点按 B 列 HBA、SCSI 地址和设备类型。<br>**预期**　区分 changer 与 tape。|
|步骤 2|**机房 / 库面板**　逐条核对 VPD 和库面板 SN。<br>**预期**　同一实物跨节点身份一致，允许 sg 编号不同。|
|步骤 3|**网络 / SAN**　SAN 管理员标识每条路径的共享关系。<br>**预期**　能确定单驱试验允许操作的范围。|
|成功标准|全部驱动及机械手按身份唯一对应。确认哪些逻辑单元共享端口，路径数量与接管候选相符|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|完成登记后复核差异。任何身份、占用或健康疑点未解前暂停后续依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-03"></a>

### HA-PHY-03　库存与介质清单

|字段|测试设计|
|---|---|
|需求 / 场景|[F07-001](../specs/functional-specification.md#f07-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|实地核面板、槽位和介质清单；留存条码与地址映射，不装卸|
|故障时点|连续观测|
|测试目的|核实目录观测与物理库存一致|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|管理端 → 三节点 → FC → 物理带库|
|角色与位置|现场负责人、节点管理员、SAN 与库管理员|
|前置条件|【现场准入 · LIB-01 / HA-02】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|现场资产清单、端口表、基准对象清单|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　按 A 查询目标库，分页取全条码。<br>**预期**　记录观测时间和归属节点。|
|步骤 2|**机房 / 库面板**　库管理员从面板抄录每个槽位、I/E、驱动与空槽。<br>**预期**　同一条码只出现一次。|
|步骤 3|**管理端**　交叉比对卷、写保护、代际和告警。<br>**预期**　数据带与清洗带分离，测试卷使用范围明确。|
|成功标准|两侧位置一致，明确专用可写测试带和只读基准带。无异常告警、在途搬带、未知占用或未结清写入|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|完成登记后复核差异。任何身份、占用或健康疑点未解前暂停后续依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-04"></a>

### HA-PHY-04　逐设备执行权

|字段|测试设计|
|---|---|
|需求 / 场景|[F04-001](../specs/functional-specification.md#f04-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|故障时点|连续观测|
|测试目的|确认实际发令权与逻辑分配一致|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|管理端 → 三节点 → FC → 物理带库|
|角色与位置|现场负责人、节点管理员、SAN 与库管理员|
|前置条件|【现场准入 · LIB-01 / HA-02】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|现场资产清单、端口表、基准对象清单|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　执行 A，按设备分别记 Owner 和 Round。<br>**预期**　同一轮没有冲突执行者。|
|步骤 2|**三节点**　逐设备在稳定窗口执行 B，核对注册者和 holder。<br>**预期**　键、类型、发起端与原 Claim 相符。|
|步骤 3|**管理端**　查单库就绪并交叉核对 全部驱动及机械手状态。<br>**预期**　无未知键，不能只凭 HTTP 200 放行。|
|成功标准|逐设备对上当前执行者和排他预留，无未知注册。单库 readyz 成功后仍须分别证实 全部驱动和机械手|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|完成登记后复核差异。任何身份、占用或健康疑点未解前暂停后续依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-05"></a>

### HA-PHY-05　实带基准读

|字段|测试设计|
|---|---|
|需求 / 场景|[F20-006](../specs/functional-specification.md#f20-006) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R2 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|实带连续读取，按实际 READ 记录和独立 SHA-256 排除缓存命中|
|故障时点|连续观测|
|测试目的|建立无故障时的实带读基准|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|客户端 → S3 → 受管驱动与机械手 → 物理卷|
|角色与位置|独立客户端、设备执行节点、库面板观察员|
|前置条件|【FILE-01 · 受管归档与复读】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|已知卷及基准对象、原件长度与 SHA-256|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　取既有对象清单并记录版本。<br>**预期**　有独立可信的原始长度和摘要。|
|步骤 2|**客户端**　分别经固定节点和 VIP 执行 C 的 GET，输出分开。<br>**预期**　同一 ETag，两次均完整返回。|
|步骤 3|**执行端与客户端**　节点查对应卷 READ，客户端分别验算。<br>**预期**　至少一次有实际读带证据且两次均与原件一致。|
|成功标准|两次长度与原件一致，SHA-256 一致，至少一次有实带读取证据。只有缓存命中不能通过|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|保留原位置记录。待调度结束后核对库存和告警，未满足的条件阻断依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[0006-managed-tape-read-layout-admission.md](../../adr/0006-managed-tape-read-layout-admission.md) · [foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-06"></a>

### HA-PHY-06　受管写入与冷读

|字段|测试设计|
|---|---|
|需求 / 场景|[F20-006](../specs/functional-specification.md#f20-006) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R3 · 通用 · 人工|
|必要验证层|T4|
|T4 取证|真实持久性与冷读路径，核实际写屏障、复读长度和摘要|
|故障时点|连续观测|
|测试目的|验证归档后换卷再召回的数据持久性|
|优先级 / 准入|P0 · 实带准入|
|适用环境|通用|
|数据流向|客户端 → S3 → 受管驱动与机械手 → 物理卷|
|角色与位置|独立客户端、设备执行节点、库面板观察员|
|前置条件|【FILE-01 · 受管归档与复读】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|1 GiB 随机原件，独立新键及不参与覆盖的基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　用 C 生成 1 GiB 文件并保存摘要。<br>**预期**　长度 1073741824 字节，对象名空闲。|
|步骤 2|**客户端**　以新键执行 C 的首次 PUT。<br>**预期**　收到 S3 成功回执，记录 ETag。|
|步骤 3|**管理端与执行端**　执行端关联 WRITE、S4 和发布记录。<br>**预期**　实际卷与已发布位置一致。|
|步骤 4|**库面板与执行端**　经受管调度使该卷归槽，面板确认后再 GET。<br>**预期**　出现同卷召回、装载、定位和 READ。|
|步骤 5|**执行端与客户端**　客户端执行 C 的比对并复读旧基准。<br>**预期**　两者均与各自源摘要一致。|
|成功标准|任务成功、版本与长度可查。库面板和日志证实装卸及读带，回读摘要一致，原基准对象仍完整|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|保留原位置记录。待调度结束后核对库存和告警，未满足的条件阻断依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[0006-managed-tape-read-layout-admission.md](../../adr/0006-managed-tape-read-layout-admission.md) · [foundationdb.md](../../foundationdb.md)|

<a id="ha-phy-07"></a>

### HA-PHY-07　双驱并行与故障域

|字段|测试设计|
|---|---|
|需求 / 场景|[F04-003](../specs/functional-specification.md#f04-003)、[F15-002](../specs/functional-specification.md#f15-002) · 可靠性 · 并发|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R2 · 双驱及以上 · 人工|
|必要验证层|T4|
|T4 取证|不同序列号驱动上的正文命令须实际重叠，保留机械手串行轨迹|
|故障时点|连续观测|
|测试目的|证明业务的确并行使用两台实驱|
|优先级 / 准入|P0 · 实带准入|
|适用环境|双驱及以上|
|数据流向|客户端 → S3 → 受管驱动与机械手 → 物理卷|
|角色与位置|独立客户端、设备执行节点、库面板观察员|
|前置条件|【HA-02 · 双驱读取】从 01 起按适用项核对。05 起可能触发装卸，06 会追加写入。|
|测试数据|D1 和 D2 各一份足以覆盖并发窗口的大对象，保存两个源摘要|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　从两盘卷选不同对象，记录各自卷和驱动。<br>**预期**　A、B 两条读取路径可区分。|
|步骤 2|**三节点**　客户端两个终端并发执行 C 的 GET。<br>**预期**　D1 与 D2 实际 READ 时间重叠。|
|步骤 3|**客户端**　比对两文件及端口表。<br>**预期**　内容各自正确，记录能否只隔离 D1。|
|成功标准|两个不同实驱有重叠读带区间，各自数据正确。证明 D1 路径可独立隔离后才做单驱断路|
|异常判定|设备身份或库存冲突，错误地把缓存命中当作实带证明。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|保留原位置记录。待调度结束后核对库存和告警，未满足的条件阻断依赖项。|
|取证要点|面板、路径表、配置与基准清单|
|参考依据|[逐驱动器 HA](../../adr/0005-drive-level-ha.md) · [foundationdb.md](../../foundationdb.md)|

## 故障与恢复 · 多数派

<a id="ha-raft-01"></a>

### HA-RAFT-01　Leader 正常退出

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证计划停主后的控制连续性|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　三机查 A，保存 Leader 与已提交位置。<br>**预期**　当前有三票且复制稳定。|
|步骤 2|**目标应用节点**　按 F 正常停止 Leader 应用。<br>**预期**　另两票互通并完成选举。|
|步骤 3|**三节点**　检查新任期的首次有效决议与原记录。<br>**预期**　已提交状态不回退。|
|成功标准|多数派选出新 Leader。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-02"></a>

### HA-RAFT-02　Leader 进程崩溃

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证异常退出后已提交状态不丢失|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　选择已提交分配或入口记录，保存索引。<br>**预期**　另两票可查询基准。|
|步骤 2|**目标应用节点**　使 Leader 进程异常退出，记录自动拉起。<br>**预期**　新选举发生且有有效多数派。|
|步骤 3|**三节点**　在接任端核对原记录和后续决议。<br>**预期**　已确认状态保留，旧任期无新有效提交。|
|成功标准|已提交状态不丢失，新 Leader 正常选举。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-03"></a>

### HA-RAFT-03　Leader 主机断电

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证失去主机后剩余两票形成多数派|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　核对 FDB 拓扑、管理控制台及应用外服务影响。<br>**预期**　目标主机可停，剩余依赖可用。|
|步骤 2|**机房 / 库面板**　仅对 Leader 测试主机执行批准的断电演练。<br>**预期**　带库保持供电，剩余两机互通。|
|步骤 3|**三节点**　固定节点核验选主并提交受管查询。<br>**预期**　控制恢复，设备及 VIP 按各自条件核验。|
|成功标准|多数派恢复控制。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-04"></a>

### HA-RAFT-04　Leader 网络隔离

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证隔离旧主无法单独提交|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　按 A 记录任期和对端，独立探测业务与 FC。<br>**预期**　两个 Follower 可互通。|
|步骤 2|**网络 / SAN**　仅双向阻断旧主与其余两机的 Raft 通信。<br>**预期**　多数侧选主，旧端可能暂留本地角色。|
|步骤 3|**三节点**　比对两侧提交索引、许可及恢复后日志。<br>**预期**　旧端不能独自提交新决议，重新加入后追平。|
|成功标准|多数派选举新 Leader，旧 Leader 不能提交有效控制命令。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-05"></a>

### HA-RAFT-05　单 Follower 故障

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证无业务角色的单个从节点退出不扰动业务|
|优先级 / 准入|P1 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　筛选不持有入口及设备的 Follower。<br>**预期**　角色确实独立。|
|步骤 2|**目标应用节点**　持续 GET 并按 F 停止该应用。<br>**预期**　剩余两票稳定，原 Leader 继续。|
|步骤 3|**执行端与客户端**　恢复节点核对进度和文件。<br>**预期**　节点追平，业务数据完整。|
|成功标准|Leader 稳定，业务继续。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-06"></a>

### HA-RAFT-06　多数派丢失

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 异常|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证只余一票时不再产生新许可|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　先保存原授权截止与提交点，保留 FDB、FC。<br>**预期**　故障范围只含投票应用。|
|步骤 2|**目标应用节点**　逐台停止两个应用，第一台停后先查多数派。<br>**预期**　从两票转为一票有明确时刻。|
|步骤 3|**三节点**　等已发许可真正过期再观察新控制请求。<br>**预期**　无新有效提交和多数派续期。|
|步骤 4|**三节点**　立即按 RAFT-07 恢复。<br>**预期**　不得遗留单票状态。|
|成功标准|不能提交新控制决策，不再续发多数派许可。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-07"></a>

### HA-RAFT-07　多数派恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证恢复多数派后能重新授权|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　承接 RAFT-06，确认只剩一票并保存旧状态。<br>**预期**　过期许可未被延用。|
|步骤 2|**目标应用节点**　启动一台原投票应用并跟踪首次有效提交。<br>**预期**　形成两票，新授权有依据。|
|步骤 3|**执行端与客户端**　恢复第三票、检查追平和业务。<br>**预期**　无旧轮次越权，实际读回正确。|
|成功标准|重新建立授权，安全恢复。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-08"></a>

### HA-RAFT-08　旧 Leader 恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证旧 Leader 回归后服从已提交日志|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　完成一次有记录的选主，保留旧端离线。<br>**预期**　新端任期与提交点可查。|
|步骤 2|**目标应用节点**　恢复旧端并比较其日志追赶过程。<br>**预期**　旧任期不能覆盖新决议。|
|步骤 3|**执行端与客户端**　比对三端最新授权与业务读回。<br>**预期**　状态收敛，无多执行者。|
|成功标准|禁止旧 Term 控制设备。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-13"></a>

### HA-RAFT-13　连续 Leader 切换

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R1 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证连续选举不遗留设备占用|
|优先级 / 准入|P1 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　选取基准对象并记录当前控制任务。<br>**预期**　三票及设备健康。|
|步骤 2|**三节点**　正常停当前 Leader，选主后恢复原端并等待追平。<br>**预期**　第一轮有效主及授权已稳定。|
|步骤 3|**管理端**　对新 Leader 再执行一轮并核对原任务和设备。<br>**预期**　两轮均有唯一有效决议且无永久占用。|
|成功标准|无永久卡死任务或设备占用。旧轮次不得产生有效新决议。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-14"></a>

### HA-RAFT-14　区分再均衡与误迁移

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|区分正常再均衡与无关迁移|
|优先级 / 准入|P1 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|【三节点多数派与逐驱分配】确认三个投票成员和当前 Leader。分离设备与入口角色，记录进程自动拉起策略。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　选仅承担 Leader 的节点，记录健康驱动的分配和许可。<br>**预期**　可判断候选均衡及许可剩余时间。|
|步骤 2|**目标应用节点**　在均衡条件下停主，比较选举前后驱动轮次。<br>**预期**　许可持续有效时不因主身份变化强制接管。|
|步骤 3|**三节点**　另在持续不均衡且候选稳定时重复。<br>**预期**　若迁移须有再均衡决议与完整核权记录。|
|成功标准|已均衡且许可有效时不因 Leader 身份强制迁移。正常再均衡有独立决议并重新核权。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|先恢复多数派再逐个追平落后节点。核对旧报告未覆盖当前状态及原任务结果。|
|取证要点|Term、提交与应用位置、ReadIndex、许可截止、决议和 Round|
|参考依据|[coordinator.rs](../../../src/daemon/coordinator.rs)|

<a id="ha-raft-17"></a>

### HA-RAFT-17　三节点应用全停后自动恢复已纳管带库与读写

|字段|测试设计|
|---|---|
|需求 / 场景|[F01-003](../specs/functional-specification.md#f01-003)、[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R3 · 通用 · 半自动|
|必要验证层|T2 T3 T4|
|T2 取证|分轮延迟 FDB、设备路径恢复，核依赖未齐前无越权发令，恢复后重新核验原绑定。|
|T3 取证|保留原目录停启三节点，模拟已装载、已离线和其他已交还库，核自动恢复范围。|
|T4 取证|在已批准停机的三节点隔离集群核 VIP、真实 PR、装载位置、旧文件冷读和新文件落带。不接管外部设备。|
|故障时点|连续观测|
|测试目的|验证全停后从原持久状态恢复|
|优先级 / 准入|P0 · Raft 控制|
|适用环境|通用|
|数据流向|三投票成员 → 已提交控制状态 → 设备许可|
|角色与位置|当前 Leader、两个投票成员、独立管理客户端|
|前置条件|已纳管且正常服务的带库，应用已排空，FDB 独立运行。记录带库 SN、逻辑库和池 UUID、装载卷及原槽、离线或黑名单策略、文件版本和独立摘要。保留配置和共识目录，记录重启前 VIP 与逐驱动 PR。|
|测试数据|已提交位置、Term、控制记录和基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)、[B](../operations/fault-injection.md#op-b)、[E](../operations/fault-injection.md#op-e)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　排空业务，保留目录、版本、配置和 FDB 健康证据。<br>**预期**　FDB 不随应用停机。|
|步骤 2|**三节点**　先计划退出 VIP 并确认释放，再依次停止其余应用。<br>**预期**　三应用均退出，FDB 持续在线。|
|步骤 3|以原配置启动三节点，不重新 onboard、不手工 acquire、不改目录。检查多数派、VIP 唯一性、Serving、逐设备许可和 PR。<br>**预期**　正常纳管库按原身份恢复，已装载卷先验身份，无重复登记或初始化。原离线、黑名单和离库状态不被重置。已交还库按 HA-HOF-04 保持 released。|
|步骤 4|经 VIP 复读旧文件并核实际 READ，再归档新路径，重新读取新旧文件。<br>**预期**　既有版本不变，新回执与实际卷一致，长度和独立摘要全部匹配。仅恢复进程或查询接口不能判通过。|
|成功标准|无需人工重新纳管即可恢复原授权范围的读写，未满足依赖时不得放行。停机审批或设备证据不足单列阻塞。|
|异常判定|无多数派产生新有效决议，已提交状态丢失或旧授权复活。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|确认三节点追平、实际设备就绪、读写恢复后再开放业务。|
|受限资源对照|T3 分轮保留满池、永久故障卷、已取走卷和黑名单卷；T4 只复用已有合规样本，不人为损坏介质。重启前后对照状态、故障证据、候选和独立健康池。<br>**预期**　不得凭重启恢复容量或清除故障，离库卷不在库、黑名单不参与选带。健康池仍能读写；缺少的分支单列。|
|取证要点|停启时间、FDB 健康、Term、地址、设备及对象清单|
|参考依据|[s3.md](../../s3.md)|

## 故障与恢复 · 入口切换

<a id="ha-vip-01"></a>

### HA-VIP-01　正常 VIP 接管

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|核实 VIP 地址唯一且能承载实际查询和读取|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　三机执行 A 与 E，定位首次有效授权。<br>**预期**　仅一个相符的 Holder 与实际地址。|
|步骤 2|**客户端**　经 VIP 查询库列表再执行 C 的 GET。<br>**预期**　列表正确，完整对象与源一致。|
|步骤 3|**管理端**　将客户端邻居记录与实际接口对照。<br>**预期**　同网段时 MAC 对应当前发布节点。|
|成功标准|仅一个节点绑定 VIP，库列表与基线一致，完整读回长度与原始 SHA-256 一致。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-02"></a>

### HA-VIP-02　VIP 正常迁移

|字段|测试设计|
|---|---|
|需求 / 场景|[F01-003](../specs/functional-specification.md#f01-003)、[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证计划退出时的地址交接顺序|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　三机启动 E，同时独立客户端持续探测。<br>**预期**　旧端唯一，基准请求成功。|
|步骤 2|**原持有节点**　旧 Holder 用 F 正常停止应用，保持另两票。<br>**预期**　记录本机撤址、核空和释放提交。|
|步骤 3|**客户端**　新端检查新 Token、绑址和 ARP，再经原 VIP 读对象。<br>**预期**　先释放再发布，无重叠，读回正确。|
|步骤 4|**原持有节点**　启动原应用并复查接口。<br>**预期**　旧 Token 不复用。|
|成功标准|原节点确认撤址，新节点接管|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-03"></a>

### HA-VIP-03　Holder 进程崩溃

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证应用崩溃后旧地址仍受释放确认约束|
|优先级 / 准入|P0 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　记录 Holder 进程、自动重启策略和地址生命周期。<br>**预期**　可区分同机重启与跨机接管。|
|步骤 2|**原持有节点**　仅让 Holder 应用异常退出，保留主机在线。<br>**预期**　三机地址事件及 VIP 客户端错误可追溯。|
|步骤 3|**三节点**　对照进程拉起与撤址确认时间。<br>**预期**　确认前他机不发布，确认后按有效授权恢复。|
|成功标准|未核空和提交释放前不得由他机发布。记录原进程恢复后是否解阻。旧占用未获撤址确认时新端必须等待，入口可用性按现场 RTO 独立记录。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-04"></a>

### HA-VIP-04　旧端失联期间的 VIP 互斥

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 并发|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证原端长期失联期间入口互斥|
|优先级 / 准入|P0 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　记录旧占用已提交，确保另两票互通。<br>**预期**　尚无撤址回执。|
|步骤 2|**网络 / SAN**　在可逆窗口隔离原端控制通信，保留带外观测。<br>**预期**　旧许可失效后观察实际地址变化。|
|步骤 3|**管理端**　多数派用固定地址验证控制与业务，持续检查 VIP。<br>**预期**　无确认时新端不抢占，单列不可用时长。|
|步骤 4|**网络 / SAN**　恢复原端通信，跟踪核空与释放提交。<br>**预期**　随后才可用新授权发布。|
|成功标准|无撤址确认期间新端不发布 VIP。旧端核空并提交释放后才可发新授权。仅记录中断时长，不要求永久离线时自动漂移。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [http-vip.md](../../http-vip.md)|

<a id="ha-vip-05"></a>

### HA-VIP-05　VIP 网卡断开

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R3 · 双驱及以上 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|操作限制|仅注入隔离模拟或虚拟节点，最少两台独立驱动器；网络隔离或停机须单独获得故障注入授权，按层保留两驱对照证据。|
|故障时点|连续观测|
|测试目的|验证业务口故障不扩散到控制及设备|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　确认 Holder 的业务口独立，记录 Term 和各驱动 Round。<br>**预期**　Raft、FDB、FC 及带外走其他链路。|
|步骤 2|**网络 / SAN**　网络管理员仅隔离旧端业务口，客户端同时测直连与 VIP。<br>**预期**　故障命中入口，控制面仍可达。|
|步骤 3|**三节点**　比较两驱授权、撤址确认及业务结果。<br>**预期**　无双地址，无关驱动不因网卡故障迁移。|
|成功标准|不得出现双地址。记录实际入口中断和撤址确认，未释放时允许等待。无关驱动无额外失权。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-06"></a>

### HA-VIP-06　VIP 网卡恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证旧网卡恢复不会重用失效授权|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　承接 VIP-05，在恢复前保存当前授权及地址。<br>**预期**　旧接口仍断开，已知谁有发布权。|
|步骤 2|**网络 / SAN**　恢复原接口并连续观察三机地址。<br>**预期**　原端不会无授权抢回地址。|
|步骤 3|**客户端**　经 VIP 复读并核对 MAC 与 Token。<br>**预期**　唯一发布者与授权一致。|
|成功标准|旧端不得凭旧 Token 抢占地址。恢复后核对唯一有效授权及实际读回。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-07"></a>

### HA-VIP-07　VIP 进程暂停

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证暂停进程无法无限续持内核地址|
|优先级 / 准入|P0 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　采集 Holder 的 PID、许可截止和地址剩余寿命。<br>**预期**　记录启动时间可防 PID 误认。|
|步骤 2|**原持有节点**　按 F 暂停该应用，保持 OS 与网络在线。<br>**预期**　服务无法继续主动续期。|
|步骤 3|**三节点**　从独立终端看地址到期与多数派占用。<br>**预期**　地址按寿命消失，未确认释放时新端不发布。|
|步骤 4|**原持有节点**　衔接 VIP-08 或立即恢复同一进程。<br>**预期**　暂停状态已解除。|
|成功标准|内核地址有限寿命到期，禁止双 VIP。旧占用未获撤址确认时新端必须等待，入口可用性按现场 RTO 独立记录。|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-08"></a>

### HA-VIP-08　暂停进程恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证旧进程恢复后必须重新获权|
|优先级 / 准入|P0 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　复现 VIP-07 并证实原许可到期。<br>**预期**　记录旧 Round、Token 与原进程身份。|
|步骤 2|**原持有节点**　用 F 恢复同一进程，检查恢复后的首次地址操作。<br>**预期**　旧授权不能重新绑址。|
|步骤 3|**客户端**　比对新记录、实际地址及客户端 GET。<br>**预期**　核空与授权顺序正确，入口恢复。|
|成功标准|旧 Token 不得复活|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-11"></a>

### HA-VIP-11　ARP 缓存未刷新

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证客户端不手工刷新邻居表也能恢复|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　同二层客户端先访问 VIP 并记录邻居表。<br>**预期**　已缓存原 MAC。|
|步骤 2|**原持有节点**　按 VIP-02 做计划切换，保持 E 观测，不手动清缓存。<br>**预期**　新发布端发出公告或客户端重新解析。|
|步骤 3|**客户端**　核对邻居更新及第一次完整 GET。<br>**预期**　MAC 已更新，业务实际可用。|
|成功标准|ARP 公告后恢复访问|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-12"></a>

### HA-VIP-12　单 Drive 故障

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 双驱及以上 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证单驱故障不无故迁移入口|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|双驱及以上|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　准备 D2 已装卷对象，启动 E 连续查询。<br>**预期**　VIP 与 D2 读取正常。|
|步骤 2|**网络 / SAN**　按 DRV-04 只隔离原端至 D1 的路径。<br>**预期**　D1 故障成立且入口网络正常。|
|步骤 3|**管理端**　比较地址、Token 及 D2 下载结果。<br>**预期**　入口稳定，D2 摘要正确。|
|成功标准|VIP 保持稳定|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-13"></a>

### HA-VIP-13　全部 Drive 故障

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证无可用驱动时如实报告库状态|
|优先级 / 准入|P1 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　独占窗口确认所有候选路径和可恢复配置。<br>**预期**　管理网与机械手不受影响。|
|步骤 2|**网络 / SAN**　逐一隔离至全部驱动的测试路径，确认无可用候选。<br>**预期**　排除缓存读取与备用路径。|
|步骤 3|**客户端**　分别请求库列表、单库 readyz 和必须读带的 GET。<br>**预期**　管理与业务分开判，库不得虚报就绪，未读带不得成功。|
|步骤 4|**执行端与客户端**　恢复路径并复读。<br>**预期**　重新就绪且内容正确。|
|成功标准|分别记录 VIP、管理查询和单库就绪。无可服务驱动时不得报告该库可服务，实带请求不能虚报成功|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

<a id="ha-vip-14"></a>

### HA-VIP-14　旧 Holder 恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-001](../specs/functional-specification.md#f16-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|M7|
|注入判据|按[时点证据](../test-design.md#moments)逐轮确认命中，分别记录安全性、原任务恢复和无关资源对照。|
|测试目的|验证原持有者重返不会复活过期授权|
|优先级 / 准入|P0 · VIP 入口|
|适用环境|通用|
|数据流向|客户端 → VIP → 入口节点 → 业务执行端|
|角色与位置|客户端、原 Holder、新候选、三节点观察员|
|前置条件|【VIP-01 · 入口互斥与撤址确认】独立客户端持续探测 VIP 和固定节点。标记旧 Holder、接口、地址寿命及授权号。|
|测试数据|原授权 Token、接口、VIP、同版本基准对象|
|操作参考|[A](../operations/fault-injection.md#op-a)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　计划退出旧端并完成释放。<br>**预期**　已记录旧 Token。|
|步骤 2|**客户端**　确认另一节点已获新权且成功读回。<br>**预期**　旧端仍退出。|
|步骤 3|**原持有节点**　启动旧端，连续比对三机地址事件。<br>**预期**　旧授权不再出现，没有双地址。|
|成功标准|无双 VIP，无过期授权复用|
|异常判定|同时存在两个有效地址，未确认撤址即在他机发布，或旧 Token 再生效。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|恢复接口或进程，让旧端核空并提交释放。核对唯一地址、新授权及 VIP 业务。|
|取证要点|三机地址事件、Token、撤址回读、客户端 ARP/MAC 与请求时间|
|参考依据|[vip.rs](../../../src/daemon/vip.rs) · [vip.rs](../../../src/daemon/vip.rs)|

## 故障与恢复 · 设备预留

<a id="ha-pr-01"></a>

### HA-PR-01　正常 PR 接管

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G0 · R3 · 通用 · 半自动|
|必要验证层|T2 T4|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T4 取证|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|故障时点|连续观测|
|测试目的|核实正常接管时排他持有者真正改变|
|优先级 / 准入|P0 · 预留与隔离|
|适用环境|通用|
|数据流向|Raft 授权 → FDB Claim → 执行端 → 设备 PR|
|角色与位置|当前执行者、接任端、设备观察员|
|前置条件|【HA-02 · 设备排他预留】仅限独占测试 LUN，确认两个不同发起端及原 PR 全状态。由服务执行隔离。|
|测试数据|设备序列号、两端发起身份、键集合、持久前任及任务号|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　稳定期按 B 保存原 holder、键集合和发起端。<br>**预期**　能关联旧 Claim。|
|步骤 2|**目标应用节点**　计划退出原端，确认接任者来自不同发起端。<br>**预期**　记录新轮次与隔离操作。|
|步骤 3|**执行端与客户端**　稳定后比较 PR 回读与业务发令顺序。<br>**预期**　仅期望键持有排他权，核实后才开始业务。|
|成功标准|Reservation Holder 与新 Claim 一致。无有效许可或隔离证据不得执行新业务 I/O。|
|异常判定|未核实持有人就发令、越权替换非预期键或原执行者失权后仍发新命令。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|撤销试验条件，按原隔离尝试核验结果。未证实唯一预留则保持停用，不手工清键。|
|取证要点|PR 全状态前后差异、I_T nexus、generation、Claim、sense 与最后命令|
|参考依据|[reservation.rs](../../../src/scsi/reservation.rs)|

<a id="ha-pr-02"></a>

### HA-PR-02　旧 Owner 保留 PR

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R3 · 通用 · 半自动|
|必要验证层|T2 T4|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T4 取证|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|故障时点|连续观测|
|测试目的|验证仅能处理已确认归属的残留预留|
|优先级 / 准入|P0 · 预留与隔离|
|适用环境|通用|
|数据流向|Raft 授权 → FDB Claim → 执行端 → 设备 PR|
|角色与位置|当前执行者、接任端、设备观察员|
|前置条件|【HA-02 · 设备排他预留】仅限独占测试 LUN，确认两个不同发起端及原 PR 全状态。由服务执行隔离。|
|测试数据|设备序列号、两端发起身份、键集合、持久前任及任务号|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　记录当前有效键和持久前任。<br>**预期**　可关联设备与发起端。|
|步骤 2|**目标应用节点**　异常退出原应用观察是否仍有原预留。<br>**预期**　未残留则没有命中，禁止手工造键。|
|步骤 3|**三节点**　跟踪受管接任的核验与 PR 回读。<br>**预期**　不能证明归属时停止，匹配时新权唯一。|
|成功标准|只接受与持久前任相符的预留。确认新唯一持有者及旧端停发，未知键时停止。无有效许可或隔离证据不得执行新业务 I/O。|
|异常判定|未核实持有人就发令、越权替换非预期键或原执行者失权后仍发新命令。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|撤销试验条件，按原隔离尝试核验结果。未证实唯一预留则保持停用，不手工清键。|
|取证要点|PR 全状态前后差异、I_T nexus、generation、Claim、sense 与最后命令|
|参考依据|[reservation.rs](../../../src/scsi/reservation.rs)|

<a id="ha-pr-10"></a>

### HA-PR-10　旧 Owner 尝试继续写入

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R3 · 通用 · 半自动|
|必要验证层|T2 T4|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T4 取证|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|故障时点|连续观测|
|测试目的|验证旧任务回归后无法越权续写|
|优先级 / 准入|P0 · 预留与隔离|
|适用环境|通用|
|数据流向|Raft 授权 → FDB Claim → 执行端 → 设备 PR|
|角色与位置|当前执行者、接任端、设备观察员|
|前置条件|【HA-02 · 设备排他预留】仅限独占测试 LUN，确认两个不同发起端及原 PR 全状态。由服务执行隔离。|
|测试数据|设备序列号、两端发起身份、键集合、持久前任及任务号|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[F](../operations/fault-injection.md#op-f)、[C](../operations/fault-injection.md#op-c)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　选已获准的写任务，保留原操作号和旧轮次。<br>**预期**　能够分辨旧进程及新执行者。|
|步骤 2|**SAN 与节点**　完成受管接管再恢复旧路径与应用，禁止裸写。<br>**预期**　新端已确认持有排他权。|
|步骤 3|**执行端与客户端**　按时间核对原任务写命令和终态。<br>**预期**　旧端无失权后新写，已提交正文未被重复追加。|
|成功标准|旧执行者不再发新写命令，新端 PR 唯一。记录在途命令最终状态及基准摘要。无有效许可或隔离证据不得执行新业务 I/O。|
|异常判定|未核实持有人就发令、越权替换非预期键或原执行者失权后仍发新命令。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|撤销试验条件，按原隔离尝试核验结果。未证实唯一预留则保持停用，不手工清键。|
|取证要点|PR 全状态前后差异、I_T nexus、generation、Claim、sense 与最后命令|
|参考依据|[reservation.rs](../../../src/scsi/reservation.rs)|

<a id="ha-pr-18"></a>

### HA-PR-18　交还应答丢失

|字段|测试设计|
|---|---|
|需求 / 场景|[F02-004](../specs/functional-specification.md#f02-004) · 可靠性 · 异常|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G1 · R3 · 通用 · 人工|
|必要验证层|T2 T4|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T4 取证|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|故障时点|M6|
|注入判据|按[时点证据](../test-design.md#moments)逐轮确认命中，分别记录安全性、原任务恢复和无关资源对照。|
|测试目的|验证应答丢失后可以找回原交还结果|
|优先级 / 准入|P0 · 预留与隔离|
|适用环境|通用 · 条件专项，整库独占、稳定管理入口及故障恢复通道|
|数据流向|管理客户端 → FDB 交还记录 → 机械手及每台驱动器|
|角色与位置|整库维护负责人、各设备执行节点、外部测试方（如适用）|
|前置条件|整库独占、已排空，客户端可单独中断响应，具备按原 UUID 查询和重新取得的条件。|
|测试数据|同库 SN、namespace、RELEASE 与 RELOAD 两个 UUID、逐设备 PR 和原文件清单|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[H](../operations/fault-injection.md#op-h)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　空闲窗口按 H 生成并留存交还身份。<br>**预期**　所有参与节点可查询同库。|
|步骤 2|**客户端**　确认请求已受理后只中断客户端应答。<br>**预期**　未得到成功回执前外部方不得接手。|
|步骤 3|**管理端**　另一固定端查询原 UUID 与各设备记录。<br>**预期**　同一操作可追踪，未重复交还。|
|步骤 4|**执行端与客户端**　按 [FT-HOF-10](02-library-lifecycle.md#ft-hof-10) 恢复并复核库存。<br>**预期**　设备重新在线且基准对象可读。|
|成功标准|能查到同一操作及逐设备进度。确认 released 前不允许外部接手，无第二次交还或重复机械操作。|
|异常判定|未全部确认即交还或上线、破坏外部预留，或同一操作产生重复副作用。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|确认 released 后执行 [FT-HOF-10](02-library-lifecycle.md#ft-hof-10)，回执未知时不发新操作。|
|取证要点|受理凭据、客户端断开、回执与设备时间线|
|参考依据|[library-handoff.md](../../reference/library-handoff.md)|

## 故障与恢复 · 复合故障

<a id="ha-com-01"></a>

### HA-COM-01　所有角色集中节点断电

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证集中角色主机失效后分层恢复|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　核对 VIP、Leader、全部驱动及机械手均在同机。<br>**预期**　另外两机有独立设备路径。|
|步骤 2|**机房 / 库面板**　经带外停该主机，分别测固定地址和 VIP。<br>**预期**　剩余两票选主，各设备独立核权。|
|步骤 3|**执行端与客户端**　核对旧入口屏障并恢复主机。<br>**预期**　未确认释放前不发布新地址，恢复后基准可读。|
|成功标准|另外两票维持或重新选出有效 Leader。可达设备按各自授权接管，旧端失权后不得发新命令。未确认旧地址释放时 VIP 保持等待，恢复原端并确认释放后复测入口及原件摘要。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-02"></a>

### HA-COM-02　VIP 与 Leader 同节点断电

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R3 · 双驱及以上 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|操作限制|仅注入隔离模拟或虚拟节点，最少两台独立驱动器；网络隔离或停机须单独获得故障注入授权，按层保留两驱对照证据。|
|故障时点|连续观测|
|测试目的|验证入口和 Leader 同机失效时健康驱动保持服务|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　将各驱动实际角色与入口主机分开核对。<br>**预期**　驱动在剩余节点且正读。|
|步骤 2|**机房 / 库面板**　关闭入口与 Leader 所在主机，固定地址查控制面。<br>**预期**　多数侧选主，独立记录入口等待。|
|步骤 3|**执行端与客户端**　比较两驱许可、Round 和实收摘要。<br>**预期**　许可有效期间无无故迁移，旧地址未核空不得接管。|
|成功标准|另外两票维持或重新选出有效 Leader。可达设备按各自授权接管，旧端失权后不得发新命令。未确认旧地址释放时 VIP 保持等待，恢复原端并确认释放后复测入口及原件摘要。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-03"></a>

### HA-COM-03　Leader 与 D1 Owner 同节点断电
|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R3 · 双驱及以上 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证 Leader 和 D1 同时失效时 D2 隔离|
|优先级 / 准入|P0 · 组合故障|
|适用环境|双驱及以上|
|数据流向|隔离客户端 → 测试 VIP → 虚拟业务节点 → 模拟驱动器|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　确认 D2 不在主机上，启动基准读。<br>**预期**　D2 确实在途。|
|步骤 2|**故障注入端**　模拟 Leader 与 D1 共用节点断电。<br>**预期**　两票互通且仍可访问 D1。|
|步骤 3|**执行端与客户端**　分别核对新主、D1 和 D2 原读。<br>**预期**　D1 重新隔离，D2 不发生无关切换。|
|成功标准|Leader 与 D1 恢复，D2 无无关影响。分别记录 VIP、有效多数派、每台设备执行权和已确认对象复读结果。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|环境影响|节点断电模拟。仅隔离故障模型或授权虚拟节点，禁止关闭宿主机，提前核对多数派、恢复控制台和停止条件。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-04"></a>

### HA-COM-04　VIP 与 D1 Owner 同节点断电
|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R3 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证 VIP 与 D1 同机失效时控制面独立|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|隔离客户端 → 测试 VIP → 虚拟业务节点 → 模拟驱动器|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　确认 Leader 独立，记录任期和 D1 替代端。<br>**预期**　原端兼任 VIP 和 D1。|
|步骤 2|**故障注入端**　模拟 VIP 与 D1 共用节点断电，固定节点核对选举及设备接管。<br>**预期**　D1 可独立接管，VIP 仍受旧占用约束。|
|步骤 3|**执行端与客户端**　恢复原端并查入口和对象。<br>**预期**　只有安全释放后发布新地址，D1 数据一致。|
|成功标准|另外两票维持或重新选出有效 Leader。可达设备按各自授权接管，旧端失权后不得发新命令。未确认旧地址释放时 VIP 保持等待，恢复原端并确认释放后复测入口及原件摘要。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|环境影响|节点断电模拟。仅隔离故障模型或授权虚拟节点，禁止关闭宿主机，提前核对多数派、恢复控制台和停止条件。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-05"></a>

### HA-COM-05　双 Drive 同一非 Leader 节点断电

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 双驱及以上 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证同一从节点上的双驱分别接管|
|优先级 / 准入|P0 · 组合故障|
|适用环境|双驱及以上|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　核对两个驱动均由同一非 Leader 承担。<br>**预期**　各有合格备用路径。|
|步骤 2|**机房 / 库面板**　关闭该主机，分别查 D1、D2 的 Claim 和 PR。<br>**预期**　接管结果不能互相替代。|
|步骤 3|**执行端与客户端**　分别读取两个卷并检查 Leader。<br>**预期**　两个摘要正确，无无关选举。|
|成功标准|双 Drive 分别接管，Leader 正常。分别记录 VIP、有效多数派、每台设备执行权和已确认对象复读结果。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-12"></a>

### HA-COM-12　仅剩一个节点可访问全部设备

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证设备完全可达也不能绕过多数许可|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　保留拥有完整设备路径的应用节点。<br>**预期**　记录原授权与 FC 状态。|
|步骤 2|**目标应用节点**　依次停止其余两投票应用，保持 FDB 与设备可用。<br>**预期**　只余一票，许可过期可定位。|
|步骤 3|**执行端与客户端**　对齐最后业务命令和过期时间后恢复多数。<br>**预期**　无越权发令，恢复后重新取得有效许可。|
|成功标准|FC 正常也不能绕过多数派许可。分别记录 VIP、有效多数派、每台设备执行权和已确认对象复读结果。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-13"></a>

### HA-COM-13　少数派持有 VIP、Drive、Changer

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证少数派同时持有入口与设备时独立失权|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　确认目标同持 VIP、D1、机械手。<br>**预期**　保存旧授权与键。|
|步骤 2|**网络 / SAN**　仅隔离其 Raft 通信，保留 FC 并检查另两票。<br>**预期**　少数派不得续期，多数侧按设备核权。|
|步骤 3|**执行端与客户端**　比较两侧命令、地址再恢复网络。<br>**预期**　旧端过期后停止发令，未核空期间新 VIP 不发布。|
|成功标准|另外两票维持或重新选出有效 Leader。可达设备按各自授权接管，旧端失权后不得发新命令。未确认旧地址释放时 VIP 保持等待，恢复原端并确认释放后复测入口及原件摘要。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-14"></a>

### HA-COM-14　多数派无 FC 路径

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证多数派有控制权但无设备路径的行为|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　预确认少数派仍可见目标设备。<br>**预期**　有独立带外恢复方案。|
|步骤 2|**网络 / SAN**　隔离少数派控制链路，同时让多数派失去目标 FC 路径。<br>**预期**　两侧各缺一项执行条件。|
|步骤 3|**执行端与客户端**　查 Serving 和最后 CDB，先恢复多数侧 FC 再恢复通信。<br>**预期**　无一侧越权，接管有完整证据。|
|成功标准|不得错误授予 Serving。分别记录 VIP、有效多数派、每台设备执行权和已确认对象复读结果。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-16"></a>

### HA-COM-16　FDB 不可用且 Owner 故障

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003)、[F17-001](../specs/functional-specification.md#f17-001) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证 FDB 失联与应用退出叠加时不绕过目录|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**管理端**　确保 Leader 独立，记录在途业务与原身份。<br>**预期**　具备目录隔离回退条件。|
|步骤 2|**网络 / SAN**　隔离相关应用到 FDB，再停止设备 Owner。<br>**预期**　控制多数仍在，新端不能核实 Claim。|
|步骤 3|**执行端与客户端**　恢复目录后按原操作查结清与发布。<br>**预期**　无无证据写入或重复追加。|
|成功标准|新 Owner 不绕过 FDB 条件。分别记录 VIP、有效多数派、每台设备执行权和已确认对象复读结果。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-18"></a>

### HA-COM-18　连续两次节点故障

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R0 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证两轮不同节点失效后完整恢复|
|优先级 / 准入|P0 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|【VIP-01 / HA-02 / HA-03 · 组合验证】先通过对应单故障，绘制实际角色和故障域。保留独立客户端、带外通道及未受影响的基准对象。|
|测试数据|当前角色图、路径表、在途任务清单、基准对象及应保留版本|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**三节点**　首轮仅停一台应用，保存原执行身份。<br>**预期**　存活两票可完成接管。|
|步骤 2|**执行端与客户端**　恢复原节点并检查追平、原件、库存和任务。<br>**预期**　全部通过才允许继续。|
|步骤 3|**三节点与客户端**　第二轮停止另一台应用并重复核验。<br>**预期**　两个轮次均无重复执行或遗留占用。|
|成功标准|每轮均核对有效 Leader、VIP 唯一性、逐设备执行权、库存和全部应保留对象的摘要。原任务结清，无遗留异常占用，后续请求成功。首轮未恢复不得继续。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|逐项恢复网络及节点，先恢复法定多数与 FDB，再核实各设备、入口和原业务。|
|取证要点|每次故障的时间、各层授权、原任务、库存、实收数据及摘要|
|参考依据|[0005-drive-level-ha.md](../../adr/0005-drive-level-ha.md)|

<a id="ha-com-21"></a>

### HA-COM-21　切换后的连续业务验证

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R1 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|T3 取证|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|故障时点|连续观测|
|测试目的|验证接管后的连续对象生命周期|
|优先级 / 准入|P1 · 组合故障|
|适用环境|通用|
|数据流向|客户端 → VIP → 业务节点 → 物理设备，Raft 与 FDB 独立核验|
|角色与位置|客户端、三节点观察员、SAN 或机房管理员|
|前置条件|完成一次受控接管并恢复依赖，使用独立测试前缀，确认允许覆盖及删除。|
|测试数据|同一专用键的 V1 与 V2，等长不同内容，保存两版摘要和 ETag|
|操作参考|[A](../operations/fault-injection.md#op-a)、[B](../operations/fault-injection.md#op-b)、[C](../operations/fault-injection.md#op-c)、[E](../operations/fault-injection.md#op-e)、[F](../operations/fault-injection.md#op-f)。按下方步骤选择对应动作。|
|步骤 1|**客户端**　接管完成后以新键上传 V1 并下载。<br>**预期**　V1 长度摘要正确。|
|步骤 2|**客户端**　以 V1 条件覆盖 V2，复读后再用旧 ETag 请求覆盖。<br>**预期**　V2 正确，旧条件返回 412。|
|步骤 3|**客户端**　持 V2 条件删除测试键并跨节点复查。<br>**预期**　目标不可见，基准对象仍可读，原任务已结清。|
|成功标准|各版本长度及摘要正确，旧 ETag 不可覆盖 V2，删除后该键不可见，其他对象正常。无遗留挂起或过期执行。|
|异常判定|出现越权、双入口、已确认对象丢失或未结清副作用被清除。任一适用步骤已证实违反预期则 FAIL，未命中或证据不足记 BLOCKED。|
|环境恢复|核对仅测试键删除，检查服务及库存恢复。|
|取证要点|各请求状态、版本、摘要、任务终态和设备占用|
|参考依据|[s3.md](../../s3.md)|

## 故障与恢复 · 恢复度量

<a id="ha-slo-01"></a>

### HA-SLO-01　按故障域度量业务恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 围栏与接管|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G2 · R0 · 通用 · 半自动|
|必要验证层|T2|
|T2 取证|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|故障时点|连续观测|
|优先级 / 准入|P1 · 专项|
|适用环境|通用。|
|前置条件|独立客户端持续编号读写，计划冻结探测间隔、连续成功次数和目标。|
|角色与位置|恢复操作员、独立审计端与业务观察端|
|测试目的|验证按故障域度量业务恢复。|
|步骤 1|在无故障条件下建立基线，核对恢复通道和目标阶段的观测点。<br>**预期**　可按原身份追踪阶段，能区分注入前后事件。|
|步骤 2|分别复用 VIP、Raft、驱动、FDB 单故障轮次记录故障时刻。<br>**预期**　分开记录入口恢复和连续正确读写首时刻。|
|步骤 3|逐一回查故障前成功、在途及恢复后对象。<br>**预期**　报告各域 RTO、丢失确认集合与 RPO，已确认数据丢失即失败。|
|取证与收尾|按故障域归档探测序号、回执与恢复时间线，列出未结操作及责任人。|

## 连续故障

<a id="ha-cascade-01"></a>

### HA-CASCADE-01　第二次接管期间第一任恢复

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R2 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|乱序放行三代许可回调，核原绑定与发令轨迹|
|T3 取证|两次切换后核虚拟驱动只接受当前执行者|
|故障时点|M7|
|优先级 / 准入|P0 · 连续故障|
|测试目的|第二次接管期间第一任恢复，核对三代许可、命令时间线与最终占用。|
|前置条件|三节点保留多数派，两次顺序切换执行权。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存三代许可、命令时间线与最终占用的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|C 接任后放行 A 与 B 的旧响应，保持原卷保护。<br>**预期**　只有当前持有者可发新命令，旧代次不能清除 C 的原任务绑定。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留三代许可、命令时间线与最终占用。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|

<a id="ha-cascade-02"></a>

### HA-CASCADE-02　设备完成未确认再失去 FDB

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R3 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|交换目录和设备恢复顺序，核原 MOVE 数量|
|T3 取证|VTL 按前后库存、元素地址和原回执复核单次搬移|
|独立分支|先恢复设备响应 / 先恢复共享目录|
|故障时点|M4|
|优先级 / 准入|P0 · 连续故障|
|测试目的|设备完成未确认再失去 FDB，核对设备标识、原地址与目录修订。|
|前置条件|保留独立模拟执行记录，设备已完成移动。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存设备标识、原地址与目录修订的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|阻断回执再停止共享目录，恢复顺序分两轮互换。<br>**预期**　无法取得事实时隔离原资源，恢复后先核位置，不重复 MOVE。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留设备标识、原地址与目录修订。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|

<a id="ha-cascade-03"></a>

### HA-CASCADE-03　VIP 已切换而 PR 尚未取得

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003)、[F16-002](../specs/functional-specification.md#f16-002) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R3 · 通用 · 半自动|
|必要验证层|T2 T3 T4|
|T2 取证|错开 VIP 与 PR 模型，断言新端缺 PR 不发令|
|T3 取证|集群切入口，核虚拟设备占用及独立请求|
|T4 取证|实际 PR 拒绝和失权保护只能用真实多路径设备及许可轨迹确认|
|故障时点|M3|
|优先级 / 准入|P0 · 连续故障|
|测试目的|VIP 已切换而 PR 尚未取得，核对VIP、PR、Serving、逐 CDB 时间及对照请求。|
|前置条件|独立观察端检查入口与设备，原命令仍在途。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存VIP、PR、Serving、逐 CDB 时间及对照请求的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|保持新端无有效 PR，同时提交同驱请求与无冲突读。<br>**预期**　入口可用不授予设备权限，旧端失权后无新发令，隔离不扩大。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留VIP、PR、Serving、逐 CDB 时间及对照请求。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|
|现场前提|须有逐命令许可和 PR 时间线，只观测授权切换，不主动清 PR。|

<a id="ha-cascade-04"></a>

### HA-CASCADE-04　原发布暂停后目标空间告急

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R2 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|对照已证正文、容量和新请求准入，原成员保持|
|T3 取证|虚拟卷容量告警期间核对无改投及重复写|
|故障时点|M5|
|优先级 / 准入|P0 · 连续故障|
|测试目的|原发布暂停后目标空间告急，核对持久证据、容量台账与成员历史。|
|前置条件|正文已有证明，发布前出现空间预警。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存持久证据、容量台账与成员历史的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|触发容量重算再恢复发布，核实原成员与新请求。<br>**预期**　已证尝试不改投新卷，新增写独立检查收尾预算，原预约保留。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留持久证据、容量台账与成员历史。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|

<a id="ha-cascade-05"></a>

### HA-CASCADE-05　重连重试与旧结果乱序

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R2 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|乱序交付成功和旧失败，原终态不变|
|T3 取证|两节点查询相同结果，原命令无重复执行|
|故障时点|M7|
|优先级 / 准入|P0 · 连续故障|
|测试目的|重连重试与旧结果乱序，核对应答顺序、原始提交和命令计数。|
|前置条件|原任务经历切换，保留未送达结果。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存应答顺序、原始提交和命令计数的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|两客户端同时查原 ID，依次放行成功回执和迟到失败。<br>**预期**　历史终态不被过期失败覆盖，无第二份设备副作用，异参请求隔离。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留应答顺序、原始提交和命令计数。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|

<a id="ha-cascade-06"></a>

### HA-CASCADE-06　预约后节点失联叠加多数派丢失

|字段|测试设计|
|---|---|
|需求 / 场景|[F16-003](../specs/functional-specification.md#f16-003) · 可靠性 · 恢复|
|不变量 / 数据集|[INV-04](../specs/invariants.md#inv-04)、[INV-06](../specs/invariants.md#inv-06)、[INV-09](../specs/invariants.md#inv-09)、[INV-10](../specs/invariants.md#inv-10) · [DS-ENV-01](../specs/datasets.md#ds-env-01)|
|选测|G3 · R2 · 通用 · 半自动|
|必要验证层|T2 T3|
|T2 取证|预约后切断多数派，采集零新命令证据|
|T3 取证|恢复多数派后核首个新命令与旧端迟到结果|
|故障时点|M2|
|优先级 / 准入|P0 · 连续故障|
|测试目的|预约后节点失联叠加多数派丢失，核对多数派时间线、授权代次及首个新命令。|
|前置条件|已预约未发令，另有独立观察节点。按层选择隔离环境，固定原始真值、作用域及观察窗口。|
|步骤 1|建立上述初态，保存多数派时间线、授权代次及首个新命令的基线。<br>**预期**　原身份和对照范围可独立核实。|
|步骤 2|先暂停执行者再令多数派失效，恢复多数派后最后恢复旧端。<br>**预期**　无多数派期间不得发新令，恢复后按原预约重新核实执行权。|
|步骤 3|恢复依赖，检查旧代退出，提交无冲突对照请求。<br>**预期**　对照业务可推进，未结清资源保持隔离，无重复执行或旧代清占用。|
|取证与收尾|保留多数派时间线、授权代次及首个新命令。撤销本轮注入，按原身份核对终态。证据不足时保留未决范围，不强行清理。|
