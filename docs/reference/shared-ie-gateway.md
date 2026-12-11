# 共享 I/E 认证网关对接契约

共享 I/E 的管理请求由部署环境的可信网关认证。以下接口供网关和 `ltfsd` 对接，启用前须验证连接身份、权限撤销和节点切换。

## 当前查询入口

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

网关使用 `GET /libraries/{serial}/admin/shared-ie?management_domain={uuid}` 查询一个物理库。授权请求的 `action` 为 `inspect_shared_ie`，`scopes` 只包含该 `library_serial`。响应返回当前 namespace、布局代次和物理槽预约。尚未写入共享布局时，`layout_generation` 为 `null`，`slots` 为空。预约的 `outcome_unconfirmed` 表示曾提交命令意图但结果仍未确认。

状态查询只读 FDB。受管出库在模拟设备上使用同一机械 gate。真实传输尚无已验证的站锁实现。

## 申请共享布局

物理库管理员使用 `POST /libraries/{serial}/admin/shared-ie/layout-intents?management_domain={uuid}` 保存待核验的原布局申请。授权操作 `configure_shared_ie` 需要整个物理库的管理权限。正文使用 JSON，`expected_generation` 填当前配置代次，首次配置填 `null`。`release` 绑定这次维护窗口的原整库交还 UUID。

```json
{
  "version": 1,
  "operation": "550e8400-e29b-41d4-a716-446655440000",
  "release": "c6052296-956e-4581-a8e3-bcc6c19c1685",
  "expected_generation": null,
  "slots": [
    {
      "address": 101,
      "station": "front",
      "logical_libraries": ["646f042a-5db8-4c97-a0df-1a01d943713c"]
    }
  ]
}
```

成功返回 HTTP 202 和原 `operation`、`release`、`namespace` 及 `awaiting_offline_inventory` 状态。原操作者以同一参数重试取得同一受理回执。修改原参数、改投其他物理库或预期布局代次已改变时返回 409。受理保持当前生效布局，离线确认空槽和原交还后才能发布新布局。

已完成原整库交还并停止各 LTFS 服务和外部设备访问后，使用 `ltfsd --apply-shared-ie-layout-offline SERIAL`，同时传入 `--handoff-namespace`、`--shared-ie-layout-operation`、`--shared-ie-layout-authorization` 和 `--confirm-layout-commands-drained`。该模式沿用离线交还的进程锁、同伴离线检查、FDB 配置及多库设备配置。授权配置文件沿用本页的网关 JSON 格式。授权服务仍需可用，离线命令会在盘点前和提交前询问原操作者的当前权限。

离线模式读取完整设备库存，核对原地址布局、受影响槽位及设备预留。当前只接受可访问、已清空、进出方向均已确认的 I/E 槽。发布在同一 FDB 事务保存布局、移除旧独占声明、保存原回执并提升活动路由格式版本。旧二进制会拒绝该版本。回放已发布的原申请查询原回执，仍会核对当前权限。真实设备上的共享搬运还须通过独立的站锁、门事件及接管验收。

## 恢复独占 I/E 槽

从共享布局移除地址时，在原离线申请中加入 `exclusive_restore`，键为被移除的物理地址，值为恢复独占分配的逻辑库 UUID。映射须覆盖本次移除的全部槽。全部移除时传入空的 `slots`，新的布局代次仍作为后续配置的比较依据。共享授权、恢复独占索引和逻辑库修订号在同一事务提交。活动共享预约仍会阻止整库交还和布局切换。

## 认证批量 MOVE

网关转发以下路径至专用 Unix 入口。调用方的连接认证沿用部署环境。网关校验操作者后注入本页约定的身份头。

- `POST /admin/move-batches/prepare` 接收 `management_domain`、`request_id`、`barcodes`、`location`、可选 `library` 和可选 `pool`。支持从存储槽准备 `ieslot` 出库，以及为仍在共享槽的原交接准备 `homeslot` 收回。每批最多 32 项。响应包含稳定的 `batch_id`、按原顺序返回的 `item_id` 和 `source_proofs`。客户端在提交前保存这些字段与原请求。凭证有效期为 300 秒。
- `POST /admin/move-batches` 携带原请求及 `source_proofs` 受理。HTTP 202 返回持久批次及各盘独立状态。等槽期限为 900 秒，每个物理库最多保留 100 个等待项。相同请求重放查询原批次，改参或改凭证返回 409。
- `GET /admin/move-batches/{batch_id}?management_domain={uuid}` 查询原批次。在路径追加 `/items/{item_id}` 查询单项。以 POST 调用相同路径的 `/cancel` 子路径取消仍在等待的项。取消和提交机械意图竞争同一 FDB 记录。
- 受理及发令用 `move`，查询用 `query_move`，取消同时要求 `query_move` 和 `cancel_move`。授权服务根据已经解析的物理库及逻辑库核权。批次状态显示等待、执行、结果未知和解锁。出库成功保留原共享槽占用。

CLI 的 `--management-domain UUID` 选择认证批次接口，`-e` 使用部署的认证网关。用 `tape move BARCODE -l LIBRARY -L ieslot --request FILE` 准备并保存原回执，加入 `--async` 可在持久受理后返回。带原请求文件的重试沿用原批次。查询和取消分别使用 `task show BATCH_ID` 和 `task cancel BATCH_ID`，可附 `--item ITEM_ID`。Rust SDK 使用 `FdbClient` 的同名批次方法和 `PreparedMoveBatch` 保存原准备回执。

## 现场门周期与入库

- `POST /libraries/{serial}/admin/ie-pickups` 接收 `request_id`、`export` 和 `handoff_generation`。出库回执提供原交接代次。
- `POST /libraries/{serial}/admin/ie-deposits` 接收 `request_id`。关门后，以本次放入代次发布待认领介质。
- `POST /libraries/{serial}/admin/ie-reconciliations/{case_id}/removals` 按原核对 ID 申请取空。取出和关门均须由设备记录。原介质身份存疑时，保留原槽占用和核对记录。
- 门周期返回 `door_id` 和 `status_url`。查询使用 `GET /libraries/{serial}/admin/ie-door-operations/{door_id}`。以上路径携带 `?management_domain={uuid}`。开门授权包含实际锁域及其所有 I/E 地址。
- `POST /libraries/{serial}/admin/tapes/{barcode}/intake` 接收 `request_id` 和 `logical_library`。已知旧带只回原逻辑库的可信 home。首次入库要求离线布局申请已提供 `history_manifest`，每项包含 `barcode`、`logical_library` 和 `home`。清单须覆盖库外已知归属，空数组表示经审核没有这类历史。服务同时登记盘点确认的库内介质。首次入库选用无既有 home 的空槽，保留未分池状态。
- `POST /libraries/{serial}/admin/tapes/{barcode}/return` 按 `request_id`、`logical_library` 和 `handoff_generation` 收回仍在共享槽的原交接。入库与收回均可通过 `GET /libraries/{serial}/admin/ie-intakes/{operation}` 查询。

CLI 使用 `tape pickup`、`tape deposit`、`tape inspect-remove` 和 `tape intake`，指定 `--management-domain`、认证网关和原 `--request FILE`。首次入库使用 `-l UUID --physical-library SERIAL`。已有共享槽交接可用 `tape move -L homeslot` 走批次，或附 `--handoff-generation` 固定单盘原交接。

## 整库交还清单

`POST /libraries/{serial}/admin/shared-ie/handoff-manifests?management_domain={uuid}` 接收 `release`、`layout_generation` 和 `slots`。其中 `slots` 映射物理地址到原交接或放入代次。用 `handoff_shared_ie` 校验物理库管理权限。以同一 release UUID 提交整库交还时，服务再次比较完整清单。设备命令或门周期仍在途时保留原执行权。重新取得后隔离清单内的原占用，当前库存中的同槽同码不会恢复外部控制前的连续性。

## 连接和操作者身份

- 网关将共享 I/E 请求转发至目标 `ltfsd` 的专用 Unix socket。部署在各服务节点配置允许的网关 UID 和 socket 目录权限。`ltfsd` 用 `SO_PEERCRED` 验证对端 UID，通过验证后才读取 HTTP 请求和网关注入的操作者身份。UID 不符时直接关闭连接。
- 网关删除客户端提供的 `x-tapers-principal`，完成认证后重新设置且只发送一个值。值为身份提供方分配的稳定 UUID，用户改名、客户端换节点及重复请求均沿用同一 UUID。身份头缺失、重复或格式无效时拒绝。普通 TCP 监听收到的该请求头没有授权效力。
- FDB 的管理域标识约束请求可在哪个集群执行。网关注入的操作者 UUID 用于鉴权、审计和幂等键，原请求仍需携带其管理域。来自其他管理域的请求在读取原结果或新增预约前拒绝。

## 授权查询

`ltfsd` 通过部署提供的受信授权服务，以操作者 UUID、管理域、操作和精确资源范围查询当前权限。只有明确允许才执行本次操作。写入端点接入后，受理时还须保存原操作者和请求范围，后台执行者在提交每个新设备命令意图前重新查询当前权限。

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

每个可受理共享 I/E 的节点通过同一网关认证规则和授权服务验收。请求改投另一节点时沿用原管理域、原操作者和原请求 ID。节点间转发必须通过同等受信连接传播已核实的操作者身份。普通管理接口应拒绝对共享资源创建缺少原操作者身份的工作。

上线前验证伪造身份头、连接 UID 不符、目标槽越权、批次部分越权、开门前撤权、服务不可用、跨管理域重放和节点切换。检查原预约、回执和设备命令计数，证明拒绝不会取得或释放设备资源。
