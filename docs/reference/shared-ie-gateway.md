# 共享 I/E 认证网关对接契约

> 所有共享 I/E 布局在介质确认到达 I/E 后释放存储源，保留条码和 I/E 交接。首次启用由在线盘点自动登记。开发阶段无双版本兼容、单独的路由升级命令或旧目录迁移。参见[动态归槽设计](../shared-ie-media-move.md)。

一套 HA 集群可直接使用 `ltfsd` 内置的本机管理入口。需要分用户授权或第三方证据核验的部署可选择外部网关。两种模式均须显式启用，普通 TCP 接口不接收共享管理权限。

## 单套集群的内置入口

在每个可写 owner 上用 `--shared-ie-gateway-config FILE` 指定以下 JSON。服务和客户端均以 root 运行，socket 放在 root 独占的运行目录中。

```json
{"listen":"/run/tape-rs/ie.sock","local_root":true}
```

监听路径占用时启动失败。首次取得监听路径后，同一 FDB 事务创建管理域和本机管理员两个 UUID。所有 HA 节点和重启实例复用这两个值。离线布局审核只读取已有身份，沿用这份配置。外部模式和内置模式不得混用或自动切换。备份和恢复时须保留目录中的 `shared-ie/domain/1` 和 `shared-ie/local-root/1`。不要删除这些键重新初始化。节点先取得设备文件锁和集群监听端口，再初始化身份。若后续 HTTP 或 S3 启动失败，排除端口或配置问题后按原模式重启。

服务以 Unix 对端 UID 0 认证本机管理员，拒绝注入 `x-tapers-principal`。管理员对集群内各库拥有相同操作权限，审计记录共用一个主体。内置策略逐次核对该主体和允许的操作，不能为新介质签发来源证明、核准历史证据或代替外部见证。需要这些证明的流程缺证即停。撤销本机登录权限不会撤销已受理的集群管理员任务。

`ltfsctl -e unix:/run/tape-rs/ie.sock` 自动发现管理域，SDK 可调用 `FdbClient::local_ie_domain()`。仅支持单个本机 socket，客户端也检查服务端 UID。HTTP 客户端先通过同一 socket 调用 `GET /admin/shared-ie/domain`，再沿用下述管理域字段和查询参数。重试仍须核对原请求中的域和参数。

启用入口不会变更布局、移带或打开站门。真实设备若无法证明站锁、连续在位和原门周期，受控操作仍拒绝。[IBM TS4300 SCSI 参考](https://www.ibm.com/support/pages/system/files/inline-files/%24FILE/SC27-4641-00_1.pdf) 描述的防移除、Full、IMPEX 和 Unit Attention 信号不足以单独充当跨接管的原操作凭证。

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

网关使用 `GET /libraries/{serial}/admin/shared-ie?management_domain={uuid}` 查询一个物理库。授权请求的 `action` 为 `inspect_shared_ie`，`scopes` 只包含该 `library_serial`。响应返回当前 namespace、布局代次和物理槽预约。尚未写入共享布局时，`layout_generation` 为 `null`，`slots` 为空。预约的 `outcome_unconfirmed` 表示曾提交命令意图但结果仍未确认。入向任务按原槽和代次覆盖待认领或待取状态。等槽时显示 `waiting_resource`，锁站显示 `dispatching`，已提交 MOVE 意图时显示 `outcome_unconfirmed` 及 `move_operation` 和 `command`，清理期间显示 `unlocking`。入库或收回已到位、原预约已消费时，仍按入向任务保留源槽的 `generation` 或 `handoff_generation` 和 `move_operation`，核实原站锁释放后才清除此显示。已隔离的占用显示 `needs_reconciliation`。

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

启用可信 Unix 网关后，当前机械手执行者按完整地址表自动登记物理库的全部 I/E 槽。同一物理库下的所有逻辑库共享这些槽，无需逐槽配置、分配逻辑库名单或为首次共享交还整库。内置入口首次登记采用 `robot_only: true`，启用前必须确保全程禁止人工取放。外部入口默认受控。若独占 I/E 中仍有带原生 home 的磁带，自动登记暂缓。先用原生 `homeslot` 归槽，再由完整盘点登记共享布局。后续盘点不会切换已有模式。查询返回 `robot_only`、`layout_generation` 及带 `shared: true` 的槽记录。登记包含满槽和不可用槽，实际选槽还需核验方向、状态、预约和隔离情况。

纯机械布局的共享槽只支持存储槽与共享 I/E 之间的原带往返。独立的驱动器归槽沿用原规则，仍禁止驱动器直出。使用 `tape move BARCODE -L ieslot` 暂存，再用 `tape move BARCODE -L homeslot` 收回。到位显示 `at_ie`，条码和 I/E 继续保留，原库保留一份回程容量。归槽复核原交接、最近地址、地址图、归属和空槽，归槽发令意图落库后原交接显示 `outcome_unconfirmed`，确认到位后释放。整库交还前须先收回所有暂存带。禁止取带、放带、人工入库及以门事件结清出库。

该模式依赖唯一条码、单一执行系统和现场隔离。缺少控制器代次时，系统核对当前执行者、布局、真实库存和上次归槽记录，无法识别两次盘点之间未经系统的同码替换。若无法保证隔离，请使用受控布局。发现异常须停用搬带并核对现场，禁止清预约后重试。

## 可选维护流程（切换作业模式或核验历史）

物理库管理员使用 `POST /libraries/{serial}/admin/shared-ie/layout-intents?management_domain={uuid}` 保存待核验的原布局申请。授权操作 `configure_shared_ie` 需要整个物理库的管理权限。携带 `history_manifest`（含空数组）时，申请及离线应用都要求额外的 `attest_ie_history_manifest` 见证。唯一的 scope 包含 `library_serial` 和规范化后的完整 `request`。见证方须核对整份历史清单的真实性、完整性和归属。内置入口仅支持省略该字段的普通布局变更。正文使用 JSON，`expected_generation` 填当前配置代次，尚未自动登记时填 `null`。`release` 绑定这次维护窗口的原整库交还 UUID。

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

已完成原整库交还并停止各 LTFS 服务和外部设备访问后，使用 `ltfsd --apply-shared-ie-layout-offline SERIAL`，同时传入 `--handoff-namespace`、`--shared-ie-layout-operation`、`--shared-ie-layout-authorization` 和 `--confirm-layout-commands-drained`。该模式沿用离线交还的进程锁、同伴离线检查、FDB 配置及多库设备配置。授权配置文件沿用本页的网关 JSON 格式。离线命令在盘点前和提交前核对原操作者的当前权限。仅外部模式需要授权服务。

离线模式读取完整设备库存，核对原地址布局、受影响槽位及设备预留。当前只接受可访问、已清空、进出方向均已确认的 I/E 槽。纯机械布局在重新授权后再读一次地址图和完整库存，要求两次一致。受控布局还要核对每个受影响槽的站锁可用状态和在位代次、完整的开门范围以及贯穿盘点和再次授权的门代次与库存代次。若无法取得证明，保留原申请和原布局，不触发锁站、开门或移动。发布在同一 FDB 事务保存布局、移除旧独占声明、保存原回执并提升活动路由格式版本。旧二进制会拒绝该版本。回放已发布的原申请查询原回执，仍会核对当前权限。真实设备上的受控取放还须通过独立的站锁、门事件及接管验收。

## 认证批量 MOVE

网关转发以下路径至专用 Unix 入口。调用方的连接认证沿用部署环境。网关校验操作者后注入本页约定的身份头。

- `POST /admin/move-batches/prepare` 接收 `management_domain`、`request_id`、`barcodes`、`location`、可选 `library` 和可选 `pool`。`library` 仅传一个物理库序列号或逻辑库 UUID。共享 MOVE 的 CLI 仅使用 `-l` 传入该范围。显式逻辑库无论是否命中条码都须通过授权。未登记或无权均返回 HTTP 403，不生成准备记录。驱动器的原 home 在准备时必须为空，派发前再次核对。支持从存储槽准备 `ieslot` 出库，也支持 `homeslot` 从驱动器归槽或从共享槽收回原交接。驱动器归槽凭证绑定原装载代次、驱动器、实物 UUID、身份修订和可信 home。缺少装载或在位证明时，已知归属的候选仍按原范围核权。可见的同码候选超过一个时返回 `source_ambiguous`，唯一候选缺证返回 `source_unverified`。原装载仍在时，身份有争议返回 `identity_unverified`，身份重新确认后旧凭证返回 `identity_revision_changed`。这两种情况均不允许旧凭证启动搬运。介质离开后重新装载，即使条码相同，旧凭证也会以 `original_drive_mount_ended` 结清。每批最多 32 项。响应包含稳定的 `batch_id`、按原顺序返回的 `item_id` 和 `source_proofs`。客户端在提交前保存这些字段与原请求。凭证有效期为 300 秒。
- `POST /admin/move-batches` 携带原请求及 `source_proofs` 受理。HTTP 202 返回持久批次及各盘独立状态。等槽期限为 900 秒，每个物理库最多保留 100 个等待项。移交普通 MOVE 后尚在排队的驱动器归槽仍计入限额，包括授权退避期间。其他操作占用机械 gate 时仍独立检查期限。受控批次收回在写入 MOVE 意图前到期时，解锁后返回 `queue_deadline_exceeded` 并保留原交接。到期后收到的取消不能覆盖已到期的收回项，先前已接受的取消仍按原回执清理。首次受理时，受控交接项缺少当前实物身份或在位代次时，单项报告 `original_handoff_unavailable`。逻辑库库存受阻的项报告 `logical_inventory_blocked`。已入队后缺证或逻辑库受阻时，保留原交接和期限，继续扫描其他项。相同请求重放查询原批次，除 `move` 外还须取得原范围的 `query_move` 授权。并发提交时按最终提交事务区分首次受理和重放。改参或改凭证返回 409。
- `GET /admin/move-batches/{batch_id}?management_domain={uuid}` 查询原批次。在路径追加 `/items/{item_id}` 查询单项。批次 `task show` 和 `task cancel` 拒绝显式 `-l`，用 `--item ITEM_ID` 限定单项。以 POST 调用相同路径的 `/cancel` 子路径取消仍在等待的项。取消和提交机械意图竞争同一 FDB 记录。锁站阶段接受取消后，状态仍为 `dispatching`，原因是 `cancel_requested`。原执行者不能再提交 MOVE。必要时先进入 `unlocking`，确认原锁已释放后才返回 `cancelled`。
- 受理及发令用 `move`，查询用 `query_move`，取消同时要求 `query_move` 和 `cancel_move`。授权服务根据已经解析的物理库及逻辑库核权。批次状态显示等待、执行、结果未知和解锁。出库成功保留原共享槽占用。
- 准备记录和受理记录按各自的批次键保存。超过 64 KiB 时，同一事务保存分块数量和最多四个 64 KiB 数据块。查询和重放在同一事务读取并校验完整记录。缺块时拒绝继续派发。
- 已装入驱动器的介质出库前按驱动器实际归属核权。授权范围匹配时返回 `source_in_drive`，须先归槽。受控出库准备时核对可用的实物身份，锁站后发现冲突且尚未写入 MOVE 意图时，按原锁凭证解除占用，保留身份争议。
- 归槽授权超时后，调度与查询都考虑本项退避和同库最近授权超时后的 5 秒让行期，额外让行最多持续到本项失败后 400 秒。期间返回 `waiting_resource` 和 `authorization_unavailable`。让行结束后若仍缺原证据，显示 `source_unavailable`。准备后首次提交归槽时缺少原装载证明，拒绝该项并返回 `source_unverified`，不占等待名额。已入队后暂缺同一证明则保留原项。原装载证据仍有效但驱动器或读写会话暂忙时，移交前后均为 `waiting_resource` 和 `drive_busy`。恢复派发后清除等待原因。移交普通 MOVE 后，若现场或 FDB 当前库存已证实原装载结束，仍在排队的子任务和等待名额一起结清，批次项为 `rejected` 和 `original_drive_mount_ended`。授权拒绝与原装载变化同时得到确认时，仍按原装载结束结清。
- 归槽移交前后，原槽暂不可用时显示 `waiting_resource / storage_unavailable`，原驱动器有带但条码不可读时显示 `waiting_resource / source_unavailable`。现场先发现时按原项退避。等待期间保留原顺序、目标和期限，恢复后继续原操作。
- 已取得机械占用的 `Prepared` 归槽尚未发出 UNLOAD。换带器缺少原代次、UUID、完整库存或未能确认数据带类型时显示 `dispatching / source_unavailable`，原槽不可用时原因为 `storage_unavailable`，授权服务暂不可用时为 `authorization_unavailable`。换带器在授权后盘点，复核失败或确认过期时必须按原命令重新确认。已发 MOVE 时即使目标 UUID 正确，只要原驱动器的空位证据不可信或缺少有效的位置证明，仍为 `outcome_unconfirmed`，只允许复盘原命令。
- 驱动器归槽只允许原执行者在持有执行权且原装载代次一致时证明未发令。UNLOAD 未发出且授权被拒绝时，保存原命令号，恢复驱动器状态并释放整库占用。初次或复核执行权后的 UUID 核验失败时，若仍能证明原代次和未发令，先持久化该证明。恢复身份后只结清拒绝。已完成 UNLOAD 后撤权时，保留原装载、退带检查点和整库占用，回执显示 `dispatching` 和 `authorization_revoked`。已暂存的 MOVE 另存未发令的命令号。授权恢复后复核介质和空目标再发 MOVE。驱动器在退带前后、接管时均须核对实物 UUID 和装载代次。换主后原退带已确认但新主尚未补证时，原退带记录保留 `settled=true`，另记 `recheck_required=true`。尚未发出 MOVE 时回执显示 `dispatching` 和 `identity_unverified`。对可能发出的原 MOVE 继续显示 `outcome_unconfirmed`，允许核实到位，禁止重发。已退带且源 UUID 缺失或冲突时停止归槽，复盘回执显示 `dispatching` 和 `identity_unverified`，保留既有未发令证明。最后一次代次或 UUID 检查失败且命令未交给传输层时，原执行者复核执行权和退带代次后记录 `move_not_issued`，恢复时跳过已完成的 UNLOAD。无法证明未发令时保留原意图等待核验。身份争议在最终检查拦截 UNLOAD 时，原执行者复核执行权、命令和装载代次后保存未发令证明。独立确认原任务后，原执行者重新核权并在发令前消费该证明。换主后仅允许按证明结束原任务，已分池的卷仍须恢复读写会话。接管者未能确认原 UNLOAD 结果时显示 `outcome_unconfirmed`，仅允许观察原命令结果。
- 驱动器内的黑名单分池卷返回 `rejected / tape_blacklisted`，不取得机械占用，在线与离线一致。预检或发令前原 home 缺证、冲突会阻止 UNLOAD。已提名的预检一旦判定失效，补证也不能覆盖原拒绝原因。只有已排空但未发令的 `unloading` 可保留原命令等待补证。等待期间同一执行者跳过重复授权和设备采样，补齐后重新授权并确认原命令。
- 已授权的批次和单项查询在归槽执行期间显示 `execution.phase`、`execution.unload.command` 和 `execution.unload.settled`。未发令证明和接管补证要求分别用 `unissued`、`recheck_required` 表示。MOVE 已有意图时显示 `execution.command`，已证实未发令时保留 `execution.unissued_move`。成功结清后从原结果恢复两个命令号和退带成功标志。不公开执行权、装载凭证或原始 sense。
- UNLOAD 完整当前 CHECK CONDITION 的 ILLEGAL REQUEST 记作 `device_rejected`。原命令拒绝已持久化但仍待核实原装载时显示 `dispatching`。核实原带仍在、驱动器就绪、执行权及会话有效后以 `rejected` 结清，`settled` 保持 false。未知结果不适用这条路径。离线分池卷换主时，只有已保存的原 UNLOAD 拒绝和匹配的卷 UUID 才允许在离线状态核实卷头。原装载代次、实物 UUID、身份修订、驱动器执行权、写会话和黑名单检查不变。结清不修改在线策略，不授权业务读取。
- UNLOAD 仍有未发令证明时，末次撤权优先于同一命令的临时等待。即使驱动器已经撤回本轮提名，也应显示 `dispatching / authorization_revoked`，核实后以 `rejected / drive_return_refused` 结清。仅换带器换主时，若未发令证明仍在但没有已保存的拒绝，返回 `dispatching / authorization_interrupted`，由驱动器按原证明核验并结清拒绝。已消费未发令证明的命令不接受迟到的撤权回写。
- 退带成功后，已证明 MOVE 未发出时，通用盘点诊断不能覆盖 `authorization_revoked`、`identity_unverified` 或 `move_not_issued`。只有原 MOVE 未发令证明而缺少具体原因时，返回 `dispatching / move_not_issued`。发出新 MOVE 意图后须按新命令核对结果。
- 派发检查超时且已证明 UNLOAD 未发出时，返回 `dispatching / unload_not_issued`。原执行者重新申请确认。已消费确认且未能保存证明时，接管者按结果未知核对原命令。
- 已提名的归槽进入拒绝流程后，在驱动器确认退出预检前显示 `dispatching / preflight_stopping`，确认退出后显示 `rejected`。身份争议返回 `identity_unverified`，修订已变返回 `identity_revision_changed`，原槽缺证、归属冲突和黑名单分别返回 `home_unverified`、`home_conflict` 和 `tape_blacklisted`，其他拒绝返回 `drive_return_refused`。未提名时可直接结清。停止事务固定拒绝原因，期间取消或解除争议都不能改写。换主后，新执行者隔离旧执行者并核实设备预留，即可确认退出已停止的预检，无需先开通业务读取。
- 归槽尚在 `Prepared` 且未进入拒绝流程时，整批和单项取消都返回 `dispatching / cancel_requested`，阻止写入退带意图。等待驱动器退出预检并核实原预约和新库存后转为 `cancelled`。确认原装载已结束时返回 `rejected / original_drive_mount_ended`。已提交 UNLOAD 意图的项仍按原命令结清。最终授权后换带器再次复核，仍未发令时原槽被占继续显示 `dispatching / storage_unavailable`，授权明确拒绝时只核验未发令证明并结清拒绝。
- 驱动器归槽子任务仅通过所属批次查询或取消。普通管理任务列表、分页游标、详情、通知和请求重放都不提供该子任务信息。普通取消接口无权取消子任务。
- 驱动器归槽在派发时检查同号管理任务及绑定。受控收回在派发事务中按最终 `item_id` 检查单盘任务和等槽认领。已有同号记录时保留原回执，仅拒绝冲突项，原因是 `operation_id_conflict`。批次收回通过批次接口查询。在途受控收回项返回实际子任务的 `operation`、`execution.phase` 和已有的 `execution.command`，不输出锁凭证。人工结清时将该项的 `handoff_generation` 填入 `original_generation`。
- 对同一条码先逐个授权候选范围，再判断是否重码。候选库已有单盘等槽认领时，保留该库的范围和 `source_busy` 原因。只有授权成功的匹配参与选择。授权服务不可用时不提交新准备。准备、批次与逐项回执的 `pool` 固定为当时解析出的普通池 UUID，已确认未分池时为 `null`。已核实归属的拒绝项也保留该快照，重放原请求不重新取池。未解析或未授权的项目不披露归属。槽位或驱动器内的磁带归属其他逻辑库时，返回 `logical_inventory_blocked` 并省略 `pool`。
- 等待出库时，调度器先处理已过期项，依受理顺序检查可用候选项。普通 MOVE 等操作占用整库时，只处理过期项，跳过候选授权，让原任务继续。授权后复查整库占用，单项冲突仍可检查后续候选。下轮仍保留原顺序。授权被拒绝时记录 `authorization_revoked`，授权服务故障时记录 `authorization_unavailable`，本轮只暂缓该项，其余任务仍按受理顺序选槽。已取得机械 gate、尚未提交 MOVE 意图时，锁站前后任一次授权超时均停止该项。使用授权前已取得的锁状态或原锁凭证将清理决定写入 FDB，然后按原操作核实并清理站锁。读锁失败只重试清理，禁止恢复发令。清理完成后，以 `authorization_unavailable` 拒绝该项。不能确认锁归属或释放结果时保留原任务。调度器在检查后更新 `reason`。所有候选已满为 `ie_full`，预约、交接或隔离占用为 `ie_reserved`，访问受限为 `ie_inaccessible`，方向能力未证实为 `ie_direction_unverified`。源暂不可用（包括 FDB 暂缺原凭证要求的 UUID 或代次）为 `source_unavailable`，收回时没有合格目标为 `storage_unavailable`。开始调度或取消后清除等待原因。
- 发令前，纯机械路径的第二次盘点须与原快照的实物 UUID、存储槽及共享槽在位代次、库存和站锁证据一致。原先读不到的 UUID 此时首次出现也视为证据变化。入库及出库在锁站阶段等待授权被外层超时取消时，只能按原任务清理，续租或授权恢复不允许重新发令。
- 原执行者确认 MOVE 未交给传输层时，按原命令写入 `not_issued`。受控收回须在原站锁下复核 I/E 实物身份、在位代次、原交接和目标空闲，再释放原锁，保留待取交接。清理完成后批次项以 `move_not_issued` 拒绝，单盘收回返回 `refused`。命令后校验发现失权时，即使设备同时返回确定错误，也保留两份诊断。失权时立即停止原轮并上报，禁止等待 FDB 写入未发令证明。已经提交给设备或无法持久化未发令证明时，保留原意图等待核验，禁止重发。
- 开门要求两次取得同一有效门代次。设备在消费许可和开门的同一临界区复核获准代次。普通取带还须在该临界区匹配任务绑定的目标地址、实物 UUID 和槽位代次。发现变化时拒绝开门，原任务仅在取得设备未开门证明后以 `door_not_opened` 结清。受控取空在总预算内顺序核验 `inspect_remove` 和 `pickup`，只接受同一执行轮的有效续租。开门前授权服务故障、明确拒绝、现场前提改变分别以 `authorization_unavailable`、`authorization_revoked`、`door_preconditions_not_met` 结束。确认 `refused` 后，核实授权及现场条件再提交新请求。取走介质的实物身份与交接冲突时，保留预约及事件证据，返回 `pickup_identity_mismatch` 并转入隔离。已授权的入库目标与历史逻辑库不一致时返回 HTTP 409 `intake_library_mismatch`。

两种布局都要核对共享历史、原 MOVE 和原生 home 中已有的记录。地址、归属或地址表冲突时，仅该项返回 `home_conflict`。即使地址相同，原生记录的卷或池与当前分配不符、反向预约指向另一条码，也属于冲突。已有共享历史时必须有匹配的反向预约，不能用原生记录替代。纯机械布局还必须有共享历史。准备和提交时都先检查已有证据的冲突，再对缺证返回 `home_unverified`。受控布局已有在位代次但缺存储槽实物 UUID 时，同样优先报告可由持久记录确定的 `home_conflict`，两种情况均不获准搬运。

已在可信原槽的 `homeslot`、原交接仍在位的 `ieslot` 也须准备和提交。服务按布局复核原路径凭证及权限后返回 `succeeded`，原因分别为 `already_home` 和 `already_at_ie`。这两项不排队、不发机械命令、不创建新交接。

共享 MOVE 和 intake 可用 `TAPE_RS_ENDPOINT` 和 `TAPE_RS_MANAGEMENT_DOMAIN` 指定认证网关和管理域，显式参数优先。两项已配置时可直接用 `ltfsctl tape move BARCODE -L ieslot` 和 `ltfsctl tape intake BARCODE -l UUID`。显式指定 TCP 地址且未配置管理域时保留原来的 MOVE 模式。单个内置 Unix 地址自动发现管理域。认证调用失败不会降级。

CLI 的 `--management-domain UUID` 选择认证批次接口，`-e` 使用部署的认证网关。用 `tape move BARCODE -l LIBRARY -L ieslot --request FILE` 准备并保存原回执，加入 `--async` 可在持久受理后返回。带原请求文件的重试沿用原批次。查询和取消分别使用 `task show BATCH_ID` 和 `task cancel BATCH_ID`，可附 `--item ITEM_ID`。Rust SDK 使用 `FdbClient` 的同名批次方法和 `PreparedMoveBatch` 保存原准备回执。

共享 I/E 命令的 `-l / --library`、`-p / --pool`、`--management-domain` 各只能显式指定一次。跨层重复、混用长短写法或相同值重复均在域发现、联网和写入请求文件前拒绝。环境变量默认值不计为一次显式指定。

同步轮询批次和单盘收回时，每轮 GET 只访问一个网关，按配置顺序跨轮轮换。当前网关可使用完整的 3 秒预算，剩余等待时间不足 3 秒时取剩余值。总等待上限仍为 900 秒。轮换不改变提交请求的端点顺序，也不改变 SDK 单次多端点查询的预算分配。普通任务分页只读独立的可见任务索引，每次至多返回请求的条数。归槽子任务不会进入该索引或分页游标。本开发版从新目录创建索引，未回填旧目录，旧游标失效。

**回执核对。** 批次提交和每次同步查询都要按原准备文件核对请求号、批次号、全部项目号、顺序和条码。汇总必须与逐项状态相符。单盘收回按原操作号、物理库、逻辑库、条码及交接代次核对，入向回执的 `deposit_generation` 对应请求的 `handoff_generation`。仅指定物理库时，首份有效回执按原交接解析逻辑库。之后轮询必须保持同一逻辑库，包括未分库时的空值。无法核验时保留请求文件并返回非零。同步成功要求原项全部成功。

单盘收回和入库的取消回执必须与请求文件中的原操作、物理库、条码、交接或放入代次以及已指定的逻辑库相符。已准备的入库还需核对原放入槽。仅指定物理库的收回允许网关从原交接解析逻辑库。只有 `execution.phase=cancelled` 且明确返回 `target=null` 才报告取消成功。已过期或已终止时显示实际结果并返回非零，回执矛盾时保留请求文件并报告无法核验。

出库项成功后 `state` 保持 `succeeded`。同槽同代次收回期间，`handoff` 随库存显示 `waiting_resource`、`dispatching`、`outcome_unconfirmed` 或 `unlocking`。隔离优先显示 `needs_reconciliation`。原交接结束后不追踪同槽下一盘。单项历史归属或 home 冲突以 `home_conflict` 拒绝，继续检查后续可派发项。

## 现场门周期与入库

`intake`、`pickup`、`deposit`、`inspect-remove` 不支持池断言。显式传入 `--pool` 或 `-p` 时，CLI 在发现管理域、创建请求文件及联网前报错。

| HTTP 409 的 error | retryable | 客户端处理 |
| --- | --- | --- |
| `shared_ie_busy` | true | 等待容量或资源恢复，沿用原请求退避 |
| `shared_ie_owner_unverified` | true | 暂停发令，待执行权恢复后查原请求 |
| `shared_ie_request_conflict` | false | 检查原请求号和参数 |
| `shared_ie_door_conflict`、`intake_library_mismatch` | false | 核对参数、目标库与业务前提 |

以上分类只在核权后返回。站门预检或状态查询未能确定授权范围时，业务冲突统一返回 `shared_ie_door_conflict`，不附带重试标志。原交接不存在或条码不符、已分配目标后请求取消都属于不可重试的业务冲突。

`retryable` 只表示可以重查或重试原请求，不授予新的设备执行权。设备明确拒绝 MOVE 并经原位核查后，拒绝原因是 `device_rejected`。它与没有进入传输层的 `move_not_issued` 分开记录。

- `POST /libraries/{serial}/admin/ie-pickups` 接收 `request_id`、`export` 和 `handoff_generation`。出库回执提供原交接代次。
- `POST /libraries/{serial}/admin/ie-deposits` 接收 `request_id`。关门后，以本次放入代次发布待认领介质。
- `POST /libraries/{serial}/admin/ie-reconciliations/{case_id}/removals` 按原核对 ID 申请取空。取出和关门均须由设备记录。原介质身份存疑时，保留原槽占用和核对记录。
- 门周期返回 `door_id` 和 `status_url`。查询使用 `GET /libraries/{serial}/admin/ie-door-operations/{door_id}`。以上路径携带 `?management_domain={uuid}`。开门授权包含实际锁域及其所有 I/E 地址。
- `POST /admin/ie-intakes/prepare` 接收 `management_domain`、`request_id`、`library` 和 `barcode`。目标是唯一的逻辑库 UUID 或未划分物理库序列号。网关按实际范围检查 `intake`，返回物理库、逻辑库、原放入代次、源槽和按条码索引的 `source_proofs`，不认领槽位。已知物理库时也可向 `/libraries/{serial}/admin/tapes/{barcode}/intake/prepare?management_domain={uuid}` 发送同样的正文。SDK 用 `prepare_intake` 取得 `PreparedIntake`，保存后调用 `submit_intake`。同一主体重试沿用原代次。
- `POST /libraries/{serial}/admin/tapes/{barcode}/intake` 接收 `version=2`、`operation`（准备时的 `request_id`）、`management_domain`、`source_proofs`、`logical_library` 和 `deposit_generation`。旧版 `request_id` 请求仅可重放已受理的操作，未受理时返回 409，须重新确认后以新 ID 准备。正常放入使用已确认 `pending_claim` 的 `door_id`，同槽换带使用核对回执中的新放入代次。缺少代次返回 400，代次失效返回 409，均不认领。已知旧带只回原库。优先最近的合格存储槽，否则选本库地址最小的合格空槽。首次入库要求离线布局申请已提供 `history_manifest`，每项包含 `barcode`、`logical_library` 和 `home`。清单须覆盖库外已知归属，空数组表示经审核没有这类历史。服务同时登记盘点确认的库内介质。库外历史的 `home` 只表示最近地址，可重复。首次入库按地址升序选择无活动占用的合格空槽，保留未分池状态。
- `POST /libraries/{serial}/admin/tapes/{barcode}/return` 按 `request_id`、`logical_library` 和 `handoff_generation` 收回仍在共享槽的原交接。入库与收回均可通过 `GET /libraries/{serial}/admin/ie-intakes/{operation}` 查询。

未划分逻辑库的物理库在 intake 和 return 请求中用 `physical_library` 指定路径中的原序列号，省略 `logical_library`。已划分时只传 `logical_library`。获授权的 SDK 调用者在前一种情况下向 `request_intake` 或 `return_shared_move_home` 传 `None`，CLI 入库使用 `-l SERIAL --deposit-generation UUID`。

CLI 使用 `tape pickup`、`tape deposit`、`tape inspect-remove` 和 `tape intake`，指定 `--management-domain`、认证网关和原 `--request FILE`。MOVE 与入库可省略文件名，默认使用 `move-<UUID>.json` 或 `intake-<UUID>.json`。自动准备前独占写入草稿 `FILE`，准备成功后原子替换同一文件并同步父目录才提交。恢复时使用 `--request FILE`。已划分逻辑库时也可手工指定 `-l UUID --physical-library SERIAL --deposit-generation UUID`。手工参数只用于核对准备结果。SDK 的 `request_intake` 仅用于重放旧请求。原文件缺少代次时须先查原操作，确认未受理并重新核实实物后才能创建新请求。已有共享槽交接可用 `tape move -L homeslot` 走批次，或用 `-l SERIAL --handoff-generation UUID` 固定单盘原交接。单盘 POST 回执丢失时，在原网关和管理域执行 `tape move --request FILE`，沿用原操作号、条码、物理库和交接代次。显式参数须与文件一致，不能附加池断言。服务端按物理库、条码和交接代次恢复原逻辑库并核权。单盘收回接口不接受池断言，CLI 明确拒绝同时指定 `--handoff-generation` 和 `--pool`。需要显式校验池时使用带 `--pool` 的批次归槽。

单盘收回的提交或查询返回 `expired`、`claim_ended`、`cancelled` 或 `refused` 时，CLI 打印原回执并以非零状态退出，停止轮询。

单盘收回、旧带重新入库或首次入库缺少可分配的存储槽时，返回 `waiting_resource` 和空目标，按放入槽独占认领。FDB 按受理先后分配 `queue_order`，依次检查并跳过资源未就绪的认领。每个物理库最多 256 个入库等待项，期限为 900 秒。同一槽的原任务进入锁站阶段后，另一请求不能认领该来源。现有机械任务占用整库期间仍按期清理等待项，保留占用者的命令与预约。执行者恢复时先检查期限，过期项标记为 `expired` 并释放认领，保留原放入记录。原认领不占机械手。用 `POST /libraries/{serial}/admin/ie-intakes/{operation}/cancel?management_domain={uuid}` 取消仍在等待的认领。原操作者须同时具有对应操作的权限（收回用 `move`，入库用 `intake`）和 `cancel_intake`，两者均按原物理库和目标逻辑库授权。CLI 使用 `tape intake --request FILE --cancel`，单盘收回直接使用原 MOVE 收回文件，SDK 使用 `cancel_ie_intake`。取消与选定目标在同一认领记录上互斥。取消事务按原期限判定，达到期限即返回 `expired`，不依赖后台清理进度。等槽预览在授权期间转为正式任务时，原请求核对认领身份和来源证明后返回该任务回执，不能认领批次子任务。已选择目标时返回 409，不释放在途资源。

入库或受控收回在提交 MOVE 意图前遇到授权故障时停止原任务。锁站后先保存清理决定和原锁凭证，复核并释放原锁后进入 `refused`。原始放入记录或交接继续保留。单盘和批次回执的 `reason` 可区分 `issuance_unavailable`（发行核验故障）、`issuance_revoked`（发行核验拒绝）、`authorization_unavailable`（操作授权故障）和 `authorization_revoked`（操作授权拒绝）。

首次入库还需要授权服务处理 `attest_new_ie_medium`。受理前和锁站后各查一次，唯一的 scope 包含 `library_serial`、`logical_library`、`request_id`、`barcode`、`deposit_generation` 和 `media_identity`。仅当独立的发放和交接记录能证明该实物的标签来源、发放范围内标签未复用、无其他历史归属或换标争议时才允许。FDB 记录实物 UUID 与物理库、条码的双向绑定。遇到冲突时停止，不自动改绑。授权服务必须先支持此动作。

门周期处于 `issued` 但查不到事件时，服务不会补发开门。支持撤销的控制器须在原门代次未变时原子阻止迟到开门，并证明原操作未执行。核实后返回 `refused` 和 `door_not_opened`。缺少证明时保留原操作与占用。

## 身份与历史核对

`POST /libraries/{serial}/admin/shared-ie/media-history?management_domain={uuid}` 先核验物理库的 `review_ie_history`，再以包含 `library_serial` 和完整 `request` 的单个 scope 核验 `attest_ie_history`。授权方须核对实物、发放及归属证据，确认涉及的新旧标签及逻辑库均获授权。请求包含 `request_id`、一次性 `evidence_id`、`media_identity`、`barcode`、`action`。首次核对省略 `expected_revision`，以后传入上次回执的 `revision`。修订由服务端独立生成，不能用 `request_id` 推算。原请求重放时返回同一修订。

- 普通取带签发开门许可前若身份冻结或修订变化，返回 `door_preconditions_not_met`。开门后已核实取空但身份不再有效时，保留原预约和门事件，返回 `removed_pending_verification`。解除争议后仍需提交独立的取空核验。
- `dispute` 冻结本次标签和实物的归属发布，允许在出入库意图提交后登记。最终发令检查和自动结清（含 `not_issued`）均核对原身份及争议修订。发现争议或修订变化时停止，保留原任务与预约，待独立核验。出库发令前因身份策略被拒绝时，原执行者仅在确认仍有执行权且命令尚未提交给传输层时记录未发令证明。
- 标签已绑定其他实物时，解除争议不改变原双向绑定。举例来说，A 已绑定 U1，针对 U2 的争议解除后，U2 的证明不能用于结清 U1 的归槽。需要核验 U1 时，用 U1、解除争议返回的修订号及新的独立证据再次提交 `confirm`，如涉及归槽须带原操作号。
- 通常 `confirm` 须引用原争议修订并使用新证据，确认原身份无误后解除冻结。仍需核对原 MOVE 的实际结果。若要让已提交 UNLOAD 或 MOVE 意图的驱动器归槽使用此次核验结果，须在 `confirm` 中同时传入 `drive_return_operation`（原批次 `item_id`）。授权方须见证该任务与该实物的对应关系。服务核对当前占用、管理域、命名空间、原请求和实物 UUID，在同一事务为该任务登记新修订。省略此字段不会更新旧任务。核验保留原命令和目标，不能作为已退带或已到位的证据。
- `backfill` 另传 `history`，结构同历史清单的一项。只允许在库存、原池、逻辑归属和历史地址范围校验通过时补录，不覆盖既有归属。
- `relabel` 另传 `new_barcode`，仅允许无在途任务、无池和其他 home 绑定、原标签已离库的新旧码交接。旧码永久停用，保留原逻辑库、历史与 home。存在冲突先登记争议，禁止用换标改变归属。

## 人工结清

- 关门后槽内条码缺失、非法或重复时，保留异常槽及门周期涉及的占用，生成隔离案件，回执为 `door_inventory_conflict`。异常样本不能发布为正常库存。按原案件使用受控取空，仍须复核物理站范围、执行权和门周期。其他槽仍有异常时，已证实的取空证据保留在原案件内。
- 出库、入库和受控收回在预检失败后由原执行轮保存未发令证明。写入超时只重试证明。入向任务要求原操作、命令、执行权和原站锁仍匹配。换主后不得从源槽仍在位推断命令未发出。站锁丢失且可能已取走磁带时，机械手在保留原占用期间限频刷新只读库存，供独立核验。旧直出待核对期间也刷新库存。

入库、受控收回和出库取走的人工结清在见证前后比较实物身份修订。即使见证期间的争议已经解除，旧证明仍失效，须重新核验。

### 入库或共享收回的 MOVE 回执丢失

调用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。正文包含新核对 `request_id`、原入向任务 `operation`、原放入或交接代次 `original_generation`、原 MOVE 的 `command`、独立证明 `evidence_id` 和 `outcome`。支持 `inbound_arrived` 与 `inbound_not_executed`。

管理员须有 `reconcile_shared_ie` 权限。服务另以 `attest_ie_inbound` 查询独立控制器证据。单个 scope 包含 `request`、`library_serial`、`namespace`、`layout`、`logical_library`、`original_owner`、`changer`、`observed_at`、`media_identity`、`placement`、`plan` 和 `lock`。只有确认原发令者已隔离、原命令终止、原站锁已安全释放且无迟到副作用，才允许结清。到位要求原实物在原目标且源空。未执行要求独立未执行证明、原槽实物连续在位且目标空。服务提交前再次比较完整证据，按原任务保存成功或拒绝回执，不补发 MOVE。证据不可用时保持原任务待核对。


### 受控取空和同槽更换后的原交接

完整关门日志按目标槽的事件先后顺序核对。其他槽同时变化或报告异常时，保留各自隔离。正常开门请求若在发许可前发现异常样本，返回 `door_preconditions_not_met` 并释放本次占用，原案件可继续申请受控取空。

普通取带已核实取出原实物、但因其他槽的异常进入隔离时，原门回执为 `removed_pending_verification`。直接使用原 pickup 的 `door_id` 作为 `removal_id`。实物 UUID 冲突时，即使事件条码也不同，仍保存冲突 UUID 并返回 `pickup_identity_mismatch`，不能凭空槽释放原交接。缺少取出 UUID 或空槽代次时也保留原预约并转待核对。完整取出事件可与空槽代次分开保存。若控制器保留了该周期关门时的空槽代次，恢复的完整盘点须与其相同，才能沿用原案件和原门周期人工结清。仅有后来盘点的空槽不能补证。放入或换带的事件 UUID 与关门盘点不符时隔离目标槽，禁止认领。核对更换时再次检查同一在位代次的 UUID，证据冲突时不结清。

普通取带或对已隔离的交接、放入执行受控取空时，若同槽先取出原实物再放入另一实物，只有完整的两条事件、不同的实物 UUID 和最终在位证据吻合，才记录 `replacement_pending_verification`。使用相同的核对接口和发生更换的原门周期 `door_id`。当前机械手确认新条码和代次后，原交接或原放入结束和新放入登记在同一事务完成。响应为 `picked_up_and_deposited`，返回 `barcode`、`deposit_generation`，同码异物另返回 `deposit_case_id` 并保留隔离。该流程不授予新带入库权限。

调用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。正文包含 `request_id`、`case_id`、`address`、`original_generation` 和 `removal_id`。其中 `removal_id` 是受控取空返回的 `door_id`。授权动作是 `reconcile_shared_ie`，范围是整个物理库。

对于取空，仅当原门日志证明取出的是原交接或放入的实物，且当前机械手盘点确认同一空槽代次时，服务才结清并释放原预约。响应中的 `status` 为 `picked_up` 或 `deposit_removed`。同一操作者携带相同原参数重放可取得原回执。设备证据缺失、同码换带、重放改参或空槽代次改变时保留原占用。

无交接、无放入记录的隔离槽也可申请受控取空。空槽须完成一次无变化的受控门周期，再用 `case_id` 作为 `original_generation` 提交核对。当前空槽代次匹配时返回 `unclaimed_slot_empty`。该入口不能解除已有交接或放入预约。无主槽原检查后代次变化，可按同一案件重新申请检查。开门前由机械手确认新代次，原检查证据随新请求留存。旧回执不能结清本次占用。

受控出库第一次确认解锁后，物理槽的 `reservation.awaiting_pickup_since_millis` 和所属逻辑库的 `shared_ie.slots[].awaiting_pickup_since_millis` 返回同一个 Unix 毫秒时间戳。仅在最终状态为 `awaiting_pickup` 时显示。排队、解锁、纯机械 `at_ie`、收回及其他逻辑库的视图均不显示。原交接恢复后沿用首次时间。

相邻槽开门导致原交接隔离时，使用 `POST /libraries/{serial}/admin/ie-reconciliations/{case_id}/restore-pickup?management_domain={uuid}`，正文包含 `request_id` 和 `original_generation`。只有当前设备的逐槽代次仍能证明介质在原槽连续在位时才恢复 `awaiting_pickup`。整库交还造成的隔离及已开始受控取空的案件继续保留原隔离。检查实际开门后即使原带未动，关门结清时也会撤销原恢复凭证。只有设备证实许可未被消费且已阻止延迟开门时，才能在重新盘点后沿用原恢复凭证。

### 争议解除后的出库或机械收回

使用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`，先检查物理库的 `reconcile_shared_ie` 权限，再用 `verify_export` 核验独立证据。授权范围包含 `library_serial` 和完整 `request`。授权方必须核实原执行者已停止、原命令终止、原条码和实物身份一致、位置结论可靠。证据不全时拒绝。

正文包括新 `request_id`、一次性 `evidence_id`、`barcode`、`media_identity`、解除争议时返回的 `expected_revision`（取 `confirm` 回执的 `revision`）、`original_generation`、`command` 和 `outcome`。从物理库槽位的 `reservation.move_operation` 和 `reservation.command` 取得原操作和命令，收回时原操作与交接代次不同。

待核对期间，批次项和槽位保留 `outcome_unconfirmed` 及原命令号。仅有发令意图时不显示拒绝原因。证明未发令后显示 `reason=move_not_issued`，设备明确拒绝后显示 `reason=device_rejected`。受控收回批次的命令号位于 `execution.command`，出库和纯机械收回位于 `command`。这些原因不释放占用，仍须完成核对和清理。

受控搬运核对完成后，若还在等待解锁，批次项显示 `unlocking` 并保留原原因。槽位的 `cleanup` 单独显示原操作号、`state=unlocking` 和原因。主动取消时显示 `cancel_requested`。受控收回未到位时，原交接仍保留在来源槽的 `reservation` 中，`cleanup.operation` 为本次收回操作号。锁站后发令前换主显示 `source_owner_changed`。清理仅在物理库和所属逻辑库可见。清理不恢复已释放的介质预约，解锁完成后清理信息消失。已到位的正常解锁不显示拒绝清理。

- `export_device_rejected` 仅用于原命令已有设备拒绝证明、争议核验后需要更新身份修订的情形。更新后仍要核实原位、预约和站锁才能结清。
- `export_not_issued` 要求 FDB 已保存原执行者的未发令证明。未知结果不能按未发令处理。
- `export_arrived` 要求独立证据确认实物到达原目标，进入只核对到位的阶段，原命令不得再次发出。

纯机械设备缺少原实物 UUID 时，必须先对原条码本身完成争议确认，再由独立证据核实该命令涉及的实物 UUID。旧标签的确认不能替代原条码确认。此证据仅用于结清原任务，不能作为新发令的凭证。复查时设备若能读出实物 UUID，必须与独立证据一致。若原记录和独立证据都没有 UUID，复查首次读取到的 UUID 必须在结清事务内核对全域争议、历史修订及双向条码映射。此规则同时适用于出库、收回和未发令清理。遇到冲突保留原预约，不发布结果。

回执 `position_check_pending` 表示已允许复查，重放返回原回执。执行者仍须核实原预约、实物位置和站锁等证据后才结清。通过原批次查询最终结果。若再次发生争议，须重新核验。

### 到位回执前的原交接取放

沿用 `POST /libraries/{serial}/admin/ie-reconciliations?management_domain={uuid}`。此请求包含 `request_id`、`address`、`original_generation`、原 MOVE 的 `command`、独立控制器的 `evidence_id` 和 `outcome`。`outcome` 为 `picked_up` 或 `picked_up_and_deposited`，分别对应目标槽当前为空或已有可区分的新实物。

服务先核对物理库的 `reconcile_shared_ie` 权限，再使用 `attest_shared_ie_export_pickup` 核验独立控制器记录。后一动作的单个 scope 包含物理库、逻辑库、namespace、共享布局代次、原执行者、原计划、原实物身份、原请求和当前库存证据。授权服务须证明原 MOVE 已终止、原实物到达原目标后被取走、实际锁域已关闭并且原锁已安全清理。若有新带，还须核对独立放入事件、新实物身份及当前在位代次。授权服务无法证明事件连续性时返回拒绝。

提交时再次核对原预约、命令、当前执行者及库存版本。在同一 FDB 事务保存原批次成功和原带取走回执、释放原机械 gate，并在同槽登记新带及新放入代次。新带沿用显式认领与入库。若新实物沿用了旧条码，回执另含 `case_id`，认领保持隔离直至身份复核。同一操作者重放原请求可查回原结清回执。

### 旧版驱动器直出

调用 `POST /libraries/{serial}/admin/legacy-drive-exports/{operation}/reconciliation?management_domain={uuid}`。正文包含 `request_id`、原任务的 `epoch`、独立设备证据的 `evidence_id` 和 `outcome`。现有两种结果。

- `unloaded_not_exported` 要求原卸载已结清、原实物仍在原驱动器且目标 I/E 为空。若已提交原 MOVE 意图，独立设备证据必须确认命令已终止且没有搬运。原任务保留卸载检查点，回执明确记录已退带、未出库。
- `exported` 要求存在原 MOVE 意图，设备证据确认原实物到达原独占目标，原驱动器为空。服务在原任务保存已出库回执。

服务先查询物理库的 `reconcile_shared_ie` 权限，然后调用 `attest_legacy_drive_export`。后一动作的单个 scope 包含 `library_serial`、`namespace`、`logical_library`、`epoch`、`operation`、`fingerprint`、`evidence_id`、`outcome`、`plan`、`changer`、`drive`、`inventory_observed_at`、`unload_command` 和 `move_command`。授权服务只有在核对独立设备证据、确认旧发令者已被隔离、命令已终止且原实物连续时才返回允许。设备证据与任一字段无法对应时返回拒绝。核验库存或 owner 在授权后改变时需按原请求重新核验。服务在同一 FDB 事务保存证据、原操作回执和资源释放记录。整个过程不重新发出 UNLOAD 或 MOVE。

## 整库交还清单

`POST /libraries/{serial}/admin/shared-ie/handoff-manifests?management_domain={uuid}` 接收 `release`、`layout_generation` 和 `slots`。其中 `slots` 映射物理地址到原交接或放入代次。用 `handoff_shared_ie` 校验物理库管理权限。服务逐槽冻结原交接、放入实物、隔离记录和等槽认领。单盘收回的等槽认领必须与原交接、布局、槽位、实物和在位代次一致。隔离记录包括取空和验空证据，同一案件的证据变化也使旧清单失效。仅在整库已交还、原清单为空且确认已排空时，离线安装新布局的事务才为该次交还登记新布局代次，供重新接管核对。清单重放和交还均比较完整快照，即使同代次取消后重新认领也要重新准备。重新接管时原认领标记为 `claim_ended`，清除交还前的待取恢复凭证。设备命令或门周期仍在途时保留原执行权。重新取得后隔离清单内的原占用，当前库存中的同槽同码不会恢复外部控制前的连续性。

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
