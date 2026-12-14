# 共享 I/E MOVE 剩余实现计划

以 [共享 I/E MOVE 设计](../../docs/shared-ie-media-move.md)、[ADR 0006](../../docs/adr/0006-shared-ie-slots.md) 和 [可信网关契约](../../docs/reference/shared-ie-gateway.md) 为准。现有普通 MOVE 和已保存的任务继续走原接口。新共享操作经过既定可信认证网关，按原管理域、操作者、请求身份及设备事实恢复。

共享批次只接受一个可选的 `-l`，物理库序列号和逻辑库 UUID 二选一。按交接代次收回单盘时只指定物理库，FDB 固定原逻辑库。回归覆盖等槽取消、锁站期间身份争议、门代次失效、32 盘批次跨事务重放、退带及归槽撤权、慢授权恢复后的设备命令次数。

每个步骤先通过调用入口写一个能失败的用例，再实现使其通过的最小路径。管理操作从现有可信 Unix HTTP 入口观察，机械流程从受管执行器与 SimLibrary 的库存和命令记录观察。跨事务竞争使用隔离 FDB，CLI 和 SDK 核对同一服务端回执。模拟器覆盖的设备能力单独记录，真实带库的能力验证需要现场授权。

| 步骤 | 依赖 | 首个失败用例与完成条件 |
| --- | --- | --- |
| 1. 自动发现全部物理 I/E | 可信网关、当前执行权和完整盘点 | 无布局申请即可出库并收回。重复盘点保持代次，拒绝旧名单字段。所有逻辑库共用地址，逐操作检查归属，保留交接与隔离。 |
| 2. 受理单盘共享出库 | 1 | 服务端先签发并持久绑定原存储位置和在位凭证，再受理原请求。测试同码离开后返回不会刷新旧凭证，重试命中原任务，实时授权撤回时零新发令。 |
| 3. 完成受管出库和等槽 | 1、2 | 受管执行器锁站、验证原源并在提交原 MOVE 意图后发令一次。核对到位后同事务保存终态和待取占用。覆盖空槽不足、队限、等待期限、取消抢先、回执丢失、失权和同码换带。 |
| 4. 受控取放与核对 | 1、3 | 按实际锁域核权并消费一次开门许可。取带关门后按原交接释放槽，放带生成独立放入代次，异常介质可按核对记录受控取空。覆盖相邻槽变化、未消费许可撤回、门开换主和迟到回执。 |
| 5. 入库和收回 | 2、3、4 | 原交接收回及旧带入库限定原库，新带限定目标库，按当前可用性选槽。验证同代次认领竞争、跨库拒绝、历史覆盖不完整、零格式化副作用和失证后保留原占用。 |
| 6. 归槽凭证与跨库持久批次 | 2、3、5 | 准备持久返回 `batch_id` 和按输入顺序的 `item_id`。首次执行在 202 前绑定源路径、在位或装载代次，驱动器归槽绑定可信 home。CLI、SDK、HTTP 使用同一回执，支持重启续建、逐项取消与整批取消鉴权。验证同码换库、旧装载代次过期、部分创建后重启和发令竞态。 |
| 7. 交还、接管与配置迁移 | 3、4、5、6 | 冻结新搬运和门许可，逐项结清或保留原检查点。接管先核对原所有者、锁态、在途命令及门事件，然后按交接清单对账。恢复失去连续性的源和装载代次，补齐旧直出安全结清、逻辑库可见性、通知、审计和完整故障矩阵。 |
| 8. 现场启用与验收 | 1–7、现场授权和设备证据 | 实测物理锁域、方向、可读锁态、锁定时搬运、门事件连续性、掉线换主及解锁。仅启用能提供相应方向完整证据的设备能力。 |

每步记录红灯和绿灯命令、可观察结果、已覆盖故障、尚缺的验证。软件最终检查包含格式、工作区测试、全目标编译、全特性 Clippy 和设计对照。交接记录从本页跟踪未完成项。

## 9929d2b 实机回归

[三节点 B 库纯机械验收](physical-9929d2b.md)已完成。自动登记全部五个 I/E，两个共享槽同时保留交接，验证批次取消、到位后换主、原代次归槽与回执重放。未实测的场景见验收记录。

## 自动共享修订（代码基线 fc417f4）

- **启用** 在可信网关的当前机械手发布完整库存时自动登记全部物理 I/E。内置入口首次采用纯机械模式，外部入口首次采用受控模式。普通使用取消布局申请、逐槽授权及独占恢复，离线维护保留模式变更和历史核验。
- **复现** 跳过布局申请运行隔离 FDB 的 `robot_only_roundtrip_without_controller_extensions`，旧实现返回空列表，101 号槽断言得到 `Null`。新实现能直接暂存和收回，逻辑库不再持有独占 I/E。
- **复审** 验证错误时索引与布局一并回滚，保留仅有 I/E 的原库身份，保护直接归属历史。受控放带跳过无导入能力的空槽，继续按整个站门范围授权。布局不符时丢弃已明确拒绝的库存样本，后续重新盘点。
- **回归** 初次联测发现把只读失权错误包装为事务错误，导致 HA 测试不再收到原始 `OwnerFenced`。将事务回滚保护限定到可能写入的步骤后，原交还回执和新回滚测试均通过。
- **软件结果** `cargo test --locked --workspace -- --test-threads=1` 通过 1195 项，失败 0，默认忽略 200 项。另跑 13 项隔离 FDB 联测全部通过，包括自动登记回滚、双槽受控放带预选、纯机械往返、站门与换主、逻辑库启用、整库交还。HTML 在 1440 和 390 像素宽度均无溢出或断链。
- **验收边界** 本轮仅软件验证。下方 B 库记录来自显式配置 102 的旧版本，不能作为自动共享实机验收依据。新开发版不读取旧槽位映射。

## 动态归槽修订（设计基线 51d02f5）

验收以真实 Unix 网关回执、隔离 FDB 中的原请求和 SimLibrary 的库存及发令计数为准。

| 工作项 | 实现边界 | 验收 |
|---|---|---|
| 单一动态归槽规则 | 在线自动登记，模式切换或历史审核时离线核验设备，无旧目录迁移 | 不兼容的开发格式拒绝读取，出库确认时释放存储源 |
| 出库与历史 | 确认到位后释放存储源，保留 I/E、条码和历史归属 | 新带复用已释放槽，原交接清理不影响新使用者 |
| 入库和收回 | 优先最近合格地址，按同库地址排序，排除占用、异常、预约和驱动器回程槽 | 原位被占时选其他空槽，满库等待，入库后下一次装载使用实际位置 |
| 纯机械回程 | 按库保障回程容量，发令前固定目标 | 原槽复用后归槽，失证接管不重选、不重复发令 |
| 验证 | 全仓串行、隔离联测、格式、全特性编译、Clippy 和差异检查 | 软件与真实设备结果分开记录 |

### 本轮实现和验收记录（2026-12-13）

- **复现。** 隔离 FDB 中运行 `robot_only_roundtrip_without_controller_extensions`，原槽 1001 复用后收回返回 `original_handoff_unavailable`。修复后仍凭原交接收回到 1003，重复查询不新增 MOVE。
- **归槽与驱动器。** 受控模拟先取走 T001、T002，再用其他介质占用 1001。T001 实际入库到 1002，后续驱动器装卸也使用 1002。新带 T003 使用 1003。满库用例须实际填满所有合格槽，释放 1004 后，等待项使用 1004。
- **并发与取消。** 区分直接受理和批次准备。直接请求在提交时复核来源和目标，遇到同库入库占用时登记等待，收回沿用 `move` 权限。批次在派发时选槽。原执行计划与机械执行权在同一事务固定，保留原交接到确认收回。纯机械暂存按本库有效交接计数，改划和分配不能挤占回程容量。
- **开发版本简化。** 删除旧格式读写和历史迁移。单一格式标记只隔离不兼容程序。原交接阶段直接决定存储源占用，不再单独保存释放标志。测试先证明已废弃的开发格式仍可读，再验证该格式被拒绝。
- **验证结果。** `cargo test --locked --workspace -- --test-threads=1` 通过 1193 项，失败 0，默认忽略 199 项。另用独立 FDB 实例逐项运行 12 项联测，全部通过。覆盖两个网关场景、身份互斥、完整位置代次、MOVE 日志、原预约、历史归属、排队、逻辑库启用、离线交还和驱动器 HA。每项独立启动和退出 fdbserver，结束后无残留进程。格式、全目标全特性编译、Clippy 和差异检查通过，Clippy 告警相对基线无新增。
- **环境边界。** 受控取放和门事件仅在 SimLibrary 验证。真实环境使用单一系统管理的 B 库，只启用纯机械模式。

### 先前版本单一归槽规则与 B 库实机验收（2026-12-13）

- 已移除固定归槽分支、开发版本双读、迁移扫描和相应回执字段。仅在发布共享布局时标记共享路由，拒绝旧的两种开发编码，保护原生独占路径。旧交接通过自身阶段确定实际持有的预约。
- 工作区串行测试 1193 通过、0 失败、199 默认忽略。12 项独立 FDB 联测通过。三台目标主机分别在隔离网络及设备环境运行 11 项客户端、网关及 SimLibrary 测试，全部通过。全目标全特性检查、格式、Clippy 和差异检查通过，未新增告警。
- 三节点替换服务并核对运行文件摘要一致。B 库起始没有共享布局，完成整库交还、离线盘点、发布与回执重放、重新上线。纯机械模式只配置 I/E 102，清洗带所在的 101 不变。
- 未分池数据带从 1005 到 102 再到 1005 共两轮。首轮确认交接后换主，原交接仍有效，旧准备凭证被拒绝。通过新请求收回，重放原请求无重复动作。混合批次分别返回 `already_at_ie`、`waiting_resource` 和 `tape_online`，等槽项取消成功。归槽后再次请求返回 `already_home`。
- 第二轮发令后、结果未确认时正常停服换主。原批次随后确认成功，重放得到相同回执。两轮交接代次不同，三个节点日志中四个操作 ID 各出现一次 MOVE 发令。最终三节点盘点一致，8 盘位置和池归属与操作前一致，驱动器均空，无在途任务和共享槽预约。
- 现场为未划分逻辑库的纯机械布局，原槽两次都空闲。原槽复用后改投其他空槽、逻辑库隔离、受控取放及断连故障在软件环境验证。未在实机注入掉电、强制换带或控制器门事件。运行期间须保持机械手独占，禁止人工取放。

## 先前版本进度（动态归槽修订前）

- 步骤 1 至 5 已接通并在隔离环境验证共享布局、存储槽凭证、出库等槽、受控取放、旧带收回和首次入库。配置迁移保留原布局代次，并支持显式独占恢复。
- 步骤 6 已接通跨库持久批次，并补齐驱动器装载代次、原 home 和独立驱动器卸载检查点。原凭证在同码重装后失效。
- 步骤 7 已接通整库清单、原占用隔离、受控取空后的身份结清、相邻槽恢复以及旧直出人工证据结清。出库到位回执前原带被取走时，控制器证据可结清原交接。若同槽已放入新带，同一事务登记独立放入代次。隔离回归覆盖原操作重放、源代次变化、授权撤回、接管和原回执。
- 步骤 8 等待现场设备及独立授权。真实传输需要验证站锁、锁域、门事件连续性、装载凭证和换主。故障矩阵的现场边界仍待验证。

## 续做记录

- 可信 Unix 入口已接入批次准备、提交、查询及逐项或整批取消。Rust SDK 和 CLI 使用同一持久准备回执。源在位凭证绑定原操作者、物理库、逻辑库和原介质。出库执行、等槽、到位、解锁及后继任务共用原机械 gate。
- 已取消逐槽授权和独占恢复。逻辑库删除仍检查历史归属，存储槽改划仍检查活动引用和回程容量。
- 已增加整库交还清单申请与取得时隔离。使用清单需要完成原动作和门锁清理。现场仍需验证真实设备的物理互锁、事件连续性与设备执行权切换。
- 驱动器归槽已接入原批次和受管 UNLOAD/MOVE。准备、受理和发令使用原装载代次与可信 home，换装后的同码介质须签发新凭证。原回执和到位库存同事务保存。
- 新增受控取空结清和旧版直出证据结清。取空用原实物身份和空槽代次释放原交接。相邻槽仍有原在位代次时，可恢复原等待取带记录。旧直出额外由部署授权服务核对独立设备证据，零补发机械命令。
- 共享机型与固件的现场启用等待设备证据。真实环境部署与现场验收放在后续阶段。

## 软件验证

- 存储槽准备和批次提交用例分别先验证了入口缺失时的 404。扩展联测复现入库后立即出库时的凭证发布竞态，修复后在同一事务提交到位库存、存储在位凭证及入库阶段。
- 最终端到端用例覆盖原请求重放、撤权、取消、同码回位后旧凭证失效、槽满等候、受控取放、旧带和新带入库、原交接收回、同码重插隔离、核对取空，以及携占用清单完成交还和重新取得。运行于独立 FoundationDB 实例和 SimLibrary。
- 全仓串行测试 1181 项通过、189 项默认忽略。格式、全目标全特性编译、Clippy 和差异检查通过。日志在 `/tmp/tape-shared-ie-complete-uh3YYwz7/`。


### 本轮隔离验证

- `reconciliation-red.log` 记录人工结清入口缺失时的 404。`drive-gateway-final.log` 记录归槽已发令而源装载检查阻止回执结清的测试失败。修复后，只有 MOVE 发令前要求原装载代次，到位使用原介质身份。
- 工作区串行套件 1181 项通过，189 项默认忽略。七项隔离 FDB 和 SimLibrary 回归通过，覆盖认证网关与实际归槽、旧直出三种证据结论、原预约与相邻槽恢复、存储在位代次、逐设备交还、整库 HA 和机械检查点。网关联测最终结果为 `gateway-final-retry.log`，其余结果为 `pickup-*.log`。
- 日志目录为 `/tmp/tape-shared-ie-finish-46hwHzi7/`。整库 HA 在高负载并行运行时两次遇到已有的格式化阶段超时，单独运行通过。
- 全目标全特性 `cargo check`、`cargo clippy`、格式及差异检查通过。Clippy 保留仓库已有告警，扩展原执行入口也触发参数数量告警。


### 同槽换带与软件故障验证

`unix_gateway_requires_peer_identity_and_current_authorization` 从公开网关提交原请求，使用隔离 FDB 和 SimLibrary。它验证发令后无到位回执的场景中，旧带取走、新带放入、库存更新和原发令证据之间的绑定。红灯在原接口返回 `400 invalid_ie_reconciliation`。绿灯验证证据缺失、库存变更及 FDB 停顿均保留原占用，恢复后并发重放同一回执，旧批次成功且新带有唯一待认领代次，MOVE 计数为 1。

| 软件故障边界 | 验证入口 |
| --- | --- |
| 预约提交前后、重复受理、取消、事务冲突 | 可信网关端到端、`physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity`、`library_task_exclusion_is_durable_scoped_and_never_repairs_missing_ownership` |
| 发令前撤权、原在位或装载失效、旧驱动器直出、换主 | 可信网关端到端、`published_storage_placement_changes_after_same_barcode_leaves_and_returns`、`legacy_drive_export_closes_only_without_a_command_intent` |
| LOAD、UNLOAD 与机械意图、断链后恢复 | `s3_get_recalls_two_cold_volumes`、`s3_cold_get_recovers_original_move_after_changer_takeover`、`drive_ha_cutover_and_releases_every_device_with_the_original_receipt`、`native_group_reclaim_homes_parked_cartridge_after_lost_unload` |
| MOVE 成功但回包丢失、拒绝、结果无法确认 | `drive_ha_cutover_and_releases_every_device_with_the_original_receipt`、`media_move_journal_keeps_original_plan_and_gate_until_confirmed`、`physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity` |
| 设备复位、PR 丢失及迟到回执 | 工作区内 SimLibrary、设备许可和 Raft 协调测试；隔离带库交还与各驱动器回归 |
| 成功回执提交前后、FDB 不可用及重放 | 可信网关端到端暂停隔离 fdbserver、`s3_put_stops_device_mutations_when_fdb_is_unavailable`、`s3_put_recovers_original_batch_after_lost_s4_reply` |
| 人工取带观测、同槽换带、相邻槽恢复和数据范围 | 可信网关端到端、`physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity` |
| 交还、配置迁移或重新取得 | 可信网关端到端、`offline_release_verifies_the_original_device_scope`、`logical_activation_requires_original_release_and_stable_inventory`、`drive_ha_cutover_and_releases_every_device_with_the_original_receipt` |

本轮软件验证使用本机隔离的 FoundationDB 7.3.69 和 SimLibrary。日志目录为 `/tmp/tape-shared-ie-pr-wt9p91gn/`，中断后的验证在 `resumed/`。`replacement-red.log` 保留 400 红灯，`resumed/unix_gateway_requires_peer_identity_and_current_authorization.log` 保留最新暂停注入和并发重试绿灯。

- `cargo test --workspace -- --test-threads=1` 通过 1181 项，189 项默认忽略，失败 0 项。
- 格式、差异检查、全目标全特性编译及 Clippy 通过。与前轮 Clippy 日志相比消除了 4 处参数数量告警和 1 处可合并条件告警，未增加告警。
- 隔离联测 36 项通过。主矩阵 23 项覆盖共享 I/E、原搬运检查点、逐驱 HA 和相关 S3 流程。扩展 13 项覆盖回收、原生 CLI、FUSE、复制写入、节点计划和介质初始化。逐项记录见 `resumed/final-isolated-results.tsv`，S3 断链最终结果见 `resumed/lease-s3-outage.log`。
- 在上游 `6f8832d` 上复现双卷重命名及逐驱回收的夹具超时。修正客户端重试窗口参数顺序，延长模拟回收和受负载影响的测试等待。模拟执行器只授予一次许可，许可期限覆盖整条回收用例的等待预算。隔离节点计划恢复夹具补齐冻结屏障的带库序列号。
- 三项逐驱回收在各自的 FDB 实例上通过，覆盖原初始化计划、组内容保全和丢失 UNLOAD 回执后的安全归槽。原生 CLI 双卷重命名和本机 FUSE 写入、覆盖、改名、删除也通过。最终串行和静态检查见 `resumed/lease-workspace.log`、`resumed/lease-check.log` 与 `resumed/lease-clippy.log`。

## 2026-12-12　PR #81 复审

基线为 `6f8832d`，复审开始时 PR 指向 `56cef42`。仅使用回环监听、私有 FDB 7.3.69、SimLibrary 和本地测试挂载。未访问真实设备或生产服务。

| 核对路径 | 失败证据与回归条件 |
| --- | --- |
| 原放入代次 | 原先带代次的请求被当成未知字段。现在网关拒绝过期代次，SDK 拒绝回执代次不符，恢复沿用原检查点。 |
| 预约与取消 | 锁站期间取消原先未标记 `cancel_requested`。取消先阻止发令，原执行者或接管者结清原锁后才能释放预约。 |
| 门周期和换主 | 未开门时换主曾返回 `FenceFailed`。按机械手代次与控制器证据封存原开门意图，无认领记录的隔离槽通过受控取空核对。 |
| 入库与实物 | 缺发放证明的首次入库原先返回 202。现须由授权服务核实，历史与实物冲突时停止。满库时保留有界认领并支持取消。未划分物理库测试拒绝错误序列号并验证原 home。 |
| 入向回执丢失 | 原先不识别入向独立证明。测试分别验证原 MOVE 未执行、同码异物、证据不足、已到位和回执重放。使用原锁、原命令与当前库存，核对期间不补发 MOVE。 |
| 回收执行权 | 逐驱检查点曾误用整库 owner 校验，原探测还会将双驱执行代次与目标驱动器 PR 轮次比较。改为同事务校验原父任务及当前双驱声明，另验设备许可、PR 和原写入者回执。 |

全仓执行 `cargo test --workspace -- --test-threads=1`，1182 项通过，0 项失败，190 项默认忽略。通过 `cargo fmt --all -- --check`、`cargo check --workspace --all-targets --all-features`、`cargo clippy --workspace --all-targets --all-features` 和 `git diff --check`。与上轮 Clippy 日志相比，告警文本与数量相同。

[37 项隔离联测](review-81-results.tsv)最终逐项通过。每项使用独立 FDB 目录和端口，按完整测试名执行。暂停 FDB 的用例只接收本轮子进程 PID。进程结束后确认没有残留 fdbserver。首轮并行时部分 S3 与整库用例超时，改为逐项复测。回收临时盘须满足完整索引核验的空间预留，本轮使用有 335 GiB 可用空间的本地分区。内核 FUSE 用例需要本地 tape-fuse 与 fusermount3。卸载后读取另一文件曾出现 NoLeader，清理临时数据后诊断构建和正式测试构建分别通过，尚未确定该间歇性失败的原因。

未部署到现场，未验证真实门锁、机械手接管或生产授权服务。以上结果只覆盖所列软件场景。

## 2026-12-13 PR #81 第二轮复审

从 `30b5382` 继续核对短命令、实物换标与争议、FIFO 认领、原位 MOVE 和交还清单。按 code-review 的规范与设计两条线复审后，限制环境默认值适用范围，要求新 MOVE 显式指定目的地，用同一文件原子发布原凭证，旧入库请求仅重放。实物冻结可引用不同旧码，已交还的旧版清单仍可按原 release 接管。接口和部署授权要求见[网关契约](../../docs/reference/shared-ie-gateway.md)。

全仓串行测试 1184 项通过，0 项失败，191 项默认忽略。格式检查、全目标全特性编译、Clippy 和差异检查通过。Clippy 与上一轮的 199 条告警按文本和频次比较无变化。回环网关检查了短命令、权限模式 0600、请求重放、缺少目的地时零请求及非共享命令显式端点要求。

与编译和全仓测试同时运行时逐驱分配超时一次，网关入库返回 409 一次。受理改为容许单纯刷新观测时间戳，保留全部路径和代次校验，补充同一放入代次重新观测的回归测试。不能据此确认两次失败的唯一原因。最终各阶段分开执行，下列 12 项均在独立回环 FDB 和模拟环境逐项通过，结束后无残留 fdbserver。上一轮的 37 项记录保留，本轮未重复所有无关的 S3、FUSE 与回收用例。

- `daemon::executor::library_handoff::tests::drive_handoff::drive_ha_cutover_and_releases_every_device_with_the_original_receipt`
- `daemon::multilib::tests::drive_ha_restores_compacted_whole_library_control`
- `managed_catalog::control::management::moves::tests::legacy_drive_export_closes_only_without_a_command_intent`
- `managed_catalog::control::management::exclusion::tests::library_task_exclusion_is_durable_scoped_and_never_repairs_missing_ownership`
- `daemon::executor::library_handoff::tests::logical_activation_requires_original_release_and_stable_inventory`
- `managed_catalog::control::management::moves::tests::media_move_journal_keeps_original_plan_and_gate_until_confirmed`
- `daemon::executor::library_handoff::tests::drive_handoff::offline_release_verifies_the_original_device_scope`
- `managed_catalog::control::management::shared_ie::tests::physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity`
- `daemon::executor::management::published_storage_placement_changes_after_same_barcode_leaves_and_returns`
- `daemon::http::shared_ie_gateway::tests::unix_gateway_requires_peer_identity_and_current_authorization`
- `managed_catalog::control::management::shared_ie::tests::physical_only_ie_binds_intake_to_its_serial_and_preserves_history`
- `managed_catalog::control::management::shared_ie::intake::waiting::fifo_keeps_legacy_claims_and_ends_only_the_frozen_deposit`

本轮未部署，未访问真实带库、生产环境或外部授权服务。已分池或另有 home 绑定的介质不能直接换标。真实门锁、控制器证据和现场接管仍未验收。

## 2026-12-13 单套 HA 集群内置入口

- 内置入口使用本机 root 和集群共享管理员身份。首次初始化在设备锁、集群端口和 Unix socket 可用之后执行。并发初始化复用同一身份，外部模式与本机模式竞争时只允许一种模式成功。离线核验不能创建身份。
- 全仓串行测试通过 1193 项，忽略 198 项。另跑 7 项隔离 FDB 联测，覆盖原生 MOVE 日志、槽预约、FIFO、历史、外部网关、内置身份和模式竞争。三个实验节点在独立网络与设备命名空间分别运行 10 项测试，均通过。
- 三节点 B 库统一切换新版服务。内置域一致，非 root、伪造身份和异域请求均拒绝。真实库未发布共享布局，出库批次返回 `source_unverified`。三个节点重放同一检查点，返回相同批次与项目回执，取消终态项没有创建新任务。
- 原生 MOVE 实带从存储槽 1005 出至 I/E 102，再归还 1005。三节点查询原任务均为 confirmed。8 盘位置和归属恢复，两驱空闲。重启空闲执行节点后由另一节点接管，原生回执、共享批次回执和内部身份均未改变。节点时钟相差约 70 秒，跨节点创建和完成时间之差不能作为机械耗时。
- 真实共享出入库、受控门周期和在途接管尚未通过现场验收。不得用原生往返或模拟器代替。内置管理员不提供独立介质来源见证。

## 2026-12-13 设备凭证核验与在途接管

- 离线布局发布增加站锁、I/E 代次、开门范围和跨授权库存稳定性检查。隔离测试分别覆盖站门已开、他人持锁、授权时开门后又关闭、当前证据与换主旧证据。只读 `library shared-ie` 报告当前库存凭证，未发布布局时也可查询。
- 最终全仓串行 1193 通过、198 忽略。首次与编译并行运行的范围读取测试超时，原超时设置下全套重跑通过。独立 FDB 联测 15 项通过，三台主机另外各通过 10 项隔离测试。格式、全目标全特性 check、Clippy、release 构建和 diff 检查通过，保留已有告警。
- 三节点切换新版，程序摘要 `803a22f6460810feb78d8698cf0e3fb652f03d194be94d81ede9a793e14c36bd`。节点间用已有本地时源渐进校时，最终并发采样含往返误差上界约 31 ms。未校验外部 UTC 精度。
- 原生实带 MOVE 在 moving 阶段正常停止执行节点。代次 16192195 切至 16212650，接任者按原 ID 和原计划确认 1005 → 102。跨节点提交归槽 102 → 1005。三节点确认两笔原任务，应用日志每个方向各一次搬带调用。8 盘位置和归属恢复，双驱空闲，无在途任务。
- 实库 3573-TL 固件 1621 的 REPORT SUPPORTED OPERATION CODES 列出 1Eh、A5h、B8h，未列出 1Bh。对 1Bh 的单项支持查询报告 Illegal request，未发出开门指令。当前有效库存有 5 个 I/E 元素，未提供在位代次样本或独立存储槽介质身份。共享批次按原请求返回 source_unverified，接管前后回执不变。未发布共享布局，真实共享 MOVE 正向未通过。按本轮范围排除真实受控取放。

## 2026-12-14 共享 I/E 复审与验收边界

- 开发阶段只维护一种完整交还快照。核对每个槽的全部事实，禁止只比较案件 UUID。排队使用 FDB 分配的正序号，缺序号时拒绝派发。此前记录中简版快照和按槽地址兜底的做法已取消。
- 验证归槽时分别检查原 home 被占用、身份争议挡下 UNLOAD、设备失权和换主。只有确认未发令时才允许按原命令结清。原操作结果不确定时保留占用，限频发布只读库存，禁止补发机械命令。
- 验证同一放入代次不能重复认领，整库忙时等待项仍按期限结束。多槽关门后分别核对有效取空和异常条码，查询结果须能定位原入向任务及命令。
- 布局申请与离线应用均须核验显式历史清单，包含空数组。没有独立见证时省略清单。仅允许在已交还且没有占用的原清单上记录已应用的布局代次。
- 本轮范围为隔离 FDB、SimLibrary、临时 Unix socket 和 CLI 故障注入。未部署到现场，前一节关于实库共享 MOVE 的验收结论不变。
- 软件回归通过。全仓串行通过 1,213 项，默认忽略 201 项。另跑 21 项隔离联测均通过。三个网关场景共用专用测试线程，修复其中两个调试构建用例的栈溢出。目录同步连续失败三次时，客户端未连接网关，原请求内容保持不变。
