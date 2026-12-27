# 物理带库交还与重新加载

FDB writer 可以按机械手序列号把一座受管带库交给外部应用。所有可能取得该库设备执行权的节点须支持交还活动登记。升级期间等各节点切换到支持该协议的版本后再启用交还写入口。交还期间应通过稳定的节点地址或统一入口查询回执，跟随设备执行权的单库 VIP 可能已经撤下。

设备服务使用逐驱动器 FDB 路由。交还时，机械手和每台驱动器先结清原操作，再用各自的多数派许可和持久预留核对设备状态。驱动器内的磁带原位保留。现行实现以所有设备的原交还步骤确认为设备释放回执的条件。该回执本身不证明完整索引已经同步。

**已确认产品要求（待实现及专项验收）**：现有 `library release` 保留外部设备交还的组合语义，带库 FDB 协调层调用统一磁带释放，再调用设备执行权释放；纯逻辑停用是独立职责，不表示外部应用可以接手。磁带释放不等同于卸带或 unassign；正常换带、卸带、导出复用同一介质一致性合同。详见 [三层释放职责](../design/media-and-index.md#三层释放职责)。外部设备交还仅对排空后仍留在驱动器内的受管磁带完成必要 DP Full 收束、IP Full 下刷及持久化证明，不为交还召回槽位或 I/E 中的磁带。必须先封存装载范围，再完成并封存范围内全部同步证明，之后才主动释放设备执行权/PR；磁带原位保留。完整设计、作用域、故障与验收边界统一见 [外部设备交还的强制索引同步](../design/media-and-index.md#外部设备交还的强制索引同步)。当前 `library release` 路径尚未证明具备该屏障；现阶段不得将设备释放回执单独作为介质完整同步或满足新合同的证明。

## CLI

使用 `ltfsctl -e "$ENDPOINT" library release "$LIBRARY"` 提交临时交还。命令先显示机械手序列号、目录和跨库多副本池影响，并要求重新输入序列号。`--force` 只跳过输入确认，仍显示影响并执行同样的服务端检查。交还忙碌时返回 `409 busy`，不会创建交还任务或停止普通业务。提交返回 `task_id`，通过 `task show TASK_ID` 查看结果。命令会保存原请求，可用 `library release --request PATH` 重试。`library list` 中已交还的带库仍显示，当前状态为 `released`。

用明确的库序列号、当前 FDB namespace 和自己生成并保存的操作 UUID。以下示例假定已在环境中设好 `ENDPOINT`、`LIBRARY`、`NAMESPACE`、`RELEASE` 和 `RELOAD`。

```sh
ltfsctl -e "$ENDPOINT" -l "$LIBRARY" library release \
  --namespace "$NAMESPACE" --operation "$RELEASE"
ltfsctl -e "$ENDPOINT" -l "$LIBRARY" library handoff-status \
  --namespace "$NAMESPACE" --operation "$RELEASE"
```

外部应用接手须同时满足原设备交还回执和本次封存装载范围的完整索引同步要求；在同步屏障实现并验收前，不得仅凭现行 `released` 回执断言满足完整交还合同。成功回执不证明未装载介质的索引状态。外部应用停止操作并注销其设备注册后，再提交加载并查询原加载回执。

```sh
ltfsctl -e "$ENDPOINT" -l "$LIBRARY" library acquire \
  --namespace "$NAMESPACE" --operation "$RELOAD" --release "$RELEASE"
ltfsctl -e "$ENDPOINT" -l "$LIBRARY" library handoff-status \
  --namespace "$NAMESPACE" --operation "$RELOAD"
```

## Rust SDK 和 HTTP

SDK 用 `FdbClient::preview_library_release` 读取预览，用 `FdbClient::submit_library_release` 提交已确认的 `PreparedLibraryRelease`。HTTP 客户端直接执行以下同一流程：

1. `GET /libraries/{serial}/admin/library/release-preview` 返回 `serial`、`basis` 和 `replicated_pools`。客户端用预览展示影响，保留原 `basis` 和自选非零操作 UUID。
2. `PUT /libraries/{serial}/admin/library/handoffs/{operation}`，设置 `x-tapers-catalog-namespace` 为 `basis.namespace`，提交 `{"action":"release","preview":<原 basis>}`。提交即表示明确确认这份预览。服务端在同一 FDB 事务内核对预览和空闲条件，并在受理时封闭新任务准入。影响或目录有变化时返回 `409 release_preview_changed`。响应丢失后用同一 UUID 和原请求重试，返回原任务回执。
3. 用回执中的 `task_id` 查询 `GET /admin/library-tasks/{id}`。任务完成后也可用原交还回执检查状态。

旧式无预览请求仅可重试已登记的交还。统一接回入口见 [CLI acquire](ltfsctl.md#ltfsctl-library-acquire)。

| 回执或响应 | 含义 |
| --- | --- |
| HTTP 409 `busy` | 设备或管理任务尚忙，未受理交还。已知的阻塞操作 ID 在诊断中。 |
| `releasing` | 交还尚未取得成功回执。空预留观察不能证明其他节点的命令已经结束；结果未知时不得将设备交给外部应用。 |
| `released` | 现行设备释放回执：集群继续保留目录，停止普通设备接管。新增完整索引同步前置条件见上文，尚待实现及验证。 |
| `loading` | 正在重新取得设备并核对库存。 |
| `blocked` | 加载暂停，`detail` 记录设备和原因。设备已发令时，诊断同时列出原 PR 键。`attempt_key` 记录已核验的机械手轮次，不能用它判断其他设备是否已发令。 |
| `online` | 原加载操作的逐设备 PR 和新库存已经核验并发布。设备当前可用性仍取决于各自的多数派许可和 PR。 |
| `failed` | 交还健康检查失败，原因见 `detail`。 |

请求超时后用原 UUID 查询。FDB 的库、池、文件、副本、物理位置引用及历史任务保留。库存重扫可以更新槽位观测。重新加载后执行正常卷访问时须核对实际 LTFS 身份，外部修改过的受管卷需要显式校验或导入。

各设备分别保存原交还步骤和核验结果。命令回应未知时，用原 UUID 查询。现行执行器接续时核验原设备状态，所有设备确认后提交 `released`；目标合同还要求原完整索引同步证明已结清，不能仅凭 PR 观察补齐。

现场确认全部执行器已经停止且已提交的设备命令已经排空后，可在原节点配置上执行离线核验。命令按设备序列号和 FC 端口打开实际设备。现行离线入口匹配原设备范围并确认本集群预留及注册均已释放后，补交设备释放回执；新增同步合同要求同时核验已有的原完整索引同步证明，不得在无执行权的离线补证中写索引或伪造同步结果。

```sh
ltfsd --id "$NODE" --listen "$RAFT_LISTEN" \
  --peer "$PEER1" --peer "$PEER2" --peer "$PEER3" \
  --data-dir "$DATA_DIR" --fdb-cluster-file "$FDB" \
  --verify-library-release-offline "$LIBRARY" \
  --handoff-namespace "$NAMESPACE" --verify-release-operation "$RELEASE"
```

加载遇到部分注册或无法核验原 PR 时，保留原加载 UUID。所有成员及外部访问停止、原设备命令排空，并使用各原注册发起方确认设备注册和预留均已清理后，可以离线重开原加载。核验只读设备。任何预留、注册、设备范围变化或操作 UUID 不符都会拒绝提交。

```sh
ltfsd --id "$NODE" --listen "$RAFT_LISTEN" \
  --peer "$PEER1" --peer "$PEER2" --peer "$PEER3" \
  --data-dir "$DATA_DIR" --fdb-cluster-file "$FDB" \
  --verify-library-acquire-offline "$LIBRARY" --handoff-namespace "$NAMESPACE" \
  --verify-acquire-operation "$RELOAD" --confirm-acquire-commands-drained
```

如果原设备的 sysfs VPD 序列号缺失，可在上述核验命令中为每条已确认属于目标范围的候选路径添加 `--offline-sg-path /dev/sgN`。离线核验会在发出 PR IN 前确认实时序列号、设备类型、路径唯一性及机械手目标端口。显式候选路径仍须读取实时身份，若缓存和实时返回的序列号冲突则拒绝核验并报告路径。

同机其他带库的可能匹配路径缺少缓存时，可用 `--offline-sg-exclude-path /dev/sgN` 授权只读 INQUIRY 身份核验。只有实时身份确认在原设备范围之外才可以排除。身份不明、与缓存冲突、或实际属于原设备范围时，离线核验会拒绝继续。排除路径不会收到 PR IN。

对类型和端口仍可能匹配原设备范围的路径，未实时核验的范围外 sysfs 序列号仅作提示。离线命令也要求为这些路径显式授权身份核验。
这两种路径参数同样可用于 `--activate-logical-library-offline`。

## 逐驱动器设备管理

逐驱动器模式由持有多数派许可和持久预留的机械手周期采集完整库存。库存查询保留最近一次成功采样及其时间。新机械手接管后，旧样本继续显示为历史观测，直到当前轮次发布新的完整样本。发布检查使用同一物理带库的当前机械手声明，交还开始后暂停发布。

显式 `library rescan` 在 FDB 保留原 UUID，机械手将库存、巡检与任务结果原子发布。逐驱动器 HA 下，导入任务已确认装带后，机械手可以在正文核验和目录发布期间独立进行只读库存刷新。导入的原预约、归属及执行权持有至原任务结清；尚未结清装卸、搬带或互斥任务时继续等待。重扫已排队或未结清时，交还立即返回忙碌。交还受理后停止接收新重扫。空池创建、池策略修改和空池删除直接由 FDB 事务执行，可在驱动器和机械手取得执行权前进行。池策略修改与删除沿用原任务回执。

显式搬带固定原条码、源元素和目标元素。目标是存储槽或 I/E 槽。源在驱动器时，源驱动器先独立持有执行许可与持久预留，核对原卷及写入检查点，确认卸载后由机械手移动。设备回执未知时保留原命令检查点，接任者根据完整库存验证原目标。成功搬带的库存和原任务终态一起发布。

冷读在机械手首次观测到原召回后按本地单调时钟计时。达到 `min(请求等待预算 / 2, 5 秒)` 后，机械手把写驱让位资格和原召回 ID 写入 FDB。多驱库让写驱归槽时，仍须有另一台可服务的写驱。机械手地址图与 FDB 启用记录都确认只有一台驱动器时，冷读可在原写批、预约和物理尝试全部结清后让驱。驱动器实读核验原卷与写入边界，再由原退带事务重新检查原写批状态并标记驱动进入排空；若下一写批先获准入，继续等待安全边界。保留原计划、执行权及 PR。该场景的召回检查点沿用原格式，旧执行器会拒绝没有替代写驱的计划，升级和回退前应统一执行器版本并结清在途召回。多副本写入可按原归档操作轮换单台写驱。接管节点沿用已记录的资格。若资格尚未记录，新机械手从首次观测重新等待。未发令请求的兜底清理预算也从当前机械手首次观测起计算。请求按入口自身的超时预算返回。取消只作用于尚未发令的原请求。
