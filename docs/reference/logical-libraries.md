# 逻辑带库资源登记

> 共享 I/E 允许复用及改划无活动引用的历史空槽。必须保护当前库存、在途预约、驱动器回程槽和纯机械模式的回程容量，保留库外带的逻辑库归属。 参见[动态归槽设计](../shared-ie-media-move.md)。

`ltfsctl logical-library` 在指定物理带库中登记、列出和查看逻辑带库。资源清单使用驱动器序列号和存储元素地址。启用可信 Unix 网关后，当前机械手执行者按完整地址表自动登记物理库的全部 I/E 槽。同一物理库下的所有逻辑库共享这些槽，无需逐槽配置、分配逻辑库名单或为首次共享交还整库。共享地址不填入 `ie_slots`。仅未启用共享的原生路径可独占分配 I/E。列表的 `unallocated_resources` 给出尚未登记归属的资源，`inventory.observation` 给出观测时间和介质位置。`inventory.status` 为 `current` 时，本轮完整库存可用于分配。缺失、未完整或过期时，先通过物理库 `library rescan` 刷新库存并确认任务成功。

```sh
ltfsctl -e HOST:7401 -l LIBRARY logical-library list --namespace NAMESPACE_UUID
ltfsctl -e HOST:7401 -l LIBRARY logical-library create archive-a \
  --namespace NAMESPACE_UUID --id REQUEST_UUID \
  --drive DRIVE_SERIAL --storage-slot 1001
ltfsctl -e HOST:7401 -l LIBRARY logical-library show archive-a --namespace NAMESPACE_UUID
```

在线纳管的物理库已启用逻辑带库能力。只有原活动路由的旧库须遵守[版本边界](#旧库版本边界)。创建前生成并保存 UUID 与选择的全部资源。新增或移除资源需要当前完整库存证明资源为空，且没有未结清动作或 home 引用。可以重复使用 `--drive`、`--storage-slot` 和 `--ie-slot` 指定同类资源。创建响应丢失时，按原 UUID 查询，或用相同 UUID 和完整参数重试。重复分配和篡改原请求都会返回冲突。创建只登记共享目录中的资源归属。

已有物理库直接归属的共享 I/E 历史时，首次划库会拒绝执行，避免把旧带静默转给默认库。当前未提供历史迁移命令。已有逻辑库若仅分配了独占 I/E，自动共享后保留库身份，独占资源可为空。新建时仍须指定资源。

物理库必须先完成[离线启用](#首次启用已有物理带库)，才能在线新增逻辑库。创建前生成并保存 UUID 与选择的全部资源。新增或移除资源需要当前完整库存证明资源为空，且没有未结清动作或 home 引用。可以重复使用 `--drive` 和 `--storage-slot` 指定同类资源。仅原生独占路径使用 `--ie-slot`。创建响应丢失时，按原 UUID 查询，或用相同 UUID 和完整参数重试。重复分配和篡改原请求都会返回冲突。创建只登记共享目录中的资源归属。

HTTP 使用 `/libraries/{serial}/admin/logical-libraries` 的 `GET` 和 `POST`。详情使用 `GET /libraries/{serial}/admin/logical-libraries/{selector}`，选择器为名称或 UUID。所有请求携带 `x-tapers-catalog-namespace`。`POST` 的 JSON 包含 `version`、`id`、`name` 和 `resources`，资源对象包含 `drives`、`storage_slots` 和 `ie_slots` 三个数组。共享模式下 `ie_slots` 传空数组。首次成功返回 201，重试成功返回 200。Rust 客户端提供 `FdbClient::create_logical_library`、`list_logical_libraries` 和 `logical_library`。

## 修改、删除及查询回执

用 `logical-library show` 查询当前修订号。`set` 接受完整的目标名称和资源清单。`delete` 要求逻辑库没有 pool，并在完整库存中证实待释放资源为空且没有未结清的动作或 home 引用。保存原操作 UUID 和参数，结果未定时查询原回执。

```sh
ltfsctl -e HOST:7401 -l LIBRARY logical-library set LOGICAL_UUID \
  --namespace NAMESPACE_UUID --revision 1 --operation OPERATION_UUID \
  --name archive-b --drive DRIVE_SERIAL --storage-slot 1001
ltfsctl -e HOST:7401 -l LIBRARY logical-library delete LOGICAL_UUID \
  --namespace NAMESPACE_UUID --revision 2 --operation DELETE_UUID
ltfsctl -e HOST:7401 -l LIBRARY logical-library change-status LOGICAL_UUID \
  --namespace NAMESPACE_UUID --operation DELETE_UUID
```

HTTP `PATCH` 和 `DELETE` 使用逻辑库 UUID。请求包含 `version`、`operation`、`revision` 和 `replacement`，其中 `replacement` 是 `name` 和 `resources` 对象，删除时为 `null`。回执地址为 `GET /libraries/{serial}/admin/logical-libraries/{id}/changes/{operation}`，删除后仍可按原 UUID 查询。

## 在逻辑带库下管理 pool

`ltfsctl pool create/list/show/set/delete` 使用 `--logical-library LOGICAL_UUID`。HTTP 的 `/libraries/{serial}/admin/pools` 及池详情使用 `x-tapers-logical-library` 请求头，修改和删除还在原 `change.logical_library` 中固定同一 UUID。池分页游标只对原物理库、namespace 和逻辑带库有效。创建会一起提交 pool、逻辑带库归属和原创建回执。

```sh
ltfsctl -e HOST:7401 -l LIBRARY pool create --logical-library LOGICAL_UUID archive
ltfsctl -e HOST:7401 -l LIBRARY pool list --logical-library LOGICAL_UUID --json
```

## 搬带、分池和介质维护

在逻辑带库内执行 `tape move` 或 `tape assign` 时使用 `--logical-library LOGICAL_UUID`。分池须明确指定所属 pool。`tape move` 从原归属填入池、卷和修订号，提供 `--pool` 时校验其与当前池一致。未分池介质可直接指定逻辑带库和条码。

```sh
ltfsctl -e HOST:7401 -l LIBRARY tape move --logical-library LOGICAL_UUID -L ieslot BARCODE
ltfsctl -e HOST:7401 -l LIBRARY tape assign -p archive --logical-library LOGICAL_UUID --yes BARCODE
```

HTTP 和 Rust SDK 将 UUID 固定在原管理请求的 `change.logical_library`。设备命令前核对源位置、目标和 home 的归属。原生独占路径缺少本库可访问的空 I/E 槽或可用驱动器时，任务记录拒绝原因。结果未知时保留原检查点与请求文件。

`tape import`、`validate`、`online`、`offline`、`set`、`unassign` 和 `reclaim` 也使用 `--logical-library LOGICAL_UUID` 及所属 pool。索引导入使用原归位槽。回收在源带和目标带就位前固定两台所属驱动器和各自的归位槽。驱动器不足时，原回收任务保留等待状态和原因。

## 文件读写

原生文件入口使用物理带库、逻辑带库 UUID 和 pool UUID。HTTP 请求携带 `x-tapers-logical-library`。Rust SDK 使用 `FdbClient::with_logical_library` 设置范围。原生上传日志会保存逻辑带库 UUID，续传与回执查询使用原 UUID。

```sh
ltfsctl -e HOST:7401 -l LIBRARY -p POOL_UUID fdb --logical-library LOGICAL_UUID stat /archive.tar
tape-fuse -e HOST:7401 --library LIBRARY --pool POOL_UUID \
  --fdb-namespace NAMESPACE_UUID --logical-library LOGICAL_UUID --cache-dir CACHE MOUNTPOINT
```

S3 通过 `ListBuckets` 查找逻辑带库下的 pool 名称。应用也可用 Rust 函数 `s3::logical_bucket_name` 根据物理带库序列号、逻辑带库 UUID 和 pool UUID 计算 bucket 名称。旧的物理库 bucket 名称无法访问已绑定逻辑带库的 pool。

## 整库交还和重新加载

重新加载取得设备后，执行器先采集完整库存，再把原加载操作推进至 `online`。库存缺失或设备身份不符时，保留原加载操作及原因。介质跨逻辑库或 home 不符时，相关逻辑库的读写与介质操作暂停。通过 `logical-library show` 或 `list` 的 `reconciliation` 字段查看相关条码、原因和原加载 UUID。原 pool 归属及整库交还回执继续可查。库存恢复一致并经完整观测核对后，相关业务可继续。[整库交还手册](library-handoff.md)

## 旧库版本边界

现行 owner 服务从 FDB 的已纳管清单取得设备范围。只有旧 Active 路由、缺少已纳管设备清单的库，须继续使用支持该路由的版本维护。历史 namespace、pool 和交还回执应保留。离线启用命令在打开设备前拒绝这种旧库。对同一序列号使用在线纳管也会因已有 Active 路由而拒绝。

首次配置或启用时保存槽位起始地址、数量及驱动器地址和序列号的对应关系。重新取得设备后，受布局变化影响的逻辑库暂停业务。恢复原布局并核对完整库存后恢复业务。已经启用、但尚未保存原始布局的物理库，在升级前先重扫库存并整库交还。升级后重新取得设备时，系统用原启用回执核验交还前的库存，再以该布局核对当前设备。

历史启用回执仍可通过 HTTP `GET /libraries/{serial}/admin/logical-libraries/activation/{operation}` 查询，携带 `x-tapers-catalog-namespace`。[逻辑带库 ADR](../adr/0003-logical-library-resource-boundary.md)
