# 真实带库版本测试执行计划模板

[设计库首页](../README.md) · [执行报告模板](../reports/test-execution-report-template.md) · [完整候选清单](#inventory)

复制本文件后填写。设计覆盖与实际部署分别核对。所有待核实行在计划冻结前必须有处置和证据，尤其是已交付但本轮未选的项目。

## 版本、环境和窗口

|字段|本轮填写|
|---|---|
|计划 ID、设计快照、范围变更记录| |
|目标版本、仓库提交、补丁、功能开关、发布说明| |
|服务端逐节点程序哈希、客户端与工具提交、帮助输出| |
|节点、VIP、各固定管理地址、S3 地址、FDB namespace、时间偏差| |
|带库与固件、机械手、控制端口、D1/D2、路径、PR、执行节点| |
|逻辑库、存储槽、地址图、独占或共享 I/E、控制器证据| |
|A/B/备用带条码、卷 UUID、原槽、容量、离线状态、原归属、P1/P2、桶| |
|终端、故障域、注入点、带外恢复通道、RTO、停止条件| |
|窗口、执行人、监护与恢复负责人、证据目录| |
|写入、移动、配置和故障许可范围；格式化逐卷确认记录| |
|性能原生速率及单位、流量路径、每节点可用额度、数据量、轮数、采样时钟| |

## 交付核对与范围冻结

将“源码可见”“目标包已交付”“现场允许执行”分别留证。候选行中的待核实指目标包，不撤销下列已有的源码证据。用目标构建的版本信息、功能开关和交付清单复核后填入，避免沿用上一版结果。

|已有能力核对入口|需在目标包中逐项复核|设计模块|
|---|---|---|
|[集群与管理命令](../../cli-reference.md)、[共享目录](../../foundationdb.md)|节点与路由、发现纳管、整库交还、逻辑资源、驱动角色、任务、策略、通知|FT-ONB/HOF/LIB/LOG/TASK/EVT，HA-PHY/RAFT/VIP/PR/DRV/COM/ONB/HOF|
|[建池和成员](../../fdb-pool-management.md)、[移动](../../fdb-tape-move.md)|建池选带、assign/unassign、offline/online、黑名单、validate、LTFS import、独占 MOVE 和检查点|FT-POOL/TAPE/FMT/ASG/MOVE/EXP/INB/LTFS，HA-CHG/FMT/ASG/EXP/INB|
|[共享 I/E](../../reference/shared-ie-gateway.md)|区分查询、机械批次、受控取放、入库认领。服务端实际配置与站锁证明需分开核实|FT-IE 与 HA-IE 分支|
|[文件客户端](../../file-client.md)、[对象接口](../../s3.md)、[管理通知](../../fdb-notifications.md)|原生读写、FUSE、桶和对象操作、事件回执、协议版本与许可|FT-FILE/FUSE/S3/EVT，HA-READ/WRITE/S3|
|[多副本](../../design/replication.md)、[回收](../../native-reclaim.md)、[性能](../../design/performance.md)|调度、读写聚合、多副本提交、双驱回收、单卷实际性能与观测能力|FT-IO/REP/REC、Q、PERF、HA-CHG/READ/WRITE|

交付填写 **已交付 / 部分交付 / 未交付 / 待核实**，给出发布单、契约、构建或开关证据。部分交付拆为独立分支，分别决定。拓扑填写单驱、多驱或不适用。条件填写已满足或具体缺口。范围填写纳入、暂缓或不适用。已交付且适用默认纳入，资源或授权不足时纳入并登记 BLOCKED，不静默剔除。暂缓须给出原因、责任人和重启条件。计划不是执行记录。

### 交付差异核对清单

本地适配参考 [主线 49cb9817](https://github.com/JayTsu-sh/tape-vault/commit/49cb9817824476d92415cf690ab707ac4c0a3596)，历史设计基线为 3245b5ec。下表指明需要核对的变更，不证明目标环境已部署。冻结时对照实际目标新增、回退及配置差异，旧功能仍须逐条核对下方完整清单。

|变更或能力|核对实际交付的证据|关联用例及分支|
|---|---|---|
|纳管与交还|检查默认 blocked 手动 PUT、首次自动续跑、整库交还与再取得入口，不混用重新纳管|FT-ONB-03、11、16～18，FT-HOF、HA-ONB、HA-HOF|
|#175、#176、#189|核对机械手识别、真实归槽证据和含带槽限制。历史补丁不可代替当前构建证明|FT-LIB-01、Q-01、FT-LOG-03～07|
|#192～197|核对稳定导入期间刷新、独立驱动调度、home 有效性、盘点冲突与几何范围|FT-LTFS-01、FT-LIB-02、FT-INB-10、HA-CHG、HA-INB|
|#198～208|核对出入库、独占来源、预约期限、固定归属和交接证明。分别查网关配置、授权、站锁、门周期和在位代次|FT-EXP、FT-INB、FT-MOVE、FT-IE、HA-EXP、HA-INB、HA-IE|
|#209～215|查正文读写、摘要、批处理、原预约范围及计时日志。离线分析不代替实带验收|FT-IO、FT-S3、HA-READ、HA-WRITE、PERF 全部|
|#216 协议分支|[ADR 0009](https://github.com/JayTsu-sh/tape-vault/blob/3245b5ec396f2ed429dda041dac8685c5a34cd9e/docs/adr/0009-managed-put-deferred-ltfs-index.md) 先核实现行同步路径，延迟索引要求另有实施和启用证据。交还完整索引屏障单独核实|FT-S3-02、FT-IO-04、FT-LTFS-02、FT-HOF-02/05、HA-WRITE-06/07/20、HA-HOF-02|
|#217 节点 S3 额度|[主线说明](https://github.com/JayTsu-sh/tape-vault/blob/49cb9817824476d92415cf690ab707ac4c0a3596/docs/s3.md)。核对默认 8、1～256、静态参数与配置文件互斥、约每秒重读、坏配置保留及转发占用|FT-S3-20～24、HA-S3-01、PERF-W-02、R-02/03|
|独立交付项|对照目标版本的 CLI、HTTP、原生文件、S3、FUSE、多副本、回收、任务、通知和管理操作清单。核对已交付负例、边界及故障恢复，不只查入口是否存在|逐项映射下方编号，无对应编号先填缺口表|

|交付项或变更|版本证据|现有编号 / 缺口|需新增的步骤与判据|处理人及复核结论|
|---|---|---|---|---|
| | | | | |

### 选择步骤

1. 新库将首次纳管分支安排在正常上线前，每个独立首次登记使用新候选。旧库核实原目录，禁止清库复现。
2. 正常环境先核实权限、库存和原始基准，再做功能、HA、性能。介质移动、故障、性能各自排空，格式化与回收须单独批准。每次先准备恢复步骤。
3. 每项关联一行或多行分支。共享 I/E 各分支独立核实，原位交还与索引同步分别记录。HA 阶段缺少注入点时记录阻塞，原子事务不能分割则记具体阶段不适用并说明替代验证。
4. 性能默认一轮预热、五轮正式测试。两条写入用例各写 6 × 2 GiB，预计共 24 GiB 正文，另预留索引和收尾。16 进程测试先核实实际落点至少有 16 个空闲额度，配置变更须获授权、记录原值并恢复。不得私自降并发或改总量。

### 昆腾单驱环境登记

绑定 EP、S3、SERVICE、CHANGER_BY_ID、LIB、NS、D、A、B、FREE、PA/PB、BA/BB、LLA/LLB。下列旧轮次信息仅供比对，须从面板和当前部署重取，不能直接照抄、授予格式化权限或据此给新版填通过。

|检查项|必须核实的内容|
|---|---|
|客户端入口|历史使用 VIP `10.131.4.150:7401` 与 `http://10.131.4.150:7402`。不把节点 IP 或其他业务 VIP 当作测试入口|
|目标设备|QUANTUM Scalar i3-i6，库 QUANTUMFQR2533001_LLA，FC 目标 500308c4431f5001。仅一台 IBM ULTRIUM-HH8，序列号 C4431F5000，角色 mrg。不同主机的路径不重复计数，排除同机其他 IBM 带库|
|地址与定位|25 个存储槽、5 个 I/E、1 台驱动。历史观测 storage_start=4096、ie_start=16、驱动地址 256；按实时地址表核对。严禁直接按 sg 编号操作|
|A 池|qha95，C00809L8，卷 ddd2cb09-c075-4077-9e84-76cf010a852f。此前装在驱动，来源地址 4096，home_slot 为空，不能据此自行指定归槽|
|B 池|qha95-quantum-scratch，C00808L8，卷 a5fc9ef2-206f-4509-9e19-7fe70f65e639。此前在槽 3。池名不代表允许删除|
|未分配带|C00807L8，此前在槽 2。只作库存和只读预检对照，未确认空白，禁止初始化、分配和覆写|
|日志与安全|从 VIP 发起请求，按实时库和驱动 owner 找日志，二者可能不同。记录采样时间、任务、执行节点、卷和操作 ID。核对库存新鲜度、面板、设备占用与原件；任一身份不明先阻塞相关用例|

1. **先查环境**。FT-LIB-01、03、04 → FT-TAPE-01 → FT-S3-01。管理入口返回旧库存或机械手不能接管时，禁止进入写带和换带环节。FT-LIB-02 只在空闲时执行，随后可查 FT-TASK-01。
2. **建立隔离数据**。仅对获批测试卷，先在当前装载卷完成 FT-FILE-01 和 FT-S3-02，核对回执和原件。需要两盘时先执行 Q-01 的来源核验，已有另一盘独立原件可复用，否则在确认允许换带后准备另一盘基准。禁止为了凑齐条件初始化卷。
3. **减少重复换带**。同一卷完成目录、覆盖、Range、条件请求等测试。B 在槽时连续做 FT-S3-03、04；运行 FT-IO-01 前重新核实 A 装载、B 在槽。Q-02、Q-03 分轮运行，不与其他写入混跑。
4. **最后做变更与清理**。只读预检先核实 C00807L8 所在槽属于目标逻辑库且实际可选，条件不足记 BLOCKED。新建空池的测试与带数据的两池分开。离线、黑名单会影响整个单卷池，仅在独占窗口执行。保留审阅所需原件和证据，不批量删除。

## 分支计划

|主编号 / 分支|交付证据|拓扑及前置|范围、原因、复核人|
|---|---|---|---|
|FT-MOVE-05 / FT-IE-01 映射|待核实| | |
|FT-MOVE-05 / FT-IE-02 预约|待核实| | |
|FT-MOVE-05 / FT-IE-03 冲突|待核实| | |
|FT-MOVE-05 / FT-IE-04 暂存与归槽|待核实| | |
|FT-MOVE-05 / FT-IE-05 受控取走|待核实| | |
|FT-MOVE-05 / FT-IE-06 受控放入|待核实| | |
|FT-MOVE-05 / FT-IE-07 等待|待核实| | |
|FT-MOVE-05 / FT-IE-08 恢复|待核实| | |
|FT-MOVE-05 / FT-IE-09 取消与过期|待核实| | |
|FT-MOVE-05 / FT-IE-10 幂等|待核实| | |
|共享 I/E 故障专项 / HA-IE-01 预约后失权|待核实| | |
|共享 I/E 故障专项 / HA-IE-02 MOVE 回执未知|待核实| | |
|共享 I/E 故障专项 / HA-IE-03 等槽换主|待核实| | |
|共享 I/E 故障专项 / HA-IE-04 门周期中断|待核实| | |
|共享 I/E 故障专项 / HA-IE-05 服务重启|待核实| | |
|共享 I/E 故障专项 / HA-IE-06 在位代次变化|待核实| | |

|参数化分支|需要分开登记的范围|
|---|---|
|FT-MOVE-04|入库与出库重放|
|HA-ONB-01～03|默认与自动续跑，各区分 onboarding 和 blocked|
|HA 第 08 阶段|解绑、装载、卸载、导入、回收、读写 S1～S6 各自适用阶段|
|协议版本|同步与延迟索引、设备交还与同步证明|
|拓扑与厂商|同号通用、昆腾专用路径、独立多驱分支|

<a id="inventory"></a>

## 完整候选清单

按设计编号预列。逐行补充交付依据、资源条件和范围。新增设计或版本特有能力须同步加入清单，不删除未选行。链接回原步骤。

### 功能 · 170 项

|用例|等级|最低拓扑|场景|交付状态与依据|环境条件|范围及理由|
|---|---|---|---|---|---|---|
|[FT-ONB-01](../physical-library-functional.md#ft-onb-01)|P0|通用|空清单启动与只读发现|待核实| | |
|[FT-ONB-02](../physical-library-functional.md#ft-onb-02)|P0|通用|装载卷或外部预留阻止首次纳管|待核实| | |
|[FT-ONB-03](../physical-library-functional.md#ft-onb-03)|P0|通用|首次整库纳管与上线门槛|待核实| | |
|[FT-ONB-04](../physical-library-functional.md#ft-onb-04)|P0|通用|重复纳管保持目录身份，变更选项被拒绝|待核实| | |
|[FT-ONB-05](../physical-library-functional.md#ft-onb-05)|P1|通用|发现结果保留部分节点的扫描错误|待核实| | |
|[FT-ONB-06](../physical-library-functional.md#ft-onb-06)|P0|通用|未纳管候选不能直接使用|待核实| | |
|[FT-ONB-07](../physical-library-functional.md#ft-onb-07)|P0|通用|保留槽内数据带完成首次纳管|待核实| | |
|[FT-ONB-08](../physical-library-functional.md#ft-onb-08)|P1|通用|跨节点重复提交相同纳管参数|待核实| | |
|[FT-ONB-09](../physical-library-functional.md#ft-onb-09)|P0|通用|首次上线后的资源初态|待核实| | |
|[FT-ONB-10](../physical-library-functional.md#ft-onb-10)|P0|通用|新库首次建池与业务闭环|待核实| | |
|[FT-ONB-11](../physical-library-functional.md#ft-onb-11)|P0|通用|默认纳管受阻后按原参数手动恢复|待核实| | |
|[FT-ONB-12](../physical-library-functional.md#ft-onb-12)|P0|双驱及以上|仅第二驱动存在外部注册时拒绝整库纳管|待核实| | |
|[FT-ONB-13](../physical-library-functional.md#ft-onb-13)|P0|双驱及以上|仅第二驱动装带时拒绝整库纳管|待核实| | |
|[FT-ONB-14](../physical-library-functional.md#ft-onb-14)|P0|双驱及以上|多驱动全量登记与路径去重|待核实| | |
|[FT-ONB-15](../physical-library-functional.md#ft-onb-15)|P1|通用|旧 Active 路由缺少纳管记录时停止接入|待核实| | |
|[FT-ONB-16](../physical-library-functional.md#ft-onb-16)|P0|通用|首次启用自动续跑后解除纳管阻塞|待核实| | |
|[FT-ONB-17](../physical-library-functional.md#ft-onb-17)|P1|通用|默认阻塞期间只读查询不触发恢复|待核实| | |
|[FT-ONB-18](../physical-library-functional.md#ft-onb-18)|P1|通用|默认阻塞期间拒绝改变原纳管选项|待核实| | |
|[FT-HOF-01](../physical-library-functional.md#ft-hof-01)|P0|通用|空驱整库交还|待核实| | |
|[FT-HOF-02](../physical-library-functional.md#ft-hof-02)|P0|通用|装载卷原位交还|待核实| | |
|[FT-HOF-03](../physical-library-functional.md#ft-hof-03)|P0|通用|写入进行中拒绝交还|待核实| | |
|[FT-HOF-04](../physical-library-functional.md#ft-hof-04)|P0|通用|读取进行中拒绝交还|待核实| | |
|[FT-HOF-05](../physical-library-functional.md#ft-hof-05)|P0|通用|交还回执与逐设备预留一致|待核实| | |
|[FT-HOF-06](../physical-library-functional.md#ft-hof-06)|P0|通用|交还后普通设备访问受限|待核实| | |
|[FT-HOF-07](../physical-library-functional.md#ft-hof-07)|P0|通用|交还后保留目录及历史|待核实| | |
|[FT-HOF-08](../physical-library-functional.md#ft-hof-08)|P1|通用|相同交还操作幂等重放|待核实| | |
|[FT-HOF-09](../physical-library-functional.md#ft-hof-09)|P1|通用|拒绝无效交还引用|待核实| | |
|[FT-HOF-10](../physical-library-functional.md#ft-hof-10)|P0|通用|按原交还 UUID 重新取得|待核实| | |
|[FT-HOF-11](../physical-library-functional.md#ft-hof-11)|P0|通用|重新取得后原版本实读|待核实| | |
|[FT-HOF-12](../physical-library-functional.md#ft-hof-12)|P0|通用|重新取得后追加并复读新旧数据|待核实| | |
|[FT-HOF-13](../physical-library-functional.md#ft-hof-13)|P0|通用|外部预留阻止重新取得|待核实| | |
|[FT-HOF-14](../physical-library-functional.md#ft-hof-14)|P0|通用|外部注销后按原加载恢复|待核实| | |
|[FT-HOF-15](../physical-library-functional.md#ft-hof-15)|P0|双驱及以上|一驱装带一驱空闲时整库交还|待核实| | |
|[FT-HOF-16](../physical-library-functional.md#ft-hof-16)|P0|双驱及以上|双驱均装载时整库交还|待核实| | |
|[FT-HOF-17](../physical-library-functional.md#ft-hof-17)|P0|双驱及以上|仅一驱忙碌时拒绝部分交还|待核实| | |
|[FT-HOF-18](../physical-library-functional.md#ft-hof-18)|P1|通用|连续三轮交还与取得|待核实| | |
|[FT-LIB-01](../physical-library-functional.md#ft-lib-01)|P0|通用|库清单与设备身份|待核实| | |
|[FT-LIB-02](../physical-library-functional.md#ft-lib-02)|P0|通用|库存重扫与任务回查|待核实| | |
|[FT-LIB-03](../physical-library-functional.md#ft-lib-03)|P1|通用|物理设备与策略查询|待核实| | |
|[FT-LIB-04](../physical-library-functional.md#ft-lib-04)|P1|通用|错误库标识隔离|待核实| | |
|[FT-LIB-05](../physical-library-functional.md#ft-lib-05)|P1|通用|修改驱动角色并恢复|待核实| | |
|[FT-LOG-01](../physical-library-functional.md#ft-log-01)|P1|通用|逻辑库资源可见性|待核实| | |
|[FT-LOG-02](../physical-library-functional.md#ft-log-02)|P0|通用|拒绝重复划分独占资源|待核实| | |
|[FT-LOG-03](../physical-library-functional.md#ft-log-03)|P0|通用|划入含未分池数据带的存储槽|待核实| | |
|[FT-LOG-04](../physical-library-functional.md#ft-log-04)|P0|通用|拒绝划入介质身份不明或存在活动引用的槽位|待核实| | |
|[FT-LOG-05](../physical-library-functional.md#ft-log-05)|P1|通用|修改及删除空逻辑库后释放资源|待核实| | |
|[FT-LOG-06](../physical-library-functional.md#ft-log-06)|P0|通用|修改资源清单释放含带槽并重新分配|待核实| | |
|[FT-LOG-07](../physical-library-functional.md#ft-log-07)|P0|通用|含带槽存在引用或库存无效时拒绝释放|待核实| | |
|[FT-POOL-01](../physical-library-functional.md#ft-pool-01)|P0|通用|新建普通池并发现桶|待核实| | |
|[FT-POOL-02](../physical-library-functional.md#ft-pool-02)|P1|通用|修改空池名称|待核实| | |
|[FT-POOL-03](../physical-library-functional.md#ft-pool-03)|P1|通用|修改挂载上限|待核实| | |
|[FT-POOL-04](../physical-library-functional.md#ft-pool-04)|P0|通用|有成员池禁止删除|待核实| | |
|[FT-POOL-05](../physical-library-functional.md#ft-pool-05)|P1|通用|删除独立空池|待核实| | |
|[FT-POOL-06](../physical-library-functional.md#ft-pool-06)|P0|通用|建池前混合条码预检|待核实| | |
|[FT-POOL-07](../physical-library-functional.md#ft-pool-07)|P1|通用|文件数上限阻止追加但允许读取|待核实| | |
|[FT-TAPE-01](../physical-library-functional.md#ft-tape-01)|P0|通用|介质归属查询与过滤|待核实| | |
|[FT-TAPE-02](../physical-library-functional.md#ft-tape-02)|P0|通用|初始化确认门槛|待核实| | |
|[FT-TAPE-03](../physical-library-functional.md#ft-tape-03)|P0|通用|专用空白带分配与初始化|待核实| | |
|[FT-TAPE-04](../physical-library-functional.md#ft-tape-04)|P0|通用|已分池磁带离线、恢复在线与原版本复读|待核实| | |
|[FT-TAPE-05](../physical-library-functional.md#ft-tape-05)|P1|通用|磁带黑名单策略往返|待核实| | |
|[FT-TAPE-06](../physical-library-functional.md#ft-tape-06)|P0|通用|校验卷标及索引链|待核实| | |
|[FT-TAPE-07](../physical-library-functional.md#ft-tape-07)|P0|通用|拒绝解绑仍有文件引用的卷|待核实| | |
|[FT-TAPE-08](../physical-library-functional.md#ft-tape-08)|P1|通用|解除空卷归属|待核实| | |
|[FT-FMT-02](../physical-library-functional.md#ft-fmt-02)|P0|通用|初始化后的卷身份|待核实| | |
|[FT-FMT-03](../physical-library-functional.md#ft-fmt-03)|P0|通用|初始化后的首次读写|待核实| | |
|[FT-FMT-05](../physical-library-functional.md#ft-fmt-05)|P0|通用|已有数据默认保护|待核实| | |
|[FT-FMT-06](../physical-library-functional.md#ft-fmt-06)|P0|通用|写保护介质|待核实| | |
|[FT-FMT-07](../physical-library-functional.md#ft-fmt-07)|P0|通用|已分池介质保护|待核实| | |
|[FT-FMT-08](../physical-library-functional.md#ft-fmt-08)|P0|通用|原请求幂等|待核实| | |
|[FT-FMT-09](../physical-library-functional.md#ft-fmt-09)|P0|通用|并发初始化互斥|待核实| | |
|[FT-FMT-10](../physical-library-functional.md#ft-fmt-10)|P0|通用|初始化客户端退出|待核实| | |
|[FT-FMT-11](../physical-library-functional.md#ft-fmt-11)|P0|通用|初始化失败恢复|待核实| | |
|[FT-FMT-12](../physical-library-functional.md#ft-fmt-12)|P1|通用|显式重新格式化|待核实| | |
|[FT-FMT-13](../physical-library-functional.md#ft-fmt-13)|P0|通用|未知格式与读取错误|待核实| | |
|[FT-FMT-14](../physical-library-functional.md#ft-fmt-14)|P1|通用|追加模式格式化许可|待核实| | |
|[FT-ASG-01](../physical-library-functional.md#ft-asg-01)|P0|通用|新池选单卷|待核实| | |
|[FT-ASG-02](../physical-library-functional.md#ft-asg-02)|P0|通用|新池选多卷|待核实| | |
|[FT-ASG-04](../physical-library-functional.md#ft-asg-04)|P0|通用|已有池批量分配|待核实| | |
|[FT-ASG-05](../physical-library-functional.md#ft-asg-05)|P0|通用|重复分配同一卷|待核实| | |
|[FT-ASG-06](../physical-library-functional.md#ft-asg-06)|P0|通用|跨池冲突|待核实| | |
|[FT-ASG-07](../physical-library-functional.md#ft-asg-07)|P0|通用|跨池并发认领|待核实| | |
|[FT-ASG-08](../physical-library-functional.md#ft-asg-08)|P0|通用|批量部分失败|待核实| | |
|[FT-ASG-09](../physical-library-functional.md#ft-asg-09)|P0|通用|成员与容量统计|待核实| | |
|[FT-ASG-10](../physical-library-functional.md#ft-asg-10)|P0|通用|新成员业务可用|待核实| | |
|[FT-ASG-13](../physical-library-functional.md#ft-asg-13)|P1|通用|解绑后重新分配|待核实| | |
|[FT-ASG-14](../physical-library-functional.md#ft-asg-14)|P0|通用|跨逻辑库隔离|待核实| | |
|[FT-ASG-15](../physical-library-functional.md#ft-asg-15)|P1|通用|入池时客户端退出|待核实| | |
|[FT-EXP-01](../physical-library-functional.md#ft-exp-01)|P0|通用|未分池卷出库|待核实| | |
|[FT-EXP-05](../physical-library-functional.md#ft-exp-05)|P0|通用|写入在途保护|待核实| | |
|[FT-EXP-06](../physical-library-functional.md#ft-exp-06)|P0|通用|读取在途保护|待核实| | |
|[FT-EXP-07](../physical-library-functional.md#ft-exp-07)|P1|通用|批量出库|待核实| | |
|[FT-EXP-08](../physical-library-functional.md#ft-exp-08)|P0|通用|目标槽不足|待核实| | |
|[FT-EXP-10](../physical-library-functional.md#ft-exp-10)|P0|通用|出库后的目录与归属|待核实| | |
|[FT-EXP-11](../physical-library-functional.md#ft-exp-11)|P0|通用|出库期间访问|待核实| | |
|[FT-EXP-12](../physical-library-functional.md#ft-exp-12)|P0|通用|人工取走后盘点|待核实| | |
|[FT-EXP-13](../physical-library-functional.md#ft-exp-13)|P1|通用|客户端中断|待核实| | |
|[FT-INB-01](../physical-library-functional.md#ft-inb-01)|P0|通用|新空白卷入库|待核实| | |
|[FT-INB-02](../physical-library-functional.md#ft-inb-02)|P0|通用|原卷取走后重新放入|待核实| | |
|[FT-INB-03](../physical-library-functional.md#ft-inb-03)|P0|通用|重新上线与复读|待核实| | |
|[FT-INB-04](../physical-library-functional.md#ft-inb-04)|P0|通用|外部 LTFS 卷|待核实| | |
|[FT-INB-05](../physical-library-functional.md#ft-inb-05)|P1|通用|多盘入库|待核实| | |
|[FT-INB-06](../physical-library-functional.md#ft-inb-06)|P0|通用|存储槽不足|待核实| | |
|[FT-INB-07](../physical-library-functional.md#ft-inb-07)|P0|通用|重复条码|待核实| | |
|[FT-INB-08](../physical-library-functional.md#ft-inb-08)|P1|通用|条码不可读|待核实| | |
|[FT-INB-09](../physical-library-functional.md#ft-inb-09)|P0|通用|同条码异卷|待核实| | |
|[FT-INB-10](../physical-library-functional.md#ft-inb-10)|P0|通用|原 home 已占用|待核实| | |
|[FT-INB-12](../physical-library-functional.md#ft-inb-12)|P1|通用|接收期间客户端退出|待核实| | |
|[FT-INB-13](../physical-library-functional.md#ft-inb-13)|P0|通用|入库后的资源隔离|待核实| | |
|[FT-INB-14](../physical-library-functional.md#ft-inb-14)|P0|通用|回库后追加|待核实| | |
|[FT-S3-20](../physical-library-functional.md#ft-s3-20)|P0|通用|默认额度和占满保护|待核实| | |
|[FT-S3-21](../physical-library-functional.md#ft-s3-21)|P0|通用|启动参数边界与互斥|待核实| | |
|[FT-S3-22](../physical-library-functional.md#ft-s3-22)|P0|通用|热调低与调高|待核实| | |
|[FT-S3-23](../physical-library-functional.md#ft-s3-23)|P0|通用|错误配置与重读恢复|待核实| | |
|[FT-S3-24](../physical-library-functional.md#ft-s3-24)|P0|通用|分节点及转发额度隔离|待核实| | |
|[FT-MOVE-01](../physical-library-functional.md#ft-move-01)|P0|通用|在线已分池卷出库保护|待核实| | |
|[FT-MOVE-02](../physical-library-functional.md#ft-move-02)|P0|通用|离线卷移至独占 I/E 再归位|待核实| | |
|[FT-MOVE-03](../physical-library-functional.md#ft-move-03)|P0|通用|已装载卷的出库顺序|待核实| | |
|[FT-MOVE-04](../physical-library-functional.md#ft-move-04)|P1|通用|按原请求重试已完成的搬带，验证不重复移动|待核实| | |
|[FT-MOVE-05](../physical-library-functional.md#ft-move-05)|P1|通用|共享 I/E 网关的库存查询|待核实| | |
|[FT-LTFS-01](../physical-library-functional.md#ft-ltfs-01)|P0|通用|既有 LTFS 卷导入|待核实| | |
|[FT-LTFS-02](../physical-library-functional.md#ft-ltfs-02)|P1|通用|同卷追加后受管归槽、再召回与读回校验|待核实| | |
|[FT-FILE-01](../physical-library-functional.md#ft-file-01)|P0|通用|原生准备与首次上传|待核实| | |
|[FT-FILE-02](../physical-library-functional.md#ft-file-02)|P0|通用|拒绝重复创建与过期版本覆盖|待核实| | |
|[FT-FILE-03](../physical-library-functional.md#ft-file-03)|P0|通用|覆盖后查询原始回执|待核实| | |
|[FT-FILE-04](../physical-library-functional.md#ft-file-04)|P1|通用|目录、属性与子项枚举|待核实| | |
|[FT-FILE-05](../physical-library-functional.md#ft-file-05)|P0|通用|原生文件、S3 与 FUSE 跨入口版本一致性|待核实| | |
|[FT-FILE-06](../physical-library-functional.md#ft-file-06)|P0|通用|原生改名与版本约束|待核实| | |
|[FT-FILE-07](../physical-library-functional.md#ft-file-07)|P1|通用|空文件发布和读回|待核实| | |
|[FT-S3-01](../physical-library-functional.md#ft-s3-01)|P0|通用|桶映射及区域查询|待核实| | |
|[FT-S3-02](../physical-library-functional.md#ft-s3-02)|P0|通用|1 GiB 定长 PUT 与完整 GET 校验|待核实| | |
|[FT-S3-03](../physical-library-functional.md#ft-s3-03)|P0|通用|HEAD 元数据查询不装带|待核实| | |
|[FT-S3-04](../physical-library-functional.md#ft-s3-04)|P0|通用|已发布对象的真实冷读|待核实| | |
|[FT-S3-05](../physical-library-functional.md#ft-s3-05)|P1|通用|公共前缀与目录分隔符|待核实| | |
|[FT-S3-06](../physical-library-functional.md#ft-s3-06)|P0|通用|V2 分页的完整性|待核实| | |
|[FT-S3-07](../physical-library-functional.md#ft-s3-07)|P1|通用|V1 列表兼容与起点|待核实| | |
|[FT-S3-08](../physical-library-functional.md#ft-s3-08)|P0|通用|覆盖与过期 ETag 写保护|待核实| | |
|[FT-S3-09](../physical-library-functional.md#ft-s3-09)|P1|通用|条件 GET 与 HEAD|待核实| | |
|[FT-S3-10](../physical-library-functional.md#ft-s3-10)|P0|通用|跨 2 MiB 边界的切片|待核实| | |
|[FT-S3-11](../physical-library-functional.md#ft-s3-11)|P0|通用|单次 Range GET 的 256 MiB 边界|待核实| | |
|[FT-S3-12](../physical-library-functional.md#ft-s3-12)|P1|通用|后缀、开放区间与非法范围|待核实| | |
|[FT-S3-13](../physical-library-functional.md#ft-s3-13)|P0|通用|上传摘要校验与错误拒绝|待核实| | |
|[FT-S3-14](../physical-library-functional.md#ft-s3-14)|P1|通用|元数据持久化与替换|待核实| | |
|[FT-S3-15](../physical-library-functional.md#ft-s3-15)|P1|通用|中文、空格和加号的路径语义|待核实| | |
|[FT-S3-16](../physical-library-functional.md#ft-s3-16)|P0|通用|非法键与文件目录冲突|待核实| | |
|[FT-S3-17](../physical-library-functional.md#ft-s3-17)|P0|通用|同桶改名及 token 约束|待核实| | |
|[FT-S3-18](../physical-library-functional.md#ft-s3-18)|P0|通用|条件删除及重复删除|待核实| | |
|[FT-S3-19](../physical-library-functional.md#ft-s3-19)|P1|通用|时间条件与标签优先级|待核实| | |
|[FT-FUSE-01](../physical-library-functional.md#ft-fuse-01)|P1|通用|默认只读挂载|待核实| | |
|[FT-FUSE-02](../physical-library-functional.md#ft-fuse-02)|P0|通用|创建、偏移写、追加与截断|待核实| | |
|[FT-FUSE-03](../physical-library-functional.md#ft-fuse-03)|P1|通用|链接与扩展属性|待核实| | |
|[FT-FUSE-04](../physical-library-functional.md#ft-fuse-04)|P0|通用|打开句柄跨改名|待核实| | |
|[FT-FUSE-05](../physical-library-functional.md#ft-fuse-05)|P1|通用|目录创建与非空删除保护|待核实| | |
|[FT-IO-01](../physical-library-functional.md#ft-io-01)|P0|仅单驱|单驱冷读等待原写批结清后换带|待核实| | |
|[FT-IO-02](../physical-library-functional.md#ft-io-02)|P0|双驱及以上|同池双驱并行写|待核实| | |
|[FT-IO-03](../physical-library-functional.md#ft-io-03)|P0|双驱及以上|同池双驱并行读|待核实| | |
|[FT-IO-04](../physical-library-functional.md#ft-io-04)|P1|仅单驱|单驱写入结束后空闲驻留与同卷连续追加|待核实| | |
|[FT-TASK-01](../physical-library-functional.md#ft-task-01)|P1|通用|按完整任务 ID 核对列表、详情与终态|待核实| | |
|[FT-TASK-02](../physical-library-functional.md#ft-task-02)|P0|双驱及以上|取消尚未开始迁移的双驱回收任务|待核实| | |
|[FT-REP-01](../physical-library-functional.md#ft-rep-01)|P0|通用|从已有卷创建多副本池|待核实| | |
|[FT-REP-02](../physical-library-functional.md#ft-rep-02)|P0|通用|归档新文件与逐成员独立读取|待核实| | |
|[FT-REP-03](../physical-library-functional.md#ft-rep-03)|P1|通用|历史同名异内容的选择|待核实| | |
|[FT-REP-04](../physical-library-functional.md#ft-rep-04)|P1|通用|多副本桶和原生视图一致|待核实| | |
|[FT-EVT-01](../physical-library-functional.md#ft-evt-01)|P0|通用|真实管理事件与类型过滤|待核实| | |
|[FT-EVT-02](../physical-library-functional.md#ft-evt-02)|P0|通用|未确认批次重读与整批确认|待核实| | |
|[FT-EVT-03](../physical-library-functional.md#ft-evt-03)|P1|通用|同名消费者重建隔离|待核实| | |
|[FT-REC-01](../physical-library-functional.md#ft-rec-01)|P0|双驱及以上|迁移有效文件后初始化并保留池归属|待核实| | |
|[FT-REC-02](../physical-library-functional.md#ft-rec-02)|P1|双驱及以上|回收后自动解除归属|待核实| | |
|[Q-01](../physical-library-functional.md#q-01)|P0|仅单驱|核实装载来源后显式归槽，再召回同一卷|待核实| | |
|[Q-02](../physical-library-functional.md#q-02)|P0|仅单驱|同一卷的并发写入与独立回执|待核实| | |
|[Q-03](../physical-library-functional.md#q-03)|P0|仅单驱|两池两卷同时读与单驱排队|待核实| | |

### HA · 128 项

|用例|等级|最低拓扑|场景|交付状态与依据|环境条件|范围及理由|
|---|---|---|---|---|---|---|
|[HA-PHY-01](../physical-library-ha.md#ha-phy-01)|P0|通用|机房与业务隔离|待核实| | |
|[HA-PHY-02](../physical-library-ha.md#ha-phy-02)|P0|通用|逐路径对应实物|待核实| | |
|[HA-PHY-03](../physical-library-ha.md#ha-phy-03)|P0|通用|库存与介质清单|待核实| | |
|[HA-PHY-04](../physical-library-ha.md#ha-phy-04)|P0|通用|逐设备执行权|待核实| | |
|[HA-PHY-05](../physical-library-ha.md#ha-phy-05)|P0|通用|实带基准读|待核实| | |
|[HA-PHY-06](../physical-library-ha.md#ha-phy-06)|P0|通用|受管写入与冷读|待核实| | |
|[HA-PHY-07](../physical-library-ha.md#ha-phy-07)|P0|双驱及以上|双驱并行与故障域|待核实| | |
|[HA-READ-13](../physical-library-ha.md#ha-read-13)|P0|通用|跨 2 MiB 摘要块的单区间读取|待核实| | |
|[HA-READ-14](../physical-library-ha.md#ha-read-14)|P0|通用|单次 Range GET 的 256 MiB 边界|待核实| | |
|[HA-WRITE-19](../physical-library-ha.md#ha-write-19)|P0|通用|覆盖后查询首次上传回执|待核实| | |
|[HA-VIP-01](../physical-library-ha.md#ha-vip-01)|P1|通用|正常 VIP 接管|待核实| | |
|[HA-VIP-02](../physical-library-ha.md#ha-vip-02)|P1|通用|VIP 正常迁移|待核实| | |
|[HA-RAFT-01](../physical-library-ha.md#ha-raft-01)|P0|通用|Leader 正常退出|待核实| | |
|[HA-RAFT-05](../physical-library-ha.md#ha-raft-05)|P1|通用|单 Follower 故障|待核实| | |
|[HA-DRV-01](../physical-library-ha.md#ha-drv-01)|P1|双驱及以上|空闲驱动执行节点正常退出|待核实| | |
|[HA-PR-01](../physical-library-ha.md#ha-pr-01)|P0|通用|正常 PR 接管|待核实| | |
|[HA-READ-03](../physical-library-ha.md#ha-read-03)|P1|通用|已装载磁带 Owner 切换|待核实| | |
|[HA-READ-07](../physical-library-ha.md#ha-read-07)|P0|通用|同版本续读|待核实| | |
|[HA-VIP-03](../physical-library-ha.md#ha-vip-03)|P0|通用|Holder 进程崩溃|待核实| | |
|[HA-VIP-05](../physical-library-ha.md#ha-vip-05)|P1|通用|VIP 网卡断开|待核实| | |
|[HA-VIP-06](../physical-library-ha.md#ha-vip-06)|P1|通用|VIP 网卡恢复|待核实| | |
|[HA-VIP-07](../physical-library-ha.md#ha-vip-07)|P0|通用|VIP 进程暂停|待核实| | |
|[HA-VIP-08](../physical-library-ha.md#ha-vip-08)|P0|通用|暂停进程恢复|待核实| | |
|[HA-VIP-11](../physical-library-ha.md#ha-vip-11)|P1|通用|ARP 缓存未刷新|待核实| | |
|[HA-VIP-12](../physical-library-ha.md#ha-vip-12)|P1|双驱及以上|单 Drive 故障|待核实| | |
|[HA-VIP-14](../physical-library-ha.md#ha-vip-14)|P0|通用|旧 Holder 恢复|待核实| | |
|[HA-RAFT-02](../physical-library-ha.md#ha-raft-02)|P0|通用|Leader 进程崩溃|待核实| | |
|[HA-RAFT-04](../physical-library-ha.md#ha-raft-04)|P0|通用|Leader 网络隔离|待核实| | |
|[HA-RAFT-08](../physical-library-ha.md#ha-raft-08)|P0|通用|旧 Leader 恢复|待核实| | |
|[HA-RAFT-13](../physical-library-ha.md#ha-raft-13)|P1|通用|连续 Leader 切换|待核实| | |
|[HA-RAFT-14](../physical-library-ha.md#ha-raft-14)|P1|通用|区分再均衡与误迁移|待核实| | |
|[HA-DRV-02](../physical-library-ha.md#ha-drv-02)|P0|双驱及以上|空闲驱动执行进程崩溃|待核实| | |
|[HA-DRV-04](../physical-library-ha.md#ha-drv-04)|P1|双驱及以上|单 Drive FC 路径断开|待核实| | |
|[HA-DRV-05](../physical-library-ha.md#ha-drv-05)|P1|双驱及以上|整张 HBA 故障|待核实| | |
|[HA-DRV-06](../physical-library-ha.md#ha-drv-06)|P0|双驱及以上|Owner 管理网络隔离|待核实| | |
|[HA-DRV-07](../physical-library-ha.md#ha-drv-07)|P0|双驱及以上|旧 Owner 恢复|待核实| | |
|[HA-DRV-08](../physical-library-ha.md#ha-drv-08)|P1|双驱及以上|同节点双 Drive|待核实| | |
|[HA-DRV-09](../physical-library-ha.md#ha-drv-09)|P1|双驱及以上|不同节点双 Drive|待核实| | |
|[HA-DRV-10](../physical-library-ha.md#ha-drv-10)|P1|双驱及以上|无可用候选节点|待核实| | |
|[HA-PR-02](../physical-library-ha.md#ha-pr-02)|P0|通用|旧 Owner 保留 PR|待核实| | |
|[HA-PR-10](../physical-library-ha.md#ha-pr-10)|P0|通用|旧 Owner 尝试继续写入|待核实| | |
|[HA-READ-01](../physical-library-ha.md#ha-read-01)|P0|通用|读取中 Owner 崩溃|待核实| | |
|[HA-READ-02](../physical-library-ha.md#ha-read-02)|P0|通用|读取中 FC 断开|待核实| | |
|[HA-READ-05](../physical-library-ha.md#ha-read-05)|P1|双驱及以上|Drive 1 读取故障|待核实| | |
|[HA-READ-06](../physical-library-ha.md#ha-read-06)|P0|通用|读取中许可过期|待核实| | |
|[HA-WRITE-01](../physical-library-ha.md#ha-write-01)|P0|通用|接收请求时崩溃|待核实| | |
|[HA-WRITE-09](../physical-library-ha.md#ha-write-09)|P0|通用|Owner 网络隔离但 FC 正常|待核实| | |
|[HA-WRITE-10](../physical-library-ha.md#ha-write-10)|P0|双驱及以上|Drive 1 写入中断|待核实| | |
|[HA-WRITE-11](../physical-library-ha.md#ha-write-11)|P0|通用|接管后恢复写入|待核实| | |
|[HA-WRITE-14](../physical-library-ha.md#ha-write-14)|P0|通用|Owner 切换期间 FDB 不可用|待核实| | |
|[HA-CHG-01](../physical-library-ha.md#ha-chg-01)|P1|通用|空闲 Changer Owner 故障|待核实| | |
|[HA-CHG-07](../physical-library-ha.md#ha-chg-07)|P1|通用|Changer 故障期间新召回|待核实| | |
|[HA-READ-09](../physical-library-ha.md#ha-read-09)|P0|通用|续读前换版|待核实| | |
|[HA-WRITE-16](../physical-library-ha.md#ha-write-16)|P0|通用|写入期间仅 FDB 中断|待核实| | |
|[HA-READ-08](../physical-library-ha.md#ha-read-08)|P1|通用|同一物理库内的双副本读回|待核实| | |
|[HA-WRITE-13](../physical-library-ha.md#ha-write-13)|P0|通用|多副本发布门槛|待核实| | |
|[HA-READ-10](../physical-library-ha.md#ha-read-10)|P0|通用|冷读按 FDB 布局定位并校验正文|待核实| | |
|[HA-CHG-12](../physical-library-ha.md#ha-chg-12)|P1|双驱及以上|双驱均忙时第三卷冷读等待写批结清|待核实| | |
|[HA-READ-15](../physical-library-ha.md#ha-read-15)|P1|通用|下载客户端主动断开|待核实| | |
|[HA-READ-16](../physical-library-ha.md#ha-read-16)|P0|通用|读取中同名对象换版|待核实| | |
|[HA-WRITE-17](../physical-library-ha.md#ha-write-17)|P0|通用|覆盖发布前写执行者失效|待核实| | |
|[HA-WRITE-20](../physical-library-ha.md#ha-write-20)|P0|通用|并发上传期间写执行者切换|待核实| | |
|[HA-COM-21](../physical-library-ha.md#ha-com-21)|P1|通用|切换后的连续业务验证|待核实| | |
|[HA-VIP-04](../physical-library-ha.md#ha-vip-04)|P0|通用|旧端失联期间的 VIP 互斥|待核实| | |
|[HA-VIP-13](../physical-library-ha.md#ha-vip-13)|P1|通用|全部 Drive 故障|待核实| | |
|[HA-RAFT-03](../physical-library-ha.md#ha-raft-03)|P0|通用|Leader 主机断电|待核实| | |
|[HA-RAFT-06](../physical-library-ha.md#ha-raft-06)|P0|通用|多数派丢失|待核实| | |
|[HA-RAFT-07](../physical-library-ha.md#ha-raft-07)|P0|通用|多数派恢复|待核实| | |
|[HA-DRV-03](../physical-library-ha.md#ha-drv-03)|P0|双驱及以上|Owner 主机断电|待核实| | |
|[HA-WRITE-08](../physical-library-ha.md#ha-write-08)|P0|通用|客户端确认成功后断电|待核实| | |
|[HA-COM-01](../physical-library-ha.md#ha-com-01)|P0|通用|所有角色集中节点断电|待核实| | |
|[HA-COM-02](../physical-library-ha.md#ha-com-02)|P0|通用|VIP 与 Leader 同节点断电|待核实| | |
|[HA-COM-03](../physical-library-ha.md#ha-com-03)|P0|双驱及以上|Leader 与 D1 Owner 同节点断电|待核实| | |
|[HA-COM-04](../physical-library-ha.md#ha-com-04)|P0|通用|VIP 与 D1 Owner 同节点断电|待核实| | |
|[HA-COM-05](../physical-library-ha.md#ha-com-05)|P0|双驱及以上|双 Drive 同一非 Leader 节点断电|待核实| | |
|[HA-COM-12](../physical-library-ha.md#ha-com-12)|P0|通用|仅剩一个节点可访问全部设备|待核实| | |
|[HA-COM-13](../physical-library-ha.md#ha-com-13)|P0|通用|少数派持有 VIP、Drive、Changer|待核实| | |
|[HA-COM-14](../physical-library-ha.md#ha-com-14)|P0|通用|多数派无 FC 路径|待核实| | |
|[HA-COM-16](../physical-library-ha.md#ha-com-16)|P0|通用|FDB 不可用且 Owner 故障|待核实| | |
|[HA-COM-18](../physical-library-ha.md#ha-com-18)|P0|通用|连续两次节点故障|待核实| | |
|[HA-RAFT-17](../physical-library-ha.md#ha-raft-17)|P0|通用|三节点应用全停再启动|待核实| | |
|[HA-WRITE-06](../physical-library-ha.md#ha-write-06)|P0|通用|LTFS Index 提交后 FDB 未发布|待核实| | |
|[HA-WRITE-07](../physical-library-ha.md#ha-write-07)|P0|通用|发布后丢失应答的原操作核验|待核实| | |
|[HA-CHG-04](../physical-library-ha.md#ha-chg-04)|P0|通用|移动成功但响应丢失|待核实| | |
|[HA-CHG-05](../physical-library-ha.md#ha-chg-05)|P0|通用|装带后 FDB 未提交|待核实| | |
|[HA-CHG-09](../physical-library-ha.md#ha-chg-09)|P0|通用|Drive 已释放但移动未完成|待核实| | |
|[HA-READ-12](../physical-library-ha.md#ha-read-12)|P0|通用|只断 FDB 读许可|待核实| | |
|[HA-WRITE-15](../physical-library-ha.md#ha-write-15)|P0|通用|共享批次回执未知|待核实| | |
|[HA-CHG-11](../physical-library-ha.md#ha-chg-11)|P0|通用|搬带回执丢失且库存不可读|待核实| | |
|[HA-WRITE-18](../physical-library-ha.md#ha-write-18)|P0|通用|删除提交期间执行者切换|待核实| | |
|[HA-PR-18](../physical-library-ha.md#ha-pr-18)|P0|通用|交还应答丢失|待核实| | |
|[HA-ONB-01](../physical-library-ha.md#ha-onb-01)|P0|通用|受理节点退出后跨节点查询|待核实| | |
|[HA-ONB-02](../physical-library-ha.md#ha-onb-02)|P0|通用|纳管登记期间 Leader 切换|待核实| | |
|[HA-ONB-03](../physical-library-ha.md#ha-onb-03)|P0|通用|意图已落盘时执行服务中断|待核实| | |
|[HA-ONB-04](../physical-library-ha.md#ha-onb-04)|P0|通用|纳管响应丢失后找回原结果|待核实| | |
|[HA-ONB-05](../physical-library-ha.md#ha-onb-05)|P1|通用|部分节点扫描失败后恢复可见性|待核实| | |
|[HA-HOF-01](../physical-library-ha.md#ha-hof-01)|P0|通用|交还期间 Leader 切换|待核实| | |
|[HA-HOF-02](../physical-library-ha.md#ha-hof-02)|P0|通用|部分设备已释放时执行节点退出|待核实| | |
|[HA-HOF-04](../physical-library-ha.md#ha-hof-04)|P0|通用|已交还状态下三节点服务重启|待核实| | |
|[HA-HOF-05](../physical-library-ha.md#ha-hof-05)|P0|通用|重新取得期间执行节点退出|待核实| | |
|[HA-HOF-06](../physical-library-ha.md#ha-hof-06)|P0|双驱及以上|重新取得时第二驱动不可达|待核实| | |
|[HA-HOF-07](../physical-library-ha.md#ha-hof-07)|P0|通用|交还或加载期间 FDB 暂不可用|待核实| | |
|[HA-HOF-08](../physical-library-ha.md#ha-hof-08)|P0|通用|交还和重新取得期间 VIP 与服务资格|待核实| | |
|[HA-FMT-01](../physical-library-ha.md#ha-fmt-01)|P0|通用|磁带初始化与 FORMAT · 受理后尚未执行|待核实| | |
|[HA-FMT-02](../physical-library-ha.md#ha-fmt-02)|P0|通用|磁带初始化与 FORMAT · 设备命令在途时执行权切换|待核实| | |
|[HA-FMT-03](../physical-library-ha.md#ha-fmt-03)|P0|通用|磁带初始化与 FORMAT · 设备已执行但结果未确认|待核实| | |
|[HA-FMT-04](../physical-library-ha.md#ha-fmt-04)|P0|通用|磁带初始化与 FORMAT · 物理结果已确认但业务尚未发布|待核实| | |
|[HA-FMT-05](../physical-library-ha.md#ha-fmt-05)|P0|通用|磁带初始化与 FORMAT · 业务已发布但客户端未收到结果|待核实| | |
|[HA-FMT-06](../physical-library-ha.md#ha-fmt-06)|P0|通用|磁带初始化与 FORMAT · 旧执行者恢复|待核实| | |
|[HA-ASG-01](../physical-library-ha.md#ha-asg-01)|P0|通用|分配磁带到存储池 · 受理后尚未执行|待核实| | |
|[HA-ASG-02](../physical-library-ha.md#ha-asg-02)|P0|通用|分配磁带到存储池 · 设备命令在途时执行权切换|待核实| | |
|[HA-ASG-03](../physical-library-ha.md#ha-asg-03)|P0|通用|分配磁带到存储池 · 设备已执行但结果未确认|待核实| | |
|[HA-ASG-04](../physical-library-ha.md#ha-asg-04)|P0|通用|分配磁带到存储池 · 物理结果已确认但业务尚未发布|待核实| | |
|[HA-ASG-05](../physical-library-ha.md#ha-asg-05)|P0|通用|分配磁带到存储池 · 业务已发布但客户端未收到结果|待核实| | |
|[HA-ASG-06](../physical-library-ha.md#ha-asg-06)|P0|通用|分配磁带到存储池 · 旧执行者恢复|待核实| | |
|[HA-EXP-01](../physical-library-ha.md#ha-exp-01)|P0|通用|独占 I/E 出库 · 受理后尚未执行|待核实| | |
|[HA-EXP-02](../physical-library-ha.md#ha-exp-02)|P0|通用|独占 I/E 出库 · 设备命令在途时执行权切换|待核实| | |
|[HA-EXP-03](../physical-library-ha.md#ha-exp-03)|P0|通用|独占 I/E 出库 · 设备已执行但结果未确认|待核实| | |
|[HA-EXP-04](../physical-library-ha.md#ha-exp-04)|P0|通用|独占 I/E 出库 · 物理结果已确认但业务尚未发布|待核实| | |
|[HA-EXP-05](../physical-library-ha.md#ha-exp-05)|P0|通用|独占 I/E 出库 · 业务已发布但客户端未收到结果|待核实| | |
|[HA-EXP-06](../physical-library-ha.md#ha-exp-06)|P0|通用|独占 I/E 出库 · 旧执行者恢复|待核实| | |
|[HA-INB-01](../physical-library-ha.md#ha-inb-01)|P0|通用|独占 I/E 原卷入库 · 受理后尚未执行|待核实| | |
|[HA-INB-02](../physical-library-ha.md#ha-inb-02)|P0|通用|独占 I/E 原卷入库 · 设备命令在途时执行权切换|待核实| | |
|[HA-INB-03](../physical-library-ha.md#ha-inb-03)|P0|通用|独占 I/E 原卷入库 · 设备已执行但结果未确认|待核实| | |
|[HA-INB-04](../physical-library-ha.md#ha-inb-04)|P0|通用|独占 I/E 原卷入库 · 物理结果已确认但业务尚未发布|待核实| | |
|[HA-INB-05](../physical-library-ha.md#ha-inb-05)|P0|通用|独占 I/E 原卷入库 · 业务已发布但客户端未收到结果|待核实| | |
|[HA-INB-06](../physical-library-ha.md#ha-inb-06)|P0|通用|独占 I/E 原卷入库 · 旧执行者恢复|待核实| | |
|[HA-S3-01](../physical-library-ha.md#ha-s3-01)|P1|通用|入口切换后的节点额度与在途请求|待核实| | |

### 性能 · 5 项

|用例|等级|最低拓扑|场景|交付状态与依据|环境条件|范围及理由|
|---|---|---|---|---|---|---|
|[PERF-W-01](../physical-library-performance.md#perf-w-01)|P0|通用|单文件 2 GiB 顺序写入|待核实| | |
|[PERF-W-02](../physical-library-performance.md#perf-w-02)|P0|通用|16 个文件并发写入|待核实| | |
|[PERF-R-01](../physical-library-performance.md#perf-r-01)|P0|通用|单文件 2 GiB 真实读取|待核实| | |
|[PERF-R-02](../physical-library-performance.md#perf-r-02)|P0|通用|16 个文件并发读取|待核实| | |
|[PERF-R-03](../physical-library-performance.md#perf-r-03)|P1|通用|同一文件 16 段并发 Range 读取|待核实| | |
