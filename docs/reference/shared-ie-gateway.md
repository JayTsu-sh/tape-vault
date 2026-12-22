# 共享 I/E 认证网关对接契约

> **部署状态**　主线已提供客户端，以下服务端接口、配置和操作步骤适用于配套的共享槽候选版本。现行主线 `ltfsd` 尚未提供该网关。受控取放和认证批次驱动器归槽还需要独立设备证据，当前 SG_IO 适配器无法提供。

> 所有共享 I/E 布局在介质确认到达 I/E 后释放存储源，保留条码和 I/E 交接。首次启用由在线盘点自动登记。开发阶段无双版本兼容、单独的路由升级命令或旧目录迁移。参见[动态归槽设计](../shared-ie-media-move.md)。

一套 HA 集群可直接使用 `ltfsd` 内置的本机管理入口。需要分用户授权或第三方证据核验的部署可选择外部网关。两种模式均须显式启用，普通 TCP 接口不接收共享管理权限。

**两种入口的槽数限制。** 启用前按物理库核对换带器完整地址表中的 I/E 槽总数。每个物理库最多支持 256 个，不能按逻辑库分摊或只统计空槽。无 I/E 槽时不会创建共享布局。超限时，在线盘点在进入登记事务前报“共享 I/E 每个物理库最多支持 256 个槽，无法登记完整布局”，本轮库存不发布。离线应用布局也会拒绝。请核对换带器可见范围和原有布局，禁止截取部分槽登记。登记使用同一 FDB 事务并发读取有界的独占索引与逻辑库修订号，核验全部资源后原子转移。物理视图的各槽回执使用同一读版本并发核对。参见[共享 I/E 决策](../adr/0007-shared-ie-slots.md)。

## 单套集群的内置入口

在每个可写 owner 上用 `--shared-ie-gateway-config FILE` 指定以下 JSON。服务和客户端均以 root 运行，socket 放在 root 独占的运行目录中。

```json
{"listen":"/run/tape-rs/ie.sock","local_root":true}
```

监听路径占用时启动失败。首次取得监听路径后，同一 FDB 事务创建管理域和本机管理员两个 UUID。所有 HA 节点和重启实例复用这两个值。离线布局审核只读取已有身份，沿用这份配置。外部模式和内置模式不得混用或自动切换。备份和恢复时须保留目录中的 `shared-ie/domain/1` 和 `shared-ie/local-root/1`。不要删除这些键重新初始化。节点先取得设备文件锁和集群监听端口，再初始化身份。若后续 HTTP 或 S3 启动失败，排除端口或配置问题后按原模式重启。

服务以 Unix 对端 UID 0 认证本机管理员，拒绝注入 `x-tapers-principal`。管理员对集群内各库拥有相同操作权限，审计记录共用一个主体。内置策略逐次核对该主体和允许的操作，不能为新介质签发来源证明、核准历史证据或代替外部见证。需要这些证明的流程缺证即停。撤销本机登录权限不会撤销已受理的集群管理员任务。

`ltfsctl -e unix:/run/tape-rs/ie.sock` 自动发现管理域，SDK 可调用 `FdbClient::local_ie_domain()`。仅支持单个本机 socket，客户端也检查服务端 UID。HTTP 客户端先通过同一 socket 调用 `GET /admin/shared-ie/domain`，再沿用下述管理域字段和查询参数。重试仍须核对原请求中的域和参数。

**启用前核对布局。** 启用入口后，当前机械手执行者首次取得符合条件的完整盘点时，会自动把物理库可见的全部 I/E 槽从各逻辑库划归物理库共享，并在同一 FDB 事务写入路由和布局代次。启用前须核对现有槽位分配、在途任务及节点版本。重复盘点不会改写既有布局，地址范围变化时须先核对。关闭监听不会撤销已提交的布局。

自动登记不移带、不开门。真实设备若无法证明站锁、连续在位和原门周期，受控操作仍拒绝。[IBM TS4300 SCSI 参考](https://www.ibm.com/support/pages/system/files/inline-files/%24FILE/SC27-4641-00_1.pdf) 描述的防移除、Full、IMPEX 和 Unit Attention 信号不足以单独充当跨接管的原操作凭证。

## 外部网关配置

在 `--fdb-owner-writable` 模式下，用 `--shared-ie-gateway-config FILE` 启用单独的 Unix 监听。配置文件使用 JSON，所有节点使用同一个管理域 UUID。第一次启动在取得监听路径后将配置的 UUID 绑定到 FDB，后续节点提交其他 UUID 时启动失败。

```json
{
  "listen": "/run/tape-rs/shared-ie.sock",
  "gateway_uid": 2001,
  "authorizer": "/run/tape-rs-authorizer/authorize.sock",
  "authorizer_uid": 2002,
  "management_domain": "8b9a0898-21ba-4262-8a68-ec17fd30016a"
}
```

部署负责创建受控 socket 目录并设置运行用户、组与 umask。服务拒绝覆盖已经存在的监听路径。维护重启时，由部署流程核实旧进程已退出后清理它原有的 socket。

## 通用查询入口

网关使用 `GET /libraries/{serial}/admin/shared-ie?management_domain={uuid}` 查询一个物理库。授权请求的 `action` 为 `inspect_shared_ie`，`scopes` 只包含该 `library_serial`。响应返回当前 namespace、布局代次和物理槽预约。尚未写入共享布局时，`layout_generation` 为 `null`，`slots` 为空。预约的 `outcome_unconfirmed` 表示曾提交命令意图但结果仍未确认。

状态查询只读 FDB，无须停服、交还或打开站门。SDK 使用 `FdbClient::shared_ie_status(domain, serial)`。在内置模式下可直接执行以下查询。

```bash
ltfsctl -e unix:/run/tape-rs/ie.sock -l SERIAL library shared-ie
```

先看 `layout_generation` 确认共享布局是否已发布，再核对同一 FDB 事务中的 `evidence`。

| 字段 | 含义 |
|---|---|
| `inventory` | `unavailable` 表示缺少当前执行者的有效库存，包括接管后尚未刷新、超过 90 秒或采样时间超前 5 秒以上。此时不提供其余证据字段。 |
| `observed_at`、`owner`、`round` | 当前库存的采样时间、执行节点和代次。 |
| `product`、`firmware`、`ie_slots` | 换带器报告的产品、固件和 I/E 槽总数。 |
| `placement_sample` | 当前库存是否同时发布了至少一个元素的在位代次。为真时，仍须检查具体源和目的元素。 |
| `storage_media_identities` | 设备证据中可独立识别的存储槽介质数。缺少同次样本时为 `null`。 |

这些字段仅供诊断。受控取放布局还须核对站锁、门周期和原请求。当前真实 SCSI 传输尚无已验证的站锁实现。

## 选择布局的作业范围

启用可信 Unix 网关后，当前机械手执行者按完整地址表自动登记物理库的全部 I/E 槽。同一物理库下的所有逻辑库共享这些槽，无需逐槽配置、分配逻辑库名单或为首次共享交还整库。内置入口首次登记采用 `robot_only: true`，启用前必须确保全程禁止人工取放。外部入口默认受控。后续盘点不会切换已有模式。查询返回 `robot_only`、`layout_generation` 及带 `shared: true` 的槽记录。登记包含满槽和不可用槽，实际选槽还需核验方向、状态、预约和隔离情况。

纯机械布局的共享槽只支持存储槽与共享 I/E 之间的原带往返。独立的驱动器归槽沿用原规则，仍禁止驱动器直出。使用 `tape move BARCODE -L ieslot` 暂存，再用 `tape move BARCODE -L homeslot` 收回。到位显示 `at_ie`，条码和 I/E 继续保留，原库保留一份回程容量。归槽复核原交接、最近地址、地址图、归属和空槽，归槽发令意图落库后原交接显示 `outcome_unconfirmed`，确认到位后释放。整库交还前须先收回所有暂存带。禁止取带、放带、人工入库及以门事件结清出库。

该模式依赖唯一条码、单一执行系统和现场隔离。缺少控制器代次时，系统核对当前执行者、布局、真实库存和上次归槽记录，无法识别两次盘点之间未经系统的同码替换。若无法保证隔离，请使用受控布局。发现异常须停用搬带并核对现场，禁止清预约后重试。

## 可选维护流程（切换作业模式或核验历史）

物理库管理员使用 `POST /libraries/{serial}/admin/shared-ie/layout-intents?management_domain={uuid}` 保存待核验的原布局申请。授权操作 `configure_shared_ie` 需要整个物理库的管理权限。正文使用 JSON，`expected_generation` 填当前配置代次，尚未自动登记时填 `null`。`release` 绑定这次维护窗口的原整库交还 UUID。

```json
{
  "version": 1,
  "operation": "550e8400-e29b-41d4-a716-446655440000",
  "release": "c6052296-956e-4581-a8e3-bcc6c19c1685",
  "expected_generation": null,
  "robot_only": false
}
```

地址全部取自受管设备。请求不接受 `slots`、`logical_libraries` 或 `exclusive_restore`。可选 `history_manifest` 沿用历史核验规则。未划分逻辑库时历史条目的 `logical_library` 为 `null`。

成功返回 HTTP 202 和原 `operation`、`release`、`namespace` 及 `awaiting_offline_inventory` 状态。原操作者以同一参数重试取得同一受理回执。修改原参数、改投其他物理库或预期布局代次已改变时返回 409。受理保持当前生效布局，离线确认空槽和原交还后才能发布新布局。

已完成原整库交还并停止各 LTFS 服务和外部设备访问后，使用 `ltfsd --apply-shared-ie-layout-offline SERIAL`，同时传入 `--handoff-namespace`、`--shared-ie-layout-operation`、`--shared-ie-layout-authorization` 和 `--confirm-layout-commands-drained`。该模式沿用离线交还的进程锁、同伴离线检查及 FDB 配置，设备范围从 FDB 受管带库清单取得。授权配置文件沿用本页的网关 JSON 格式。离线命令在盘点前和提交前核对原操作者的当前权限。仅外部模式需要授权服务。

离线模式读取完整设备库存，核对原地址布局、受影响槽位及设备预留。当前只接受可访问、已清空、进出方向均已确认的 I/E 槽。纯机械布局在重新授权后再读一次地址图和完整库存，要求两次一致。受控布局还要核对每个受影响槽的站锁可用状态和在位代次、完整的开门范围以及贯穿盘点和再次授权的门代次与库存代次。若无法取得证明，保留原申请和原布局，不触发锁站、开门或移动。发布在同一 FDB 事务保存布局、移除旧独占声明、保存原回执并提升活动路由格式版本。旧二进制会拒绝该版本。回放已发布的原申请查询原回执，仍会核对当前权限。真实设备上的受控取放还须通过独立的站锁、门事件及接管验收。

## 认证批量 MOVE

网关转发以下路径至专用 Unix 入口。调用方的连接认证沿用部署环境。网关校验操作者后注入本页约定的身份头。

当前设备能力限制：内置 `ScsiDevice` 经 SG_IO 无法证明驱动器装载代次和介质 UUID，因此即使在 `robot_only` 布局，认证批次也不能为驱动器内的磁带签发 `homeslot` 归槽凭证。原生 TCP 归槽另走独立路径。受控取放还需要站锁互锁和独立门事件，当前适配器缺少这些证明，不能执行受控取放。下列接口描述具备相应设备能力时的合同。

- `POST /admin/move-batches/prepare` 接收 `management_domain`、`request_id`、`barcodes`、`location`、可选 `library` 和可选 `pool`。支持从存储槽准备 `ieslot` 出库，也支持 `homeslot` 从驱动器归槽或从共享槽收回原交接。驱动器归槽凭证绑定原装载代次、驱动器和可信 home。介质离开后重新装载，即使条码相同，旧凭证也会以 `original_drive_mount_ended` 结清。每批最多 32 项。响应包含稳定的 `batch_id`、按原顺序返回的 `item_id` 和 `source_proofs`。客户端在提交前保存这些字段与原请求。凭证有效期为 300 秒。
- 同时指定 `-l SERIAL --logical-library UUID` 时，客户端用 `library: "SERIAL/UUID"` 保存两项约束。网关在解析原带的同一事务中检查父子关系，目标库不匹配时拒绝准备。
- `POST /admin/move-batches` 携带原请求及 `source_proofs` 受理。HTTP 202 返回持久批次及各盘独立状态。等槽期限为 900 秒，每个物理库最多保留 100 个等待项。仍在排队的驱动器归槽任务到期后以 `queue_deadline_exceeded` 结清，即使取消、超时检查或准备失败并发发生，也保留该原因及未发令回执。相同请求重放查询原批次，须同时通过原范围的 `move` 和 `query_move` 授权。已受理后查询权限不足时返回 HTTP 403 和 `move_receipt_unavailable`，客户端保留原批次，不得据此判定未执行。改参或改凭证返回 409。
- `GET /admin/move-batches/{batch_id}?management_domain={uuid}` 查询原批次。批次回执的 `status_url` 已包含原管理域。在路径追加 `/items/{item_id}` 查询单项。以 POST 调用相同路径的 `/cancel` 子路径取消仍在等待的项。取消和提交机械意图竞争同一 FDB 记录。锁站阶段接受取消后，状态仍为 `dispatching`，原因是 `cancel_requested`。原执行者不能再提交 MOVE。必要时先进入 `unlocking`，确认原锁已释放后才返回 `cancelled`。
- 驱动器归槽已预约时，取消须在同一事务确认本任务尚未发令、原预约有效，且最新有效库存仍匹配原装载和空闲归槽位。空槽若标记为异常、禁用或不可访问，也不能取消归槽或释放机械手。证据不足时保留原任务及预约。若本任务继承了上次已结清的退带证明，首次 MOVE 意图提交前仍可取消。取消后驱动器恢复空闲，保留原退带和归槽位证明，不恢复读会话。
- 受理及发令用 `move`，查询用 `query_move`，取消同时要求 `query_move` 和 `cancel_move`。授权服务根据已经解析的物理库及逻辑库核权。驱动器内的同码带按驱动器所属逻辑库核权。未指定库且某库库存不可用时，分别查询该物理库和各逻辑库的权限；任一可操作范围仍无法排除同码带时，返回 `source_unverified`。批次状态显示等待、执行、结果未知和解锁。共享槽收回回执用 `source`、`last_storage_address` 和 `target` 区分 I/E 源槽、上次存储地址和本次分配的目标。出库成功保留原共享槽占用。受控布局须确认目标槽的在位代次与同次发布的盘点证据一致。代次缺失或不符时保留原任务和预约，等待核对。

批次准备和首次受理时，若按条码或介质 UUID 点查的单盘历史记录编码损坏，系统仍按原物理库和逻辑库范围核权并检查重码。唯一可见的损坏项返回 `rejected` 和 `damaged_history`，不占用队列或预约，其他项独立处理。共享历史覆盖记录损坏或 FDB 读失败时，整次事务失败。已受理批次重放沿用原回执。

受控出库的源凭证固定同次盘点的介质 UUID、存储槽和在位代次。准备时 UUID 缺失或与历史冲突的项返回 `identity_unverified`。受理和排队调度时重新核验，原凭证失效返回 `source_proof_stale`。锁站后发现身份不符且尚无 MOVE 发令意图时，按原操作清理解锁。升级前缺少 UUID 的受控源凭证不能继续发令，须核对原请求结果后重新准备。已有 MOVE 发令意图的项仍按原命令核对。仅机械搬带模式沿用原身份要求。

受控出库进入 `awaiting_pickup` 时，物理槽的 `reservation`、所属逻辑库的槽位和原批次出库项（含单项查询）可返回 `awaiting_pickup_since_unix_ms` 和 `awaiting_pickup_elapsed_ms`。前者是首次确认到位并成功提交的事务采样的 Unix 毫秒时间，后者是查询时距该起点的毫秒数，时钟回拨到起点前时显示 0。重放、收回中止或恢复原交接沿用同一起点。时长仅用于展示，随查询更新，不写入原回执，也不触发超时释放。

旧记录缺少起点时不补算。纯机械布局（`robot_only`）和非待取状态也省略两个字段。新版能读取旧出库记录，旧版会拒绝含新时间字段的 FDB 出库记录，受控出库写入前须统一升级所有节点。

出库项进入 `waiting_resource` 后，查询原批次的 `reason` 可见最近一次写入的等待原因。调度时优先执行可尝试的搬带，因预约或缺少目标而等待的诊断可能延后更新，首次写入前可为空。没有可见共享布局时准备阶段返回 `no_authorized_shared_slot`，排队已满时受理阶段返回 `waiting_queue_full`。

| 等待原因 | 处理方式 |
| --- | --- |
| `ie_slots_occupied` | 共享槽均有预约、放入记录或隔离记录，核对原交接。 |
| `ie_slots_full` | 候选槽均已装带，按布局完成取走或收回。 |
| `ie_slot_inaccessible` | 空槽暂不可用，检查访问状态、方向许可、放入标志和站锁。 |
| `ie_direction_unknown` | 确认出库方向能力，纯机械布局还需确认收回方向。 |
| `source_unavailable` | 核对原条码、源地址、在位代次、槽位访问状态及收回方向许可。 |
| `no_available_home` | 收回时检查本库可用存储位、实际占用和访问状态。 |
| `move_authorization_denied` | 核对原操作人的 MOVE 权限。 |

同一轮按受理顺序检查。批次等待项绑定和 I/E 目标槽证据在同一 FDB 读版本内各限 32 项并发核对，仍按受理和槽地址顺序返回候选，派发事务重新核对原任务与资源。已过期的项直接进入结清检查，省去目标槽查询。轮询中断后，已尝试过首项的执行者可继续检查后续项。若中断发生在后续项，下一轮优先给该项一次完整的检查机会。调度进度仅在当前执行者内存中保留，每轮重新取得库存和授权，预约成功或取消后清除等待原因。

共享出库和纯机械收回在预约成功、命令成功提交或阶段推进后，可在下一轮立即核验。若仍在等待、轮询出错或被中断，执行者从本轮结束起至少等一秒再轮询。因 FDB 预约等限制而无候选目标时，即使等待原因未变化，执行者也按队列顺序轮转复核原源，每轮最多四项，合计限时 100 毫秒。原源凭证失效时以 `source_proof_stale` 结束该排队项，未变化的等待原因不重复写入。

已在可信原槽的 `homeslot`、原交接仍在位的 `ieslot` 也须准备和提交。服务按布局复核原路径凭证及权限后返回 `succeeded`，原因分别为 `already_home` 和 `already_at_ie`。这两项不排队、不发机械命令、不创建新交接。

共享 MOVE、intake 和 `library shared-ie` 可用 `TAPE_RS_ENDPOINT` 和 `TAPE_RS_MANAGEMENT_DOMAIN` 指定认证网关和管理域，显式参数优先。两项已配置时可直接用 `ltfsctl tape move BARCODE -L ieslot` 和 `ltfsctl tape intake BARCODE -l UUID`。显式指定 TCP 地址且未配置管理域时保留原来的 MOVE 模式。单个内置 Unix 地址自动发现管理域。认证调用失败不会降级。

**批次记录兼容性。** 准备记录与受理记录各自最多使用四个 64 KiB 分片，超过单值上限时在同一 FDB 事务中保存分片和数量标识。原有单值记录仍可读取。缺片或编码异常时停止处理并保留原任务。启用前须统一升级所有读写节点，旧版本不能读分片批次，仍有分片记录时不可直接降级。

CLI 的 `--management-domain UUID` 选择认证批次接口，`-e` 使用部署的认证网关。用 `tape move BARCODE -l LIBRARY -L ieslot --request FILE` 准备并保存原回执，加入 `--async` 可在持久受理后返回。带原请求文件的重试沿用原批次。查询和取消分别使用 `task show BATCH_ID` 和 `task cancel BATCH_ID`，可附 `--item ITEM_ID`。批次任务按原身份查询或取消，不接受 `--library` 或 `--pool`。Rust SDK 使用 `FdbClient` 的同名批次方法和 `PreparedMoveBatch` 保存原准备回执。

## 现场门周期与入库

- `POST /libraries/{serial}/admin/ie-pickups` 接收 `request_id`、`export` 和 `handoff_generation`。出库回执提供原交接代次。SDK 核对站门回执中的原 `door_id`、`action` 和 `export`。取带要求 `pickup` 和原出库 ID，放带和核对取空分别要求 `deposit` 和 `inspect_remove`，两者的 `export` 均为 `null`。
- `POST /libraries/{serial}/admin/ie-deposits` 接收 `request_id`。关门后，以本次放入代次发布待认领介质。同槽同码时，若库存中的介质 UUID 与门事件冲突，或库存中的槽代次与关门后单独读取的代次冲突，门任务转为 `needs_reconciliation`，槽保留 `case_id` 并禁止认领。结清事务按物理库及门任务 ID 单独保存双方证据（键类型 `0x1b`），原任务记录格式不变。
- `POST /libraries/{serial}/admin/ie-reconciliations/{case_id}/removals` 按原核对 ID 申请取空。取出和关门均须由设备记录。原介质身份存疑时，保留原槽占用和核对记录。
- 门周期返回 `door_id` 和带原管理域的 `status_url`，已认证客户端可直接跟随。查询使用 `GET /libraries/{serial}/admin/ie-door-operations/{door_id}`。以上路径携带 `?management_domain={uuid}`。开门授权包含实际锁域及其所有 I/E 地址。
- `POST /admin/ie-intakes/prepare` 接收 `management_domain`、`request_id`、`library` 和 `barcode`。目标是唯一的逻辑库 UUID 或未划分物理库序列号。网关按实际范围检查 `intake`，返回物理库、逻辑库、原放入代次、源槽和按条码索引的 `source_proofs`，不认领槽位。已知物理库时也可向 `/libraries/{serial}/admin/tapes/{barcode}/intake/prepare?management_domain={uuid}` 发送同样的正文。SDK 用 `prepare_intake` 取得 `PreparedIntake`，保存后调用 `submit_intake`。同一主体重试沿用原代次。
- `POST /libraries/{serial}/admin/tapes/{barcode}/intake` 接收 `version=2`、`operation`（准备时的 `request_id`）、`management_domain`、`source_proofs`、`logical_library` 和 `deposit_generation`。旧版 `request_id` 请求仅可重放已受理的操作，未受理时返回 409，须重新确认后以新 ID 准备。正常放入使用已确认 `pending_claim` 的 `door_id`，同槽换带使用核对回执中的新放入代次。缺少代次返回 400，代次失效返回 409，均不认领。已知旧带只回原库。优先最近的合格存储槽，否则选本库地址最小的合格空槽。首次入库要求离线布局申请已提供 `history_manifest`，每项包含 `barcode`、`logical_library` 和 `home`。清单须覆盖库外已知归属，空数组表示经审核没有这类历史。服务同时登记盘点确认的库内介质。库外历史的 `home` 只表示最近地址，可重复。首次入库按地址升序选择无活动占用的合格空槽，保留未分池状态。
- 仅受控布局支持单盘收回接口 `POST /libraries/{serial}/admin/tapes/{barcode}/return`。按 `request_id`、`logical_library` 和 `handoff_generation` 收回仍在共享槽的原交接。可选的 `pool` UUID 随原请求持久化。等槽及等槽结束回执的 `pool` 返回原请求指定的池，未指定时为 `null`。按收回文件取消时，SDK 在发送取消前和收到取消回执后分别核对原请求池。旧网关缺少此字段时仅兼容未指定池的文件。归属缺失、与指定池不符或恢复时改池均拒绝。入库与收回均可通过 `GET /libraries/{serial}/admin/ie-intakes/{operation}?management_domain={uuid}` 查询。已认证客户端可直接跟随回执的 `status_url`，包括等槽期间。

同一次放入或受控交接只能由一笔请求认领。原请求重试返回原回执。首次受理按来源槽核对完整批次等待索引及在途认领，已有占用或同一物理库的等待索引无法证明来源互斥时拒绝新的收回项并返回 `source_busy`。其他物理库的收回项独立受理。核权期间若单盘等待认领已派发，服务端核对原绑定后返回该任务的当前回执。单盘入库、单盘收回与批量 MOVE 受控收回共用物理库的受理序号，争用存储槽时按序调度当前符合条件的项。序号可能不连续，不能据此推算剩余等待时间。

等槽期间，若当前执行者尚无有效盘点结果，整库在位采样标记暂时失效，或同槽同码缺少在位代次，单盘入库、单盘收回和批量受控收回均保留原认领与排队序号，等待刷新。原期限不延长。刷新后仍须核对原交接或放入代次、在位代次及归属，不能仅凭同槽同码继续执行。受控批次尚未派发时，换主本身不终止原交接，派发使用通过上述核验的当前执行者。原逻辑库出现对账冲突时，无论介质是否分池，已排队的出库、入库与收回项都保留原序号和期限，调度继续检查后续项。出库与收回在批次准备或首次受理时发现该冲突，仅拒绝受影响项并返回 `logical_inventory_blocked`。

出库、入库或收回已经派发，且在写入 MOVE 意图前复核发现原逻辑库对账冲突时，停止发令并按原操作清理。已取得站锁时，须确认原锁释放后才能结束任务。已有 MOVE 意图的项仍按原命令核对。

批量受控收回派发时使用原 `item_id` 作为归槽操作 ID。若同一物理库已有该 ID 的归槽任务或等待记录（含终态），仅该批次项以 `operation_id_conflict` 拒绝。原操作的回执和重放语义保持不变。

升级前暂停新受理，排空或取消单盘与批次等待项，统一升级所有受理和执行节点后再恢复。旧版两套计数器不能还原跨队列先后，禁止混用新旧写入节点。新版从两者最大值继续分配，保留旧记录与回执。若有遗留项，无序号单盘先按源地址排序，其余按原序号排序，同号时单盘优先。

单盘入库与收回在等槽时保存完整磁带归属，包括池、卷、修订号或明确的未分池状态。选槽准入和 MOVE 发令前均须与原值一致。重放原请求不会更新归属。旧等待记录仍可查询、取消，缺少原归属证据时调度器终止认领（`claim_ended`），不发令。新增原归属字段为可选结构，明确未分池的记录与旧版缺字段记录分别表示；旧版无法读取带新字段的记录，统一升级所有读写节点后再恢复受理。核对原带和当前归属后用新请求 ID 重新申请。

共享出库、收回和入库的 MOVE MEDIUM 收到明确拒绝后，原批次项或单盘任务查询增加可选的 `move_response`。其中 `stage` 为 `export`、`return` 或 `intake`，`command` 是原命令 UUID，`issuer` 标识发令节点和轮次。经确认的当前 CHECK CONDITION 的 `response` 保留 `status`、`sense_key`、`asc`、`ascq` 和全部收到的 `sense_bytes`。BUSY（0x08）、RESERVATION CONFLICT（0x18）和 TASK SET FULL（0x28）的 `response` 仅含 `status` 和 `raw`，预留冲突仍关闭原轮次。旧版无法读取仅含这两个字段的回执，须统一升级后再发令。SG_IO 的 `response.raw` 同时保留该次完成头的状态、残差和 sense 等诊断字段，其他传输无法提供时为 `null`。

驱动器归槽已准备机械计划但尚未提交 UNLOAD 意图时，批次取消与 UNLOAD 意图在原任务上互斥。取消先提交会保留装载和原 home 凭证，移除原任务的队列项和机械占用。UNLOAD 意图先提交则继续核对，未取得退带证明时显示 `outcome_unconfirmed`，已证明退带且正常等候 MOVE 时显示 `dispatching`。已有退带证明的归槽继续沿用原证明。

升级时暂停批次取消，统一升级读取管理任务和 home 的节点后再恢复。新版允许驱动器归槽的 `cancelled` 回执保留 `prepared` 计划，供 home 引用。旧节点会拒绝读取这种回执，写入后不可直接回退旧版。

驱动器归槽准备时按驱动器实际归属核权，同次库存中原 home 已占用时返回 `home_unavailable`。准备、首次受理、派发以及 UNLOAD、MOVE 意图和发令前均核对原实物 UUID、条码双向历史和争议状态。尚无双向映射时沿用原装载证明，不在准备时创建映射。准备时身份不符返回 `identity_unverified`。指定逻辑库直出仅在驱动器属于该授权库时提示 `source_in_drive`。

原逻辑库对账冲突时，准备及首次受理按项返回 `logical_inventory_blocked`，尚未派发的等待项保留原序号和期限并让后续项继续调度。已派发但未记录命令意图的子任务遇到冲突或身份失效时按未执行结清。已记录意图的任务仍须按原命令和实际装载证据核对。

UNLOAD 已确认、尚无 MOVE 意图时发现身份失效或对账冲突，禁止发令。机械手复核原实物、装载代次、两端位置与设备执行权，结清事务核验原任务、驱动器状态、池归属、资源与预约。对账封锁期间还须核对驱动器与 home 的原逻辑库及原修订号。证据完整时记录 `unloaded_not_returned`，介质留在驱动器，保留原 home。该路径不恢复读会话。证据不全时保留原占用等待核对。

归槽路径新增可选 `identity_revision`，缺失按无修订读取。有历史修订且旧凭证没有固定该修订时，未发令任务需重新准备。旧节点无法读取含该字段的记录，须统一升级，禁止混跑或直接降级。

驱动器归槽在原任务和批次项的 `drive_responses.unloading`、`drive_responses.moving` 分别返回 UNLOAD、MOVE 明确拒绝的 `command`、`issuer` 和 `response`，字段含义同上。归槽绑定随原命令准入保存命令和发令轮次，允许接管或任务结清后补报原响应，不改写终态。未结清时保留预约，缺少回执不允许重发。启用前排空或核对旧归槽任务，统一升级后再发令。旧绑定缺少命令记录时不补造证据，旧节点无法读取新绑定，不可混跑或直接降级。

回执与原发令阶段绑定，写回超时只重试保存证据。设备拒绝不能单独证明原操作已终止或介质未移动，批次项保持 `outcome_unconfirmed`，单盘任务保持 `moving`，保留站锁和预约，禁止据此重发。延迟或截断的 sense 不作为明确拒绝。若进程在持久化前中断，缺少该字段也不能证明未发令。旧记录无需补写，启用前须统一升级处理这些记录的节点。

未划分逻辑库的物理库在 intake 和 return 请求中用 `physical_library` 指定路径中的原序列号，省略 `logical_library`。已划分时只传 `logical_library`。获授权的 SDK 调用者在前一种情况下向 `request_intake` 或 `return_shared_move_home` 传 `None`，CLI 入库使用 `-l SERIAL --deposit-generation UUID`。

CLI 的 MOVE 草稿最多 4608 字节，可容纳 32 个全部需要 JSON 转义的 64 字节条码和完整库、池范围。旧版 CLI 无法恢复超过 4096 字节的草稿，须使用升级后的客户端继续原请求。

草稿恢复使用 `POST /admin/move-batches/recover` 或 `POST /admin/ie-intakes/recover`，正文与原准备请求相同。网关仅返回当前主体在原管理域的原准备结果，恢复缺少绑定时返回 409。旧网关缺少恢复路径时可能返回 404 或 405，客户端不会回退到重新准备。客户端保留草稿。操作员核实原请求状态及介质后，才能另建请求文件。网关代理也应转发两个恢复路径。首次准备只发送一次，在回包丢失时用原文件恢复。

入库准备或申请时，当前 namespace 内已确认出库的原归属库仍可用、历史与现有分配一致且申请目标不同，网关返回 HTTP 409 `intake_library_mismatch`。此时不预约目标、不发起移动。身份或归属有冲突时仍需核对。

共享命令中 `--library`、`--pool`、`--management-domain` 各至多指定一次，跨命令层级重复同样拒绝。取带、放带、核对取空和入库不接受 `--pool`。

CLI 使用 `tape pickup`、`tape deposit`、`tape inspect-remove` 和 `tape intake`，指定 `--management-domain`、认证网关和原 `--request FILE`。MOVE 与入库可省略文件名，默认使用 `move-<UUID>.json` 或 `intake-<UUID>.json`。自动准备前独占写入草稿 `FILE`，准备成功后原子替换同一文件并同步父目录才提交。恢复时使用 `--request FILE`。若已读到准备凭证，仍须在提交前同步父目录，失败时保留原文件并停止。已划分逻辑库时也可手工指定 `-l UUID --physical-library SERIAL --deposit-generation UUID`。手工参数只用于核对准备结果。SDK 的 `request_intake` 仅用于重放旧请求。原文件缺少代次时须先查原操作，确认未受理并重新核实实物后才能创建新请求。

两种布局均可用 `tape move BARCODE -L homeslot` 通过 MOVE 批次收回原交接。`robot_only` 仅支持批次，单盘也不传 `--handoff-generation`。仅受控布局可附加 `--handoff-generation UUID`，按指定代次走单盘收回接口。

单盘收回、旧带重新入库或首次入库缺少可分配的存储槽时，返回 `waiting_resource` 和空目标，按放入槽独占认领。FDB 按受理先后分配 `queue_order`，依次检查并跳过资源未就绪的认领。升级前没有序号的认领排在最前，按原槽地址排序。每个物理库最多 256 个入库等待项，期限为 900 秒。执行者恢复时先检查期限，过期项标记为 `expired` 并释放认领，保留原放入记录。批次等待和入库等待的期限检查使用独立的分页事务，即使机械手正执行其他任务也继续检查。异常队列记录保留原证据并告警，其他正常等待项仍可结清；设备执行权和管理域校验失败时保留原任务。调度跳过损坏或异域的未执行等待索引，保留原占用；超过有界扫描容量时暂停相应队列。交还、认领及取带互斥仍按完整等待索引核对。原认领不占机械手。等待中的请求轮到准入时才查询可分配目标，同次轮询复用库存读版本并逐项检查新鲜度；已有固定目标的原任务只复核该目标及相关归属、预约证明，目标不可用时保留原任务等待。用 `POST /libraries/{serial}/admin/ie-intakes/{operation}/cancel?management_domain={uuid}` 取消仍在等待的认领。原操作者须同时具有对应操作的权限（收回用 `move`，入库用 `intake`）和 `cancel_intake`，两者均按原物理库和目标逻辑库授权。CLI 使用 `tape intake --request FILE --cancel`。入库文件通过 SDK 的 `cancel_intake_checkpoint` 先查询原认领，核对操作、物理库、逻辑库、条码、放入代次、源槽和空目标，仅在 `waiting_resource` 时发送取消。旧文件未记录源槽时沿用查询到的源槽。取消回执须保持相同绑定且阶段为 `cancelled`、`expired` 或 `claim_ended`，否则结果不确定。SDK 的 `cancel_ie_intake` 只按操作 ID 发送取消。取消与选定目标在同一认领记录上互斥。已选择目标时返回 409，不释放在途资源。

首次入库和旧带重新入库在等槽时取消或过期，原请求仍返回 `cancelled` 或 `expired`。只有当前执行者的有效盘点能证明原放入的布局、源槽、条码和在位代次仍匹配，且实物身份无矛盾时，才可用新请求认领同一代次。证据不足时，物理库视图保留原放入代次，显示 `needs_reconciliation` 和 `case_id`。后续盘点即使出现同码带也不会自动解除隔离。

首次入库还需要授权服务处理 `attest_new_ie_medium`。受理前和锁站后各查一次，唯一的 scope 包含 `library_serial`、`logical_library`、`request_id`、`barcode`、`deposit_generation` 和 `media_identity`。仅当独立的发放和交接记录能证明该实物的标签来源、发放范围内标签未复用、无其他历史归属或换标争议时才允许。FDB 记录实物 UUID 与物理库、条码的双向绑定。遇到冲突时停止，不自动改绑。授权服务必须先支持此动作。

门周期处于 `issued` 但查不到事件时，服务不会补发开门。支持撤销的控制器须在原门代次未变时原子阻止迟到开门，并证明原操作未执行。核实后返回 `refused` 和 `door_not_opened`。缺少证明时保留原操作与占用。

## 身份与历史核对

`POST /libraries/{serial}/admin/shared-ie/media-history?management_domain={uuid}` 先核验物理库的 `review_ie_history`，再以包含 `library_serial` 和完整 `request` 的单个 scope 核验 `attest_ie_history`。授权方须核对实物、发放及归属证据，确认涉及的新旧标签及逻辑库均获授权。请求包含 `request_id`、一次性 `evidence_id`、`media_identity`、`barcode`、`action`。首次核对省略 `expected_revision`，以后传入上次回执的 `revision`。原请求可重放。

- `dispute` 冻结本次标签和实物的归属发布，允许在入库意图提交后登记。发令前发现争议时停止。意图已提交时保留原任务，待独立核验。
- `confirm` 须引用原争议修订并使用新证据，确认原身份无误后解除冻结。仍需核对原 MOVE 的实际结果。
- `backfill` 另传 `history`，结构同历史清单的一项。只允许在库存、原池、逻辑归属和历史地址范围校验通过时补录，不覆盖既有归属。
- `relabel` 另传 `new_barcode`，仅允许无在途任务、无池和其他 home 绑定、原标签已离库的新旧码交接。旧码永久停用，保留原逻辑库、历史与 home。存在冲突先登记争议，禁止用换标改变归属。

## 原命令核对与升级

受控站将锁定、解锁命令 UUID 和执行代次写入原任务。设备须按原操作确认命令已终止并返回原锁令牌。站点连续性凭证单独核对。缺少有效门版本、独立介质身份或完整的门周期证据时，不得据条码释放交接。

发令前失败时，原执行进程可在失权后补报未发令证明。当前执行者核实原预约、地址图与源带后才能清理。已提交给设备或提交结果不明时，保留原任务，不重发。若进程在证明写回前退出，不能仅凭源带在位推断命令未执行。纯机械设备缺少独立终止证据时须维持待核对。

同一机械手执行代次内，旧盘点不能覆盖新盘点。时间戳相同时，只有库存内容、实物身份和位置证明均与当前记录一致才可重试。命令结束后若原证明已失效，须重新盘点。时钟回拨时，待采样时间超过最近一次已发布的时间再提交。

驱动器归槽时，若接管后才收到原 UNLOAD 的未发令证明，当前执行者须核对原装载、标签并恢复卷会话，持久化恢复进度（`restored`）并完成核验后才可释放占用。若已退带且已证明 MOVE 未发出，归槽可凭原退带回执（`parked_unload`）和当前装载证明继续，不重复退带，也不恢复读权限。

单盘入库和收回的 SDK 提交回执须匹配操作 ID、物理库、逻辑库、条码及放入或交接代次。源槽须为有效元素地址，已准备的入库还须匹配准备时的源槽。等槽和等槽结束回执的目标须为 `null`，进入执行阶段后须有与源槽不同的有效目标。旧入库文件和收回文件没有源槽，取消时 SDK 先查询并核验源槽，核验失败不提交取消，取消回执须与查询的源槽一致。

对 MOVE、站门、入库、收回及取消的有副作用请求，SDK 在超时、网关 5xx 或回执身份无法核验时返回 `Indeterminate`。使用原批次、批次项或操作 ID 查询状态，保留原请求文件。单盘原交接等槽时可直接用 `tape intake --request move-return-<代次>.json --cancel` 取消，不能把收回文件作为新入库申请。

新任务可携带站锁记录、取带身份、出库历史修订和驱动器归槽未发令证明。升级前须核实没有未结清的门周期或机械任务，统一升级处理同一物理库的节点，避免旧版拒绝新字段。禁止为升级清除原预约。

## 人工结清

### 入库或共享收回的 MOVE 回执丢失

受控入向任务进入 `moving` 后，当前执行者首次轮询立即核验。若仍未到位，同一任务和命令在本次盘点结束至少一秒后再核验。期间仍查询 FDB，保留机械手占用。接管、切换阶段或收到未发令证明后立即按新状态处理，不复用上次设备证据。

调用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。正文包含新核对 `request_id`、原入向任务 `operation`、原放入或交接代次 `original_generation`、原 MOVE 的 `command`、独立证明 `evidence_id` 和 `outcome`。支持 `inbound_arrived` 与 `inbound_not_executed`。

管理员须有 `reconcile_shared_ie` 权限。服务另以 `attest_ie_inbound` 查询独立控制器证据。单个 scope 包含 `request`、`library_serial`、`namespace`、`layout`、`logical_library`、`original_owner`、`changer`、`observed_at`、`media_identity`、`placement`、`plan` 和 `lock`。只有确认原发令者已隔离、原命令终止、原站锁已安全释放且无迟到副作用，才允许结清。到位要求原实物在原目标且源空。原执行者补报 MOVE 未发令后，自动核验、人工预览和提交均不得按到位结清。未执行要求独立未执行证明、原槽实物连续在位且目标空。服务提交前再次比较完整证据，按原任务保存成功或拒绝回执，不补发 MOVE。证据不可用时保持原任务待核对。


### 受控取空后的原交接

调用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。正文包含 `request_id`、`case_id`、`address`、`original_generation` 和 `removal_id`。其中 `removal_id` 是受控取空返回的 `door_id`。授权动作是 `reconcile_shared_ie`，范围是整个物理库。

仅当原门日志证明取出的是原交接或放入的实物，且当前机械手盘点确认同一空槽代次时，服务才结清并释放原预约。响应中的 `status` 为 `picked_up` 或 `deposit_removed`。同一操作者携带相同原参数重放可取得原回执。设备证据缺失、同码换带、重放改参或空槽代次改变时保留原占用。

**已到位后受控取带时发生重插。** 门任务仍为 `needs_reconciliation`，保留原预约。管理员沿用上述接口和权限，`removal_id` 填原取带门周期 ID，`original_generation` 填原出库交接代次，另须显式提供 `"outcome":"picked_up_and_deposited"`。省略该字段仅核对取空。核对既有取放事实不授权再次开门或入库。

仅支持控制器在原门周期完整记录同槽先取出原带、再放入不同条码和不同 UUID 的数据带，关门盘点的身份与事件相符，在位代次已改变且与独立读取一致。服务按物理库和隔离 ID 另存取放证据（键类型 `0x1e`）。提交时要求原预约、布局、控制器执行者和关门盘点版本仍有效，原源为空且无原带留库迹象。取走结清时核对储存槽、驱动器和全部 I/E 槽已报告的 UUID。原 UUID 即使改码也不能仍在库内，新放入的 UUID 也不能在其他位置出现。符合条件时同一事务结清旧交接、登记新待认领记录，返回 `status=picked_up_and_deposited` 和 `deposit_generation`（原门周期 ID）。原槽已复用、库存已刷新、外部交还或证据不足时继续隔离。旧版没有保存双事件证据的案件无法补推。旧取空回执编码不变。旧节点无法解析带 `outcome` 的请求及回执，统一升级读写节点后再启用此结论。

发放门许可时，服务在原任务和机械 gate 的可选字段 `before` 保存锁域内逐槽 SHA-256 摘要，覆盖元素地址、空满、条码、介质类型、实物身份、来源、归位槽及在位代次。关门后即使控制器声明事件完整，未报告的邻槽变化也会生成或保留核对 ID，原占用继续生效，门任务转为 `needs_reconciliation`。目标槽有独立证据时仍按实际结果记账。

升级时先排空门任务并统一升级读写这些记录的节点，再恢复开门。新版可读取旧记录。接管缺少摘要的旧版已发许可时，无法确认连续性的邻槽按待核对处理。旧版不识别新字段，写入新版记录后不能直接降级或混跑。

已确认关门且盘点范围完整时，I/E 满槽无码或与其他占用元素重码会使原门任务转为 `needs_reconciliation`。服务按原门任务和异常槽地址保存独立证据，按核对 ID 保存该槽最新摘要（共享 I/E 键类型 `0x1d`，后缀分别为 18 和 16 字节）。原预约和受影响槽的隔离继续生效，机械 gate 解除，异常盘点不发布。仍须在隔离邻槽后逐一处理全库 I/E 槽报告的实物 UUID 冲突，包括条码正常的邻槽。管理员可凭异常槽的 `case_id` 重新申请受控取空。门许可须重新鉴权并核对完整锁域、原槽摘要和当前执行权。取空后须有完整严格盘点及匹配的设备证据才可进入后续核对。若多个异常同时存在，仍有异常的周期不生成取空证明。已有预约且无法证明原实物时继续隔离。

**升级边界。** 上述异常关门结清时，机械手库存由版本 2 标为版本 3。原快照及通知投影保留，但位置证明撤销。版本 3 不得用于业务准入，须经新的完整严格盘点恢复。旧节点拒读版本 3。开启现场入口前须排空门任务并统一升级。

控制器报告无事件时，只有目标槽开关门前后摘要一致、关门盘点的在位代次与单独读取的代次均存在且一致，且符合原交接绑定（如有）时，才能确认目标槽未变。缺少原摘要、代次缺失或证据冲突时，已确认关门的任务以 `needs_reconciliation` 结束并释放机械 gate，保留槽位隔离、原预约及原证据，不产生核空证明。

无交接、无放入记录的隔离槽也可申请受控取空。空槽须完成一次无变化的受控门周期，再用 `case_id` 作为 `original_generation` 提交核对。当前空槽代次匹配时返回 `unclaimed_slot_empty`。若原取空事件缺少实物身份或空槽代次，或当前空槽代次已确认与原取空或核空证明不同，只有无交接、无放入、无拾取占用且尚无有效取空证明的案件可用原核对 ID 和新请求 ID 再次受控核空。已有证明但当前代次不明时不能重核。重核成功时按原门周期 ID 单独保存旧隔离证据，保留原回执，结清时只认可最新核空周期 ID 和对应证明。该入口不能解除已有交接或放入预约。

相邻槽开门导致原交接隔离时，使用 `POST /libraries/{serial}/admin/ie-reconciliations/{case_id}/restore-pickup?management_domain={uuid}`，正文包含 `request_id` 和 `original_generation`。只有当前设备的逐槽代次仍能证明介质在原槽连续在位，且盘点提供的实物 UUID 与原交接身份没有冲突时才恢复 `awaiting_pickup`。机械手库存发布时，若邻槽隔离中的待取介质与原交接的实物 UUID 明确矛盾，同一事务将首次冲突的 UUID 写入隔离记录的 `pickup_identity_conflict` 并撤销恢复许可，保留原命令和预约。即使当时未申请恢复，后续同代次盘点缺少 UUID 或再次匹配也不能恢复。单纯缺少 UUID 不构成冲突。整库交还造成的隔离及已开始受控取空的案件继续保留原隔离。

### 到位回执前的原交接取放

拥有 `inspect_shared_ie` 权限的管理员可在 `GET /libraries/{serial}/admin/shared-ie?management_domain={uuid}` 的 `slots[].reservation` 中读取出库搬运中的 `command`。核对时同时匹配槽地址、原交接代次和命令 UUID。命令 ID 仅用于关联证据，仍需独立控制器见证。

沿用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。此请求包含 `request_id`、`address`、`original_generation`、原 MOVE 的 `command`、独立控制器的 `evidence_id` 和 `outcome`。`outcome` 为 `picked_up` 或 `picked_up_and_deposited`，分别对应目标槽当前为空或已有可区分的新实物。

服务先核对物理库的 `reconcile_shared_ie` 权限，再使用 `attest_shared_ie_export_pickup` 核验独立控制器记录。后一动作的单个 scope 包含物理库、逻辑库、namespace、共享布局代次、原执行者、原计划、原实物身份、原请求和当前库存证据。授权服务须证明原 MOVE 已终止、原实物到达原目标后被取走、实际锁域已关闭并且原锁已安全清理。若有新带，还须核对独立放入事件、新实物身份及当前在位代次。授权服务无法证明事件连续性时返回拒绝。

提交时再次核对原预约、命令、当前执行者及库存版本。储存槽、驱动器和全部 I/E 槽报告的 UUID 中不得再有原实物，新放入的实物 UUID 只能出现在原目标槽。在同一 FDB 事务保存原批次成功和原带取走回执、释放原机械 gate，并在同槽登记新带及新放入代次。新带沿用显式认领与入库。若新实物沿用了旧条码，回执另含 `case_id`，认领保持隔离直至身份复核。同一操作者重放原请求可查回原结清回执。

### 旧版驱动器直出

调用 `POST /libraries/{serial}/admin/legacy-drive-exports/{operation}/reconciliation?management_domain={uuid}`。正文包含 `request_id`、原任务的 `epoch`、独立设备证据的 `evidence_id` 和 `outcome`。现有两种结果。

- `unloaded_not_exported` 要求原卸载已结清、原实物仍在原驱动器且目标 I/E 为空。若已提交原 MOVE 意图，独立设备证据必须确认命令已终止且没有搬运。原任务保留卸载检查点，回执明确记录已退带、未出库。
- `exported` 要求存在原 MOVE 意图，设备证据确认原实物到达原独占目标，原驱动器为空。服务在原任务保存已出库回执。

服务先查询物理库的 `reconcile_shared_ie` 权限，然后调用 `attest_legacy_drive_export`。后一动作的单个 scope 包含 `library_serial`、`namespace`、`logical_library`、`epoch`、`operation`、`fingerprint`、`evidence_id`、`outcome`、`plan`、`changer`、`drive`、`inventory_observed_at`、`unload_command` 和 `move_command`。授权服务只有在核对独立设备证据、确认旧发令者已被隔离、命令已终止且原实物连续时才返回允许。设备证据与任一字段无法对应时返回拒绝。核验库存或 owner 在授权后改变时需按原请求重新核验。服务在同一 FDB 事务保存证据、原操作回执和资源释放记录。整个过程不重新发出 UNLOAD 或 MOVE。

## 整库交还清单

`POST /libraries/{serial}/admin/shared-ie/handoff-manifests?management_domain={uuid}` 接收 `release`、`layout_generation` 和 `slots`。其中 `slots` 映射物理地址到原交接或放入代次。用 `handoff_shared_ie` 校验物理库管理权限。服务逐槽冻结原交接、放入实物、隔离记录和等槽认领。清单重放和交还均比较完整快照，即使同代次取消后重新认领也要重新准备。

单盘收回、批次收回与人工取带（含隔离槽受控取空）按同一来源槽互斥。批次认领快照包含原批次和项目 ID、管理域、主体、排队顺序、期限及原收回任务。交还冻结后不可取消这些等待项。重新接管时单盘认领标记为 `claim_ended`，批次项按原 ID 结清为 `rejected`，原因为 `original_handoff_ended`，重试原请求可查回。设备命令或门周期仍在途时保留原执行权。重新取得后隔离清单内的原占用，当前库存中的同槽同码不会恢复外部控制前的连续性。

邻槽开门隔离时，服务在 FDB 隔离记录中用 `pickup_restore` 明确标记恢复许可。整库重新取得时保留原命令及隔离证据，将许可改为已撤销并记录交还 ID。旧隔离记录只有原命令时无法排除期间发生过交还，升级后保留隔离，仅可按原受控取空流程核对。旧节点不能读取带新字段的记录，须统一升级。

清单请求格式不变。新写入的 FDB 清单带有 `batch_claims`、`quarantine_details` 和 `closed_slot_details` 标记，逐槽记录按需保存 `batch_claim` 和完整的 `quarantine` 隔离记录以及 `closed_slot` 最新异常槽证据（`0x1d`）。同案再次异常关门更新证据会使旧清单失效。同一案件的取空证明、身份冲突或恢复许可改变也会使原清单失效。旧程序无法解析新清单，启用前须统一升级管理节点和执行节点。缺少 `batch_claims`、涉及隔离案件但缺少 `quarantine_details` 或涉及异常槽证据但缺少 `closed_slot_details` 的旧清单仅可在已提交的原交还或接管期间沿用，仍核验已有证据。未提交交还时须以新 `release` 重新准备。

交还进入 `releasing` 时撤销尚未消费的门许可，并冻结新搬运和新许可。已消费或可能在途的许可须先按原门操作 ID 结清。即使门已关闭，冻结仍然有效。尚未准备清单时，原门周期结清后可以在设备排空封存前用同一 `release` 补交清单。

**已准备清单后又消费了开门许可。** 若交还冻结时门许可仍为 `issued`，旧清单暂停生效。原操作者核对门周期结果和最终库存后，向同一路径再次提交原 `release`、原 `layout_generation` 和完整的最终 `slots`，并将 `settled_door` 设为原门操作 UUID。无原交接或放入记录的隔离槽使用 `case_id`。即使槽位未变，也须再次明确授权。服务保留原清单与逐槽证据，单独保存最终快照。回执包含 `settled_door`，按相同参数重试可查回。缺少原门结清证明、换操作者或清单与现场记录不符时，继续冻结并保留设备执行权。

普通清单省略 `settled_door`。新版可读既有记录。旧版不识别新增门操作字段和再次授权的快照，所有节点须同步升级，写入新格式后禁止直接降级。

## 外部网关的连接和操作者身份

- 网关将共享 I/E 请求转发至目标 `ltfsd` 的专用 Unix socket。部署在各服务节点配置允许的网关 UID 和 socket 目录权限。`ltfsd` 用 `SO_PEERCRED` 验证对端 UID，通过验证后才读取 HTTP 请求和网关注入的操作者身份。UID 不符时直接关闭连接。
- 网关删除客户端提供的 `x-tapers-principal`，完成认证后重新设置且只发送一个值。值为身份提供方分配的稳定 UUID，用户改名、客户端换节点及重复请求均沿用同一 UUID。身份头缺失、重复或格式无效时拒绝。普通 TCP 监听收到的该请求头没有授权效力。
- FDB 的管理域标识约束请求可在哪个集群执行。网关注入的操作者 UUID 用于鉴权、审计和幂等键，原请求仍需携带其管理域。来自其他管理域的请求在读取原结果或新增预约前拒绝。

## 外部网关的授权查询

`ltfsd` 通过部署提供的受信授权服务，以操作者 UUID、管理域、操作和精确资源范围查询当前权限。只有明确允许才执行本次操作。受理时还须保存原操作者和请求范围，后台执行者在提交每个新设备命令意图前重新查询当前权限。

授权服务通过单独配置的 Unix socket 提供 `POST /v1/authorize`，双方核对对端 UID。每个请求的 `scopes` 列出本次决策的全部资源。以下是后续取带入口的授权请求示例，范围覆盖开门可触及的两个槽。

```json
{
  "version": 1,
  "check_id": "37fdb32a-22b4-4958-a205-b321f2ec361e",
  "principal": "6fdd01ea-253b-4cec-96a0-4ae09ca9ae31",
  "management_domain": "8b9a0898-21ba-4262-8a68-ec17fd30016a",
  "action": "pickup",
  "scopes": [{"library_serial": "SERIAL", "lock_domain": "station-1", "ie_slots": [101, 102]}]
}
```

决策使用 HTTP 200 和 JSON `{"version":1,"check_id":"37fdb32a-22b4-4958-a205-b321f2ec361e","allow":true}`，`check_id` 必须与本次查询一致。`allow` 为 `false` 时拒绝整次查询。服务故障、失去连接和不完整的响应返回依赖不可用。`ltfsd` 对缺少有效认证的请求返回 401，对认证有效但未获允许的请求返回 403，对无法取得决策的请求返回 503。

| 操作 | 查询范围 |
| --- | --- |
| MOVE、intake | 每盘介质的物理库、逻辑库及所需操作。跨库批次逐盘校验。 |
| 批次查询、取消 | 查询原任务涉及的可见范围；取消还需对应的取消权限。整批操作要求覆盖所有项，逐项接口按本项授权。 |
| pickup、deposit、inspect-remove | 物理库、实际锁域及开门可触及的全部槽。 |
| 核对、共享配置 | 物理库和所涉及的槽或锁域，使用各自的管理权限。 |

网关和授权服务均不得把客户端提供的范围当作已授权范围。`ltfsd` 从 FDB 记录和有效设备布局确定实际范围，再提交授权查询。原任务权限被撤销后，当前持有设备执行权的节点仍负责原任务取证及必要的安全清理，清理只可处理原操作明确持有的资源。

## 节点切换和验收

所有节点须使用同一种认证模式。外部模式还须通过同一授权服务验收。请求改投另一节点时沿用原管理域、原操作者和原请求 ID。节点间转发必须通过同等受信连接传播已核实的操作者身份。普通管理接口应拒绝对共享资源创建缺少原操作者身份的工作。

上线前验证伪造身份头、连接 UID 不符、目标槽越权、批次部分越权、开门前撤权、服务不可用、跨管理域重放和节点切换。检查原预约、回执和设备命令计数，证明拒绝不会取得或释放设备资源。
