# 物理带库纳管接口

适用于启用 FDB 和驱动器级 HA 的 `ltfsd` 管理入口。控制台在下列路径前加 `/api`。上线前需要所有提供管理服务的节点升级到支持纳管记录的版本。旧版本会忽略这些记录。

| 方法和路径 | 用途 |
| --- | --- |
| `GET /admin/libraries` | 已纳管和已登记待接入的物理带库。可用 `?library=序列号` 查询单库，也可显式指定 `?scope=managed`。 |
| `GET /admin/libraries?scope=available` | 未纳管的候选设备。不能同时指定 `library`。 |
| `POST /admin/libraries` | 登记 FC 设备，或重新纳管已配置的带库。 |
| `DELETE /admin/libraries/{serial}` | 解除纳管关系。请求体中的序列号必须与路径完全一致。 |

## 设备与状态

打开“添加物理带库”时，控制台查询候选设备。各节点每 30 秒从 Linux sysfs 读取处于 running 状态的 FC 换带器、缓存的 VPD 0x80 序列号和目标端口 WWPN，向 FDB 报告。查询合并 90 秒内的报告，按序列号去重，同一序列号的厂商或型号冲突时拒绝合并。缺少有效序列号、FC 端口、型号或厂商信息的设备不会成为新候选。查询不主动触发总线扫描，不打开设备节点。已配置并解除管理的带库可按原目录身份重新纳管。

| 列表项 | 操作含义 |
| --- | --- |
| 含 `namespace` | 已有服务路由。沿用原库存和驱动器归属。没有纳管记录的既有路由默认纳管，库存和执行就绪状态单独判断。 |
| `registration_pending: true` | 可登记或已登记的 FC 设备。还没有可使用的服务路由。控制台只在物理带库页展示，允许取消登记。 |
| `membership_revision` | 纳管变更的并发校验值。初始为全零 UUID，此后为最后一次变更的操作 ID。每次提交前从对应列表获取。 |

新设备登记后，运维仍需按既有离线扩容、目录初始化及启动流程配置换带器、FC 预留域和驱动器。服务加载该序列号的活动路由后，刷新即可查看实际资源。平台不会根据 FC 路径猜测驱动器归属。解除管理保留带库配置、目录、介质和设备预留。若要交给外部应用，另见[整库交还](library-handoff.md)。

## 写请求

使用 JSON。已配置的带库必须带唯一的 `x-tapers-catalog-namespace` 请求头，值取自该行的 `namespace`。待接入设备省略该请求头。两个操作均不接受逻辑带库范围或查询参数。

| 字段 | 说明 |
| --- | --- |
| `version` | 固定为 1。 |
| `operation` | 客户端为本次操作生成的非零 UUID。 |
| `library_serial` | 换带器序列号，1 至 64 个 ASCII 字母、数字、连字符或下划线。 |
| `membership_revision` | 原样带回列表值。 |
| `name` | 添加时可填的显示名称，1 至 64 个字符，无首尾空白和控制字符。 |
| `device` | 仅新 FC 登记时必填，原样带回候选行的 `device` 对象。包含 `scsi_vendor_id`、`model`、`ports`。服务端在提交事务中重新核对。 |

以下是登记候选带库的请求体示例。

```json
{
  "version": 1,
  "operation": "5a0814e4-66f8-441e-ba21-4e78caf75011",
  "library_serial": "DEMO-LIB-C",
  "membership_revision": "00000000-0000-0000-0000-000000000000",
  "name": "备用带库",
  "device": {"scsi_vendor_id": "IBM", "model": "TS4300", "ports": ["0x5000000000000001"]}
}
```

取消该登记时，向 `DELETE /admin/libraries/DEMO-LIB-C` 发送以下请求体。

```json
{
  "version": 1,
  "operation": "ac5781e2-b204-4010-a315-b0e779faf73f",
  "library_serial": "DEMO-LIB-C",
  "membership_revision": "5a0814e4-66f8-441e-ba21-4e78caf75011"
}
```

## 回执与故障处理

- HTTP 200 返回 `version`、`operation`、`library_serial`、`managed`、`registration_pending`。纳管记录和操作回执在同一个 FDB 事务内提交。重复提交相同请求返回原回执，当前状态以重新查询为准。
- HTTP 400 表示参数错误，405 表示当前入口只读。HTTP 409 表示目录或纳管版本发生变化、候选身份变化、操作 ID 冲突，或仍有关联逻辑库、磁带池、未完成任务、交还过程或其他占用。刷新并核对后再操作。
- 连接中断、超时或无法确认提交结果时，保留原操作 ID 和请求内容，按原请求核实，避免换 ID 重放。可在物理带库页刷新查询。
- FC 登记尚无路由时不传命名空间。如果登记成功后响应丢失，重试仍使用原请求，不补发新路由的命名空间。原回执的 `registration_pending` 保留提交时的结果。相同操作编号更换目标、动作、请求内容或命名空间会返回 409。
- 全局 `GET /admin/tapes` 只返回已纳管且有路由的带库。解除纳管后，原分页范围已失效，使用旧游标会返回 400，需从第一页重新查询。
- 真实只读、模拟和可编辑环境的差异见 [UI 设计说明](tape-vault-ui-design.md)。仅凭端口无法判断是否可提交变更。
