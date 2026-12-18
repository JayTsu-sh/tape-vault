# 原生 FDB 带库与磁带查询

`library list/show` 和 `tape list/show` 直接使用原生 FDB 管理查询。读取不调用 EE、不发设备命令、不刷新库存、不修改归属，也不回退 SQLite。设备库存由机械手执行者采集；显式 rescan、导入及管理变更属于其他操作。

## 命令

CLI 语法、输出选项与示例统一见 [带库管理](cli-reference.md#带库管理)、[磁带管理](cli-reference.md#磁带管理)、[FDB 策略与节点查询](cli-reference.md#fdb-策略与节点查询)。表格不截断长条码、UUID 或数值，控制字符转义，中文名称正确对齐；尚无库存观测时明确提示，不能与已知空库混淆。具体参数以对应构建产物为准。

## HTTP

| 操作 | GET 路径 | 查询参数 |
| --- | --- | --- |
| library list | `/admin/libraries` | 可选 `library=SERIAL` |
| library show | `/libraries/SERIAL/admin/library` | 无 |
| drive list / show | `/libraries/SERIAL/admin/drives`、`/libraries/SERIAL/admin/drives/DRIVE_SERIAL` | 无 |
| node list / show | `/libraries/SERIAL/admin/nodes`、`/libraries/SERIAL/admin/nodes/NODE_ID` | 无 |
| tape list（跨库） | `/admin/tapes` | 可选 `limit`、`after`；枚举本服务配置的活动库，不提供池过滤 |
| tape list（单库） | `/libraries/SERIAL/admin/tapes` | 可选 `pool`、`limit`、`after` |
| tape show | `/libraries/SERIAL/admin/tapes/BARCODE` | 可选 `pool` |

带库作用域接口必须带唯一的 `x-tapers-catalog-namespace: UUID`，可先读取同库的 `/libraries/SERIAL/admin/context` 获取。缺失、重复或不同的 namespace 返回 409；客户端不会通过重新选 namespace 掩盖改变的作用域。全局 `/admin/libraries` 与 `/admin/tapes` 不要求单库 namespace 请求头；跨库磁带列表由服务端按配置的活动库及其 namespace 查询，不使用调用者提供的单库 namespace 缩小范围。池过滤接受库内名称或规范 UUID，UUID 不会隐式回退为另一个池的名称；未知库、池或磁带返回 404。

Tape 管理分页默认及最大 100 条（limit 为 1–100），与 S3 ListObjectsV2 的 1000 条上限无关。单库列表按条码字节字典序排列，游标绑定库、namespace 及适用的池。跨库列表按 (library_serial, barcode) 字典序排列，游标绑定全部配置库及各自的 Active namespace，记录最后返回的库和条码；库集合或任一 namespace 改变时拒绝旧游标，不能跨作用域复用。响应的 `next` 原样用作 `after`，为 null 时结束。每页读取当前事实，不提供跨页或跨库的历史一致快照；CLI 按相应作用域核对顺序，不能将不同库的相同条码误判为重复。跨库响应还提供 `inventory_available` 按库记录库存可用性。

## 事实的含义

带库视图合并配置、候选报告及库存/巡检的原采样节点、轮次、时间和计数。节点报告不代表实时探测；未知观测保持未知，不暴露 group/nodegroup。具体响应字段以当前接口为准。

`active_node` 及逐设备执行权的现役含义统一见 [节点与执行权](management-model.md#节点与执行权)。库级观测不是设备租约或实时 I/O 可用性的证明；实际数据操作仍执行原有许可、PR 和 FDB 栅栏核验。

`library list` 的 inventory 是采样节点/轮次/时间摘要；`library show` 包含完整 volumes/drives。两者都有库存计数和年龄，库存缺失时计数与年龄为 null，不能将未知显示为空库。库存与巡检由不同事务依次发布，合法的中间记录对可以有不同采样时间。

Tape 清单合并已观测的物理条码与 FDB 分配记录，包含未分配实带（包括清洗带）及已分配但当前库存未观测到的盘。池过滤仅返回该库该池的管理归属。`presence` 区分 `unknown`、`observed`、`not_observed`；后者仅表示那次库存中未发现，不自动推断磁带已导出或丢失。

驱动器和参与节点查询返回同库、同 namespace 的 `items` 清单，show 返回 `item`。驱动器行包含缓存库存字段及 FDB `policy`；参与节点行包含已配置 endpoint、候选报告和当前投影的 `active` 标记，不主动探测远端或操作设备。响应保留 `inventory_observation`；没有观测时为 null，不能当作驱动器实时健康证明。

`assignment` 保留池、volume、online、blacklisted、offline_message 及修订号，`location` 与 `observation` 保留物理观测及来源。磁带 list/show 的顶层 `offline_message` 与归属中的同名字段来自同一 FDB 查询；上线会按原管理流程清除说明。online 是管理策略，不等于介质健康或当前可读；没有单盘采集事实时 health/capacity 为 null，不推断健康、零容量或可写。metadata volume 绑定也不单独证明文件索引已导入或 S3 内容可读。

查询验证活动路由、缓存/通知证明、所读取的归属索引、池和卷反向绑定。损坏返回 500 且不可重试，临时 FDB 不可用返回 503；不自动补字段、修复记录或从本地状态伪造成功。查询并发沿用有界管理预算。实际设备操作与异步任务仍须单独验收。

## 数据服务就绪探针

`GET /readyz?library=SERIAL` 只检查指定库。省略查询参数时检查配置的全部路由。未知序列号返回 404。FDB 元数据只读模式检查目录路由，owner 模式还检查交还状态及可服务的驱动器。成功返回 200，正文含 `ready=true` 和 `mode`。一次成功不会授予执行许可，也不保证可写容量。

当前 FDB 路径遇到路由不可用、交还中或没有可服务驱动器等情况时返回 503，正文可只有 `error`。本地无可服务驱动器时可探测远端，按状态码判断可用性。监控不能依赖远端错误正文透传，也不能据一次 503 推断 owner 失权。详见[探针实现](../src/daemon/http/catalog/readiness.rs)。

**忙碌响应的验收要求。** [历史版本 3bc8cf2 的实测](physical-acceptance-20261108.md#机械暂忙就绪诊断修复与实带补验3bc8cf2)覆盖了以下行为，逐驱动器路径仍需单独验证。当受管机械操作（含空闲读挂载自动退带）的持久屏障阻挡本次检查时，目标为返回 503，携带 `ready=false`、`reason=library_busy`、`retryable=true` 及原库、owner、round。参与节点应保留原 503 正文。验收需区分本地忙、远端忙、其他驱动器仍可服务及依赖不可核验。维护结束后仍须重新检查所有前提，不能只凭 `retryable` 认定安全。

## 真实 B 库验收（2026-11-06）

源码 `954098a36306ff8cab46ac1f28ae0b425f35f3b0` 已部署到 207–209 的原隔离服务，沿用 45152 FDB 集群与 namespace。非 owner 的 207 实际完成四类 CLI 查询；三节点 HTTP 分别完成 list/show 和 limit=3 的条码有序分页。namespace 缺失/错误/重复、跨池游标及未知条码/库的拒绝边界在 207 入口验证。CLI 的默认表格列对齐和 JSON 均通过。

实际库存为 8 盒磁带（含清洗带）、2 个驱动器，nodes 为 1/2/3，active_node 与当时 FDB/control owner 一致。8 盘均未分配，逐盘 show 的 health/capacity 保持 null，online/blacklisted 未推定为默认值；lto8 池过滤返回空清单。非 owner 查询前后均未持有原始设备句柄，原 pool revision 6、通知 ACK 57 和三节点 PID 保持不变。已分配/离线但未观测到的盘及损坏引用，由明确合成记录的隔离 FDB 测试覆盖，未冒称已在本次 0-assignment 实物环境复现。

实际停止新 FDB 的两个原 server，使读取出现 1031 超时。四个 HTTP 查询分别返回可重试依赖错误，CLI library list 重试预算耗尽后非零退出且没有成功正文，没有返回伪造空库。故障窗口内三设备 PR generation、注册键及 holder 保持不变。恢复原 unit/data/cluster 后，四种 HTTP 查询及完整新采样恢复；原池、事件 56/57 字节和消费者 ACK 57 均保留。新旧 FDB 分别通过故障期间或恢复后的离散健康核对，不代表连续监测。

最终严格 SDK 及独立 FDB/control/三设备 PR 审计一致：owner node 3 / epoch 179631，key `0x4c0300000002bdaf`，三节点就绪。A 库和备用 changer 域继续隔离；本次未分配、装卸、MOVE、格式化或读写介质文件。本次查询验收不覆盖 S3/FUSE 写入、rescan/import actor 或单盘健康采集；后续 rescan 进展见[原生异步扫描](fdb-library-rescan.md)。

证据在 `/work/tmp/tape-native-library-tape-queries-physical-20261106/` 的 `BASIC-COMPLETE.json`、`SDK-basic.json`、`QUORUM-COMPLETE.json`、`SDK-recovery.json`、`OWNER-AUDIT-final.json` 及各 CLI/HTTP 原始记录。软件和实物故障结果分别保留；生产者的周期采样可以更新观测时间，不将正常时间变化误判为查询修改事实。
