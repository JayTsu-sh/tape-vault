# 物理带库交还与重新加载

FDB writer 可以按机械手序列号把一座受管带库交给外部应用。所有可能取得该库设备执行权的节点须支持交还活动登记。升级期间等各节点切换到支持该协议的版本后再启用交还写入口。交还期间应通过稳定的节点地址或统一入口查询回执，跟随设备执行权的单库 VIP 可能已经撤下。

设备服务使用逐驱动器 FDB 路由。交还先结清原业务和机械操作，由机械手封存实际装载范围。原驱动器沿用现有延迟索引检查点协议结清已登记的欠账，再逐卷读回核对 FDB 的精确 DP Full 和同代 IP Full。空驱动器须独立核验无介质。全部证明封存后才提交 PR 释放。磁带保留在原位置，交还不召回槽位或 I/E 磁带。

已退绕、无法读回或缺少原欠账记录且索引不一致的旧卷会阻塞交还并保留原任务与设备执行权。完整介质合同和实带验收见[外部设备交还的强制索引同步](../design/media-and-index.md#外部设备交还的强制索引同步)。安装此版本前应先结清使用旧协议的交还任务，并升级该库的全部候选执行者。

本次带库生命周期验收核对 tape-vault 自身的索引读回、持久性和交还恢复。独立 LTFS 互读已移出本次验收范围。

## LTO-9 现场验收（2026-12-28）

在 207–209 的隔离 FDB 和 Raft 集群上验证候选 `c1a6ef8`。IBM 机械手 `55L3A7802K19LL01` 和驱动器 `11EB4A80F1` 完成首次取得、空驱交还和原目录接回。交还保留库列表记录并显示 `released`。导入运行时 HTTP 返回 `409 busy`，同时返回原导入操作 ID。

经明确授权，仅初始化 `RC0018L9`，使用原生文件接口向新卷追加 1 MiB。交还前 FDB 记录第 2 代 DP 增量和 IP 欠账。原交还任务 `6f219b4c-6d56-4be4-ba40-5d056a7ddb1d` 强制下刷第 3 代 DP Full 与同代 IP Full，读回封存后才释放驱动器和机械手的 PR。三节点 CDB 记录显示两次索引写入均早于 PR 释放，交还期间没有 LOAD、UNLOAD 或 MOVE。释放后两设备均无预留或注册键，磁带仍在原驱动器。原目录接回后对测试文件做了实带读回，SHA-256 与原文件一致。

在同一卷上再次交还时，封存范围后停止原执行节点。接任节点读到了同代 Full，但 `c1a6ef8` 的重新加载校验拒绝了 `releasing` 状态，原任务 `9a33bbf5-19fb-4ab7-9e7c-98a0aefe8732` 停在等待驱动器核验，设备 PR 仍由隔离集群持有。修复在恢复会话前比对当前写驱归属、原封存驱动器、条码、卷 UUID 和完整的 FDB DP 索引身份。交还仍须独立读回同代 DP/IP Full。

三台隔离节点升级至 `c459984` 的未优化验收构建后，未重提请求。原 UUID 由新的设备轮次完成，随原交还任务持久化的索引仍是第 3 代。停主和恢复窗口的 CDB 记录均无索引写入、文件标记写入、MAM 写入或介质移动。释放后两设备均无预留或注册键，`RC0018L9` 仍在驱动器中。模拟回归另覆盖索引读失败、索引代次落后及设备释放回执丢失后的原请求核验。

候选 `2b76e74` 使用独立的新 FDB 复验零带库启动和真实首次纳管。导入既有 `RC0018L9` 时，交还返回 `409 busy` 及原任务号。导入后在磁带仍装载的情况下提交交还 `7704e44e-5506-41db-930d-259f5d1160e8`。现场记录有介质核验和 4 次 PR OUT，交还窗口没有 LOAD、UNLOAD 或 MOVE。机械手与驱动器的全部 PR 均清空，`library list` 显示 `released`。原目录接回后读回既有 1 MiB 文件，SHA-256 与上次验收一致。带库旧隔离目录单独保留。

## CLI

使用 `ltfsctl -e "$ENDPOINT" library release "$LIBRARY"` 提交临时交还。命令先显示机械手序列号、目录和跨库多副本池影响，并要求重新输入序列号。`--force` 只跳过输入确认，仍显示影响并执行同样的服务端检查。交还忙碌时返回 `409 busy`，不会创建交还任务或停止普通业务。提交返回 `task_id`，通过 `task show TASK_ID` 查看结果。命令会保存原请求，可用 `library release --request PATH` 重试。`library list` 中已交还的带库仍显示，当前状态为 `released`。

用 `ENDPOINT` 指定集群入口，用 `LIBRARY` 指定机械手序列号。提交后从响应中读取实际任务号：

```sh
release=$(ltfsctl -e "$ENDPOINT" library release "$LIBRARY" --request ./release-request.json)
ltfsctl -e "$ENDPOINT" task show "$(jq -er .task_id <<<"$release")"
```

外部应用接手须同时满足原设备交还回执和本次封存装载范围的完整索引同步要求；历史回执缺少 `media_proof_required` 时，只能确认原设备交还状态。成功回执不证明未装载介质的索引状态。外部应用停止操作并注销其设备注册后，再提交加载并查询原加载回执。

```sh
acquire=$(ltfsctl -e "$ENDPOINT" library acquire "$LIBRARY" --request ./acquire-request.json)
ltfsctl -e "$ENDPOINT" task show "$(jq -er .task_id <<<"$acquire")"
```

## Rust SDK 和 HTTP

SDK 用 `FdbClient::preview_library_release` 读取预览，用 `FdbClient::submit_library_release` 提交已确认的 `PreparedLibraryRelease`。HTTP 客户端直接执行以下同一流程：

1. `GET /libraries/{serial}/admin/library/release-preview` 返回 `serial`、`basis` 和 `replicated_pools`。客户端用预览展示影响，保留原 `basis` 和自选非零操作 UUID。
2. `PUT /libraries/{serial}/admin/library/handoffs/{operation}`，设置 `x-tapers-catalog-namespace` 为 `basis.namespace`，提交 `{"action":"release","preview":<原 basis>}`。提交即表示明确确认这份预览。服务端在同一 FDB 事务内核对预览和空闲条件，并在受理时封闭新任务准入。集群标识、影响或目录有变化时返回 `409 release_preview_changed`。若协调服务器变更导致 FDB 集群连接标识更新，先查询原任务。原任务尚未受理时，重新读取并确认预览。响应丢失后用同一 UUID 和原请求重试，返回原任务回执。
3. 用回执中的 `task_id` 查询 `GET /admin/library-tasks/{id}`。任务完成后也可用原交还回执检查状态。

旧式无预览请求仅可重试已登记的交还。统一接回入口见 [CLI acquire](ltfsctl.md#ltfsctl-library-acquire)。

| 回执或响应 | 含义 |
| --- | --- |
| HTTP 409 `busy` | 设备或管理任务尚忙，未受理交还。已知的阻塞操作 ID 在诊断中。 |
| `releasing` | 交还尚未取得成功回执。空预留观察不能证明其他节点的命令已经结束；结果未知时不得将设备交给外部应用。 |
| `released` | 集群继续保留目录，停止普通设备接管。新交还须先封存完整索引证明。 |
| `loading` | 正在重新取得设备并核对库存。 |
| `blocked` | 加载暂停，`detail` 记录设备和原因。设备已发令时，诊断同时列出原 PR 键。`attempt_key` 记录已核验的机械手轮次，不能用它判断其他设备是否已发令。 |
| `online` | 原加载操作的逐设备 PR 和新库存已经核验并发布。设备当前可用性仍取决于各自的多数派许可和 PR。 |
| `failed` | 交还健康检查失败，原因见 `detail`。 |

请求超时后用原 UUID 查询。FDB 的库、池、文件、副本、物理位置引用及历史任务保留。库存重扫可以更新槽位观测。重新加载后执行正常卷访问时须核对实际 LTFS 身份，外部修改过的受管卷需要显式校验或导入。

各设备分别保存原交还步骤和核验结果。命令回应未知时，用原 UUID 查询。执行器在封存本次介质证明后核验原设备释放状态，全部设备确认后提交 `released`。

现场确认全部执行器和外部设备访问已经停止，且已提交的设备命令已经排空后，可在原节点配置上执行离线核验。命令按设备序列号和 FC 端口打开实际设备。离线入口只在原索引证明和设备释放范围已封存时恢复原 UUID，并核验全部设备的预留和注册均已释放。

```sh
ltfsd --id "$NODE" --listen "$RAFT_LISTEN" \
  --peer "$PEER1" --peer "$PEER2" --peer "$PEER3" \
  --data-dir "$DATA_DIR" --fdb-cluster-file "$FDB" \
  --verify-library-release-offline "$LIBRARY" \
  --handoff-namespace "$NAMESPACE" --verify-release-operation "$RELEASE" \
  --confirm-release-commands-drained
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
