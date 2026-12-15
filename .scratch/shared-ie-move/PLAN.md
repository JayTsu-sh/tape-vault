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

## 2026-12-14 按系统不变量验收 PR #81（从 c995e44 起）

| 状态机 | 失效原因和必须维持的条件 | 结清条件及对应回归 |
| --- | --- | --- |
| 站门与隔离 | 将全站单一事件误作目标槽的必要条件，导致邻槽异常抹去有效取走证明。必须在完整原周期内逐槽核对事件顺序、实物 UUID 和在位代次。 | 原取走证据只结清原预约，邻槽仍隔离。不同实物先取后放须在同一事务结束交接和登记新带。验证正常取带、同时多槽变化、同码重插和身份冲突。 |
| 开门准入 | 旧库存可受理相邻槽，严格归一化异常样本却会使未开门任务始终占库。许可发出前的确定冲突必须以拒绝回执结束。 | 同一执行轮先拒绝邻槽取带，再受控取空异常槽。核对未开门和原预约仍可使用。授权故障、开门后未知结果不能按预检拒绝处理。 |
| 无主槽检查 | 原取空回执绑定旧代次，失效后仍占据唯一检查入口。没有原交接、放入或待恢复取带凭证时，核实新的物理代次后才可用新门周期替换旧证据。 | 保留原审计证据，旧周期不能释放新代次。重新检查后核对 `unclaimed_slot_empty`。有主的槽仍要求原实物证据。 |
| 身份争议 | 将争议涉及的 UUID 误当作标签双向绑定。冻结与解除不得转移身份，争议对象的见证不能授权另一个实物。 | 检查原实物重新可核验、冲突实物仍被拒绝。原实物另取新证据后才可确认特定标签或归槽操作。 |
| 等槽与派发 | 已确认的归属冲突被当成整轮事务错误。按单项结清且不能释放其他认领。 | 首项 `claim_ended` 后，同轮派发下一盘。入库和受控收回都经过锁站、到位和解锁。批次原交接失效时只拒绝对应项。 |
| 发令与恢复 | 未发令事实在首次异步保存前可能丢失。证明只属于原执行轮、操作、命令和锁。 | 预检失败后取消写入，原轮只重试证明，拒绝原请求并释放原锁。核对 MOVE 为零。出库按原命令补证，驱动器归槽还要求装载代次。结果未知须保留原占用并核验。 |
| 物理视图 | 将介质预约生命周期等同于站锁生命周期。到位与解锁是不同提交点。 | 交接或放入索引消费后仍显示解锁、原代次和操作号。原锁确认释放才移除显示。 |

交叉核查覆盖出库、入库、原交接收回和驱动器归槽的准入、发令、到位及异常退出。机械布局无人工门周期，驱动器归槽保留原装载记录及具体回程槽。禁止从超时、任务取消、换主或当前槽为空单独推导未发令。

### 状态机回归入口

- `malformed_neighbor_refuses_pickup_then_inspection_and_replacement_settle` 走实际机械手执行器和模拟站门，验证坏码拒绝、取空、更换实物、同码新隔离及旧回执重放。
- `physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity` 通过原预约核对身份、跨标签争议、邻槽异常、取出条码不符、重复事件和不完整事件。错误事件分支在独立事务中验证后回滚。
- `automatic_ie_discovery_is_atomic_and_skips_ineligible_deposit_slots` 验证多槽同时变化、保留原取空证据、改变空槽代次后的检查与结清。直接调用接管时的隔离步骤。
- `mismatched_claim_ends_and_next_inbound_stays_visible_until_unlock` 从已有队列和历史记录开始，验证首项冲突不影响下一项及两类到位后的锁状态。解锁证明由测试提交。
- `unix_gateway_requires_peer_identity_and_current_authorization` 通过 Unix socket、隔离 FDB 和 SimLibrary 验证授权、恢复和重放。新增故障在首次未发令证明写入前取消 future，复用同一执行轮完成清理。该用例不模拟跨节点传输故障。

未覆盖的组合包括身份争议和 FDB 提交结果未知同时换主、站锁释放回执丢失叠加控制器重启、换带见证与并发整库交还、真实设备延迟回执及多节点故障。预检取消不代表进程退出，进程退出后不得依赖内存中的未发令证明。

最终软件检查通过。全仓串行测试 1,213 通过、0 失败、203 默认忽略。另跑 13 项共享 I/E、MOVE 与库存相关隔离联测及 10 项管理、观测、通知联测，合计 23 项通过。补充取出条码不符断言后，重跑全仓串行测试和前 13 项联测均通过。格式、全目标全特性编译、Clippy 和 diff 检查通过，Clippy 告警文本和次数与上轮一致，未残留 fdbserver。本轮未部署或操作真实带库。

## PR #81 对 2c9a311 的复审与验收

本轮用同一操作从受理到结清的状态变化验收。基线增加故障注入后，普通取走缺 UUID 仍释放预约，普通放入冲突 UUID 仍可认领，同槽换带冲突 UUID 仍能结清，清除在位样本后两条有效认领被结束。修复以后的预期如下。

| 评审意见与根因 | 事务边界和最终状态 | 回归入口 |
|---|---|---|
| P1 普通取带用可选值配对，只在两边都有 UUID 时拒绝冲突 | 原实物、取走事件、空槽代次都要有证据。缺失或不符保留预约并转隔离。无主槽取空仍走原案件核对 | `missing_pickup_identity_preserves_handoff`、`missing_empty_generation_preserves_handoff`、`physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity` |
| P1 放入事件只与盘点条码比对 | 关门核对盘点 UUID。更换结清时在同一事务重新读取库存及在位代次。冲突时不可认领，匹配后原请求可结清并重放。恢复相邻槽取带、历史换标及认领同样校验实物 | 两个 `conflicting_insert_identity_blocks_*` 和 `malformed_neighbor_refuses_pickup_then_inspection_and_replacement_settle` |
| P1 驱动器归槽只有只读校验，争议可能覆盖未绑定的原实物 | 在受理且排入队列的事务中按可信装载登记双向绑定。解除其他实物的争议后，用原实物、原操作号和新修订独立核验。错号不能解冻，正确核验后由原任务继续 | `unix_gateway_requires_peer_identity_and_current_authorization` 的归槽、UNLOAD 争议与授权恢复段 |
| P1 单盘和批次分用操作号，站锁按整个物理站认号 | 受理事务将物理库下的批次项号登记在 `0x1b + item_id`，值为原批次 UUID。单盘首次受理及等槽时核验，反向检查任务和认领。重放、发令前复核继续使用已受理的原任务。取消不回收号 | 同一网关联测验证直接收回、等槽收回、批次冲突、取消及后续正常操作 |
| P2 在位证据暂缺被认定为原路径结束 | 单盘入库、收回保留原认领，批次维持顺序和截止时间。重新盘点后再核验，确认原路径无效才拒绝单项。先验当前执行权再更改队列。驱动器缺 UUID 时保队，纯机械模式保留原地址图要求 | `mismatched_claim_ends_and_next_inbound_stays_visible_until_unlock`、混合队列测试及网关联测 |
| P2 按操作类型独立扫描同一个批次队列 | 物理库按受理顺序选候选，逐项重新检查索引、所有权及资源。无可用槽或缺个别样本可跳过。两次 MOVE 都须结清 | `earlier_export_runs_before_ready_batch_return`、`full_station_allows_later_batch_return_to_free_a_slot`、`missing_export_sample_allows_ready_batch_return` |
| P2 CLI 仅按命令行交接代次选择单盘路径 | 先恢复原文件。相同管理域和网关下只传文件即可重放。第二次 POST 与首次报文一致，拒绝与文件冲突的参数 | `replay_return_after_lost_post_uses_only_the_original_file` |

独立复审另发现，已持站锁的批次以固定目标重新核验时会误撞自身操作号。已将操作号排他检查移至新单盘请求入口，并在混合队列中核对两项最终成功。其余复查涵盖旧执行者清队、驱动器缺 UUID、纯机械模式暂缺地址图和授权后缺出库源样本时的后继调度。

驱动器归槽移交普通 MOVE 队列后，按该队列仍有效的原归槽子任务索引维持调度次序。测试跳过入队回执，验证后继批次先等待，原任务取消后才恢复调度。归槽绑定持久保存原 `queue_order`。用同一未提交事务制造 UUID 顺序与原受理顺序相反的子任务、驱动器执行权暂缺两种状态，检验相同候选选择函数。在移交、调度及发令前复用驱动器安全检查。另用重复归槽模拟原带已占目标、原装载已结束，核对后项以 `original_drive_mount_ended` 结清。

未实际注入双驱动器中一个卷仍有未结清写批次且另一驱动器同时就绪。未联合注入 FDB 提交结果未知与机械手换主、换带人工核验与整库交还竞争、控制器重启与迟到解锁同时发生、真实多节点网络分区与门事件日志中断。旧执行代次拒绝用单进程事务测试，不能代表多机故障演练。没有部署或操作真实设备。

最终软件验证通过。全仓串行测试 1,214 通过，0 失败，210 默认忽略。另用逐例隔离的 FDB 运行共享 I/E、MOVE、网关与盘点 20 项，管理、观测、通知等 10 项，合计 30 项均通过。格式、全目标全特性编译、Clippy 和差异空白检查通过。Clippy 的既有告警仍在，与上轮按告警正文及数量比对无新增。测试结束未发现残留 fdbserver。

### PR #81 对 599c499 的复核

| 不变量 | 故障注入与结清条件 | 回归入口 |
| --- | --- | --- |
| 普通取带不得放走同码异物 | 受理后替换 UUID，门周期不存在且原预约保留。许可已发时，设备必须原子拒绝并保留可核验的拒绝凭证 | `pickup_identity_changed_before_permit_blocks_open`、`stale_revision_cannot_open_a_closed_station` |
| 检查不能绕过原隔离 | 检查开门未取带，旧恢复凭证失效。设备撤销未使用许可后，重新盘点仍匹配才允许恢复 | `opened_inspection_retires_pickup_restoration`、`unused_inspection_permit_preserves_pickup_restoration` |
| 原凭证缺证等待，已证实冲突终止 | 在 FDB 样本、现场预检、持站锁后分别移除 UUID。未持锁时后项先行，持锁后只恢复原计划。补证后两项都成功 | `missing_storage_identity_preserves_original_queue`、`live_storage_proof_gap_allows_another_batch`、`locked_source_proof_gap_resumes_without_second_move` |
| 移交不改变归槽身份和期限 | 选择和准备之间丢失实物 UUID，不得建立 gate，恢复原任务。连续四次授权超时覆盖首项退避期，后项出库在第二轮授权前完成，超时项仍能取消。持续超时最多让行一轮 | `unix_gateway_requires_peer_identity_and_current_authorization` |
| 回程容量随原 gate 固定 | 同逻辑库另一盘暂存期间，归槽拒绝、UNLOAD、MOVE 和恢复均按原计划核验，最终恰好一次 UNLOAD 和一次 MOVE，随后暂存带可收回 | 同上，使用测试夹具切换纯机械布局 |
| 物理和逻辑查询同步 | 受控出库、入库和收回到位后延迟解锁，所属逻辑库仍可见解锁阶段，跨库不泄露介质或操作号 | 同上及 `mismatched_claim_ends_and_next_inbound_stays_visible_until_unlock` |

本轮仅用隔离 FDB 和 SimLibrary。未组合注入开门许可提交结果未知与控制器掉电、长时间缺证与换主同时发生、导入退带争用最后回程槽与 FDB 提交超时、三台真实节点同时失联。未部署或操作真实带库。

全仓串行通过 1,214 项，默认忽略 216 项。另跑 59 项隔离联测，覆盖共享 I/E 与 MOVE 26 项、导入及原生操作等 23 项、库存与分配等 4 项、通知及池管理 6 项。四次连续授权超时的网关回归通过，未实测 50 项及以上的持续超时负载。格式、全目标全特性编译、Clippy 和差异检查通过，既有 Clippy 告警清单无变化。联测结束后无残留 fdbserver。

### PR #81 对 ca31c82 的复核

| 优先级 | 不变量 | 验收结果与回归入口 |
| --- | --- | --- |
| P1 | 普通取带必须同时满足现场身份与 FDB 争议策略 | 受理后登记争议不能创建门周期。开门后、取走前登记的争议阻止自动结清与人工放行。解除争议、独立确认取空后才释放原预约。见 `pickup_dispute_before_issue_refuses_permit` 和 `pickup_dispute_after_open_keeps_reservation` |
| P1 | 受控收回在写入意图前仍受原批次期限约束 | 锁站后到期、预检后跨过截止时间都只能按原凭证解锁，返回 `rejected / queue_deadline_exceeded`，原交接仍待取，MOVE 次数不增加。见 `expired_locked_intake_cannot_issue_move` 和 `intake_deadline_crossed_after_preflight_cannot_issue_move` |
| P1 | 驱动器中待退带有独立的可信 home | 候选只查待退带的共享历史、MOVE 及原生归位记录。缺证、地址图不一致或改选其他槽不能通过。见 `native_intake_and_write_reservations_exclude_each_other` |
| P2 | 归槽子任务移交不释放等待名额 | 一个已移交子项与 99 个等待项占满限额。另一个机械任务占用整库期间，超期子项可独立结清且原占用不变。取消和取得执行权均与离队原子提交。见 `unix_gateway_requires_peer_identity_and_current_authorization` |
| P2 | 纯机械收回缺证时让其他合格项先行 | 原凭证有代次，现场暂缺，后继出库可先执行。恢复样本后两项均成功。见 `robot_return_missing_generation_yields_to_export` |
| P2 | 锁站后补证不能改换目标或重复走带 | 现场 UUID、I/E 在位代次和 FDB 样本依次暂缺，仍持原锁，恢复后收回与相邻出库各执行一次 MOVE。见 `locked_intake_waits_for_missing_proof` |
| P3 | 等待原因与当前来源证据一致 | 出库、收回、归槽缺证显示 `source_unavailable`。恢复派发后清除，队列顺序和期限不变。见 `missing_storage_identity_preserves_original_queue` 和网关联测 |

开发期直接变更检查点。普通取带任务保存受理时的身份修订，导入退带计划保存原地址图。切换前先结清旧版门任务、待调度归槽及退带计划，禁止混跑。未注入身份争议与开门许可提交未知并发、原站锁失效与换主同时跨期、管理队列满载时准备和取消并发提交未知、真实设备在 UNLOAD 后变更布局。无真实设备部署或操作。

最终软件验收通过。全仓串行 1,214 项通过，222 项默认忽略。另在独立回环 FDB 中运行 65 项并全部通过，包括共享 I/E、网关和 MOVE 32 项，导入及原生操作等 23 项，库存与分配等 4 项，通知和池管理 6 项。门控场景使用独立测试线程，未全局调整线程栈。全目标全特性检查、格式、Clippy 和差异检查通过，Clippy 告警清单与上一轮一致，未残留 fdbserver。

## 2026-12-14 · PR #81 复审 5a872e3

按装载、排队、交接三个状态机验收。本轮四条评论的主回归入口为 `unix_gateway_requires_peer_identity_and_current_authorization`。每个场景独立启动回环 FDB，设备侧使用 SimLibrary。

| 优先级 | 不变量 | 可观察的验收结果 |
| --- | --- | --- |
| P1 | 退带和归槽都绑定原实物 UUID 与相应阶段的装载代次 | UNLOAD 发令前同时发生撤权和同码异带时保留未发令证明，恢复身份后只结清拒绝。已退带的原任务在复盘和最终授权后遇到同码异带时，累计一次 UNLOAD、零次 MOVE。原身份恢复后只补一次 MOVE。接管核验使用原退带代次，错误 UUID 无法结清 |
| P2 | 排队的子任务与父批次、两套索引一起结清 | 已分池卷在授权退避期间被归还，库存确认在 home，驱动器 Idle。再次提交得到原批次的 `original_drive_mount_ended`，子任务已取消、两个索引均已清除。原位暂缺 UUID 时保留等待和原顺序 |
| P2 | 授权退避条件与回执一致 | 本项退避已结束、同库另一项刚超时，回执仍为 `waiting_resource / authorization_unavailable`。让行结束且证据齐全时恢复派发，缺证改报 `source_unavailable`。持续超时不能超过单轮额外等待上限 |
| P3 | 待取时间绑定原交接 | 首次确认解锁后，物理与所属逻辑库视图返回相同的 `awaiting_pickup_since_millis`。解锁前、纯机械模式及收回等槽时不显示。重复确认及未取走后恢复交接不重置时间。另见 `unused_inspection_permit_preserves_pickup_restoration` |

开发阶段增加出库预约的可选时间字段，未从旧请求时间推算或回填。支持驱动器归槽的传输实现须能从对应驱动器读取该装载的可信实物 UUID。未实测控制器在最后采样和 CDB 提交之间更换介质、拒绝证明提交结果未知同时换主、满队列同时取消与到期、解锁提交结果未知时跨节点接管。真实受控取放和真实设备部署均不在本轮验证内。

本轮软件验收通过。全仓串行测试 1,214 项通过，222 项默认忽略。另执行 65 项独立 FDB 联测，包含共享 I/E、网关及 MOVE 32 项，导入与原生操作等 23 项，库存和分配等 4 项，通知与池管理 6 项，全部通过。格式、全目标全特性编译、Clippy 及差异检查通过，Clippy 告警清单与上一轮一致。结束时未发现残留 fdbserver 进程。

## 2026-12-15 · PR #81 复审 34c8b03

按退带、机械发令和队列交接三个阶段核对五条行内意见。未修复版本在原装载不变、已分池驱动器从 Reading 转 Idle 后，把移交前的等待项终结为 `original_drive_mount_ended`。主回归入口为隔离 FDB 和 SimLibrary 的 `unix_gateway_requires_peer_identity_and_current_authorization`。

| 优先级 | 不变量 | 可观察的验收结果 |
| --- | --- | --- |
| P1 | 历史退带回执和新主发令资格分别核验 | 保留 `settled`、命令号与退带代次。新主缺证、UUID 冲突、代次冲突或仍穿带时，新 MOVE 的事务检查失败。已发命令可核实到位。持久化 `recheck_required` 后，驱动器轮询恢复同一身份和代次才解除限制。原任务最终只执行一次 UNLOAD 和一次 MOVE |
| P2 | 撤权后两次身份检查都须能保存原命令未发令证明 | PR 复核后第二次单独缺 UUID 与首次冲突均保留 `unissued`。恢复身份后按原命令结清拒绝，不执行 UNLOAD 或 MOVE，后续归槽可用 |
| P2 | 同一装载结束事实只对应一种排队终态 | 现场授权期间换成同码异带，或先由库存确认归还，原项均为 `original_drive_mount_ended`，取消原排队子任务并释放两个等待索引，不触及其他任务的机械占用 |
| P2 | 原装载与读写会话就绪性分开判断 | 移交前已分池驱动器进入 Idle 后，确认原条码、UUID 和代次不变，保留原顺序和期限。恢复 Reading 后同一子项可调度 |
| P2 | 首次受理、查询、重放与调度采用相同就绪判断 | 首次 202 和移交前后驱动器暂忙均显示 `waiting_resource / drive_busy`，恢复后清除原因。授权退避优先，缺证时显示 `source_unavailable` |

独立复审补充了空源分支。单元测试 `drive_mount_ends_on_positive_evidence_even_without_a_new_location` 区分正常空源、异常空源、满槽无条码、同码与异码。网关测试把异常空源写入 FDB，首次提交的项以 `source_unverified` 拒绝，已入队的项在清扫后保留原项与期限，恢复可信样本后同一子项重新可调度。内部元素样本以 `unavailable_drives` 记录异常和禁用地址，普通库存与事件格式不变。

验证边界包括在隔离事务中替换 owner 验证发令前提和已发命令的源端结清，另在实际运行的模拟驱动器上提交待补证标记并观察恢复。未组合验证跨进程抢主与 FDB 提交结果未知、撤权证明提交中断后立即换主、现场换带同时取消或到期、最后采样与设备收令之间换带。未部署真实设备或执行真实受控取放。

软件验收结果为全仓串行 1,215 项通过、222 项默认忽略，另有 65 项独立 FDB 联测全部通过，含共享 I/E、网关与 MOVE 32 项，导入与原生操作等 23 项，库存和分配等 4 项，通知与池管理 6 项。格式、全目标全特性编译、Clippy 和差异检查通过，Clippy 告警清单与上一轮一致。结束时无残留 fdbserver。

并发验证期间曾出现一次范围读取超时，两个网关用例返回目录不可用，一个通知用例收到 FDB 错误 1031。范围读取单独复跑和全仓串行重跑均通过。使用空间更充足的临时目录、降低并发后重新执行整组 65 项通过。未修改超时或放宽断言，未确定这些瞬时失败的唯一原因。

## 2026-12-15 · PR #81 复审 bb1f929

本轮四条行内意见涉及原槽可用性、命令准入和到位结清。修复前单元回归 `drive_arrival_requires_a_trustworthy_empty_source` 在异常空源上失败。主流程在 `unix_gateway_requires_peer_identity_and_current_authorization` 中经 SimLibrary 的 READ ELEMENT STATUS、网关、驱动器和换带器工作线程以及独立 FDB 验收。

| 优先级 | 不变量 | 验收条件 |
| --- | --- | --- |
| P1 | 目标到位和源位可信为空必须同时成立 | 原带在 home、驱动器报异常空位时，现场及 FDB 提交各自拒绝结清。仍持原命令号、原 gate，回执为 `outcome_unconfirmed`。恢复可信空位后结清同一操作，全程仅一次 UNLOAD 和一次 MOVE |
| P2 | 归槽始终使用原 home | 移交前后遇原槽禁用均保留操作号、顺序、目标和期限。已选中的子项遇新发布的禁用库存不能取 gate，现场先观察到时同样让行，显示 `waiting_resource / storage_unavailable`。恢复后可重新选中原项 |
| P2 | 已取 gate 但未发令时，缺证不能终结原装载或放行 UNLOAD | 在 `Prepared` 恢复驱动器 UUID，但换带器仍缺代次。驱动器登记的本次命令号未获换带器确认，未进入 `Unloading`，两种机械命令计数都不增加。恢复代次后可按原任务继续 |
| P2 | 不完整盘点不更新库存，缺证退避按项执行 | 由模拟器返回满驱缺条码，严格库存构造失败。原源命中的排队任务记录 `source_unavailable`，无机械占用。恢复后原项继续，多驱同时缺条码由 `strict_inventory_reports_every_missing_drive_barcode` 覆盖 |

独立复审进一步检查了双端复核与命令写入的先后顺序。驱动器提名 UNLOAD 命令号、换带器确认、驱动器消费确认分别核对执行权，最后一步和写入意图在同一事务。换带器在下一次盘点前撤销未使用的确认。失权立即停止本轮执行，其他盘点错误不能阻塞未发令项的到期清理。额外场景让已确认命令尚未被消费时出现无关元素条码不可读，验证旧确认失效、不能开始 UNLOAD 和过期后释放 gate。新增 `unload_check` 只用于尚未发令的驱动器归槽检查点，不引入新 CLI 参数或数据库迁移。

对称核查覆盖共享出库、入库及收回的双端可访问性，导入退带的原驱动器身份与 home。加强了导入、分配、设备维护到位时的空源核验，跨位置解绑还核对原驱动器序列号。未单独注入每一种设备维护命令的异常空源。

未组合实测换带器确认已落库同时发生授权超时和跨节点换主、写入 UNLOAD 意图提交结果未知时双进程退出、取消与到期及 PR 丢失同时发生、最终采样和硬件收令之间更换介质。全部设备故障注入仅使用 SimLibrary，未部署或访问真实带库。

本轮软件验收通过。全仓串行测试 1,217 项通过、222 项默认忽略。另跑 65 项独立 FDB 联测，含共享 I/E、网关与 MOVE 32 项，导入与原生操作等 23 项，库存和分配等 4 项，通知与池管理 6 项，全部通过。格式、全目标全特性编译、Clippy 和差异检查通过，Clippy 告警清单与上一轮一致。结束时未发现残留 fdbserver 进程。
