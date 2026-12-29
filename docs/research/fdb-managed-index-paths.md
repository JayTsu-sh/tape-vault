# 受管 LTFS 索引的定位与恢复

排查基线为 #327 合入的 cd0a512d。#330 接入普通、已结清 DP Full 的新同代 IP 追平。本轮仅为具备原分页固定布局证明的普通卷调整 DP 卷标读取顺序。其余建议为源码排查结果，未逐项实测。优先级按发生频率、是否阻塞归槽和可复用证据排序。

FDB 决定受管卷应有的版本、目录、布局、摘要、执行权、已确认卷尾、原尝试与欠账。驱动器证明实际卷、已落带内容、位置和命令结果。MAM 的 VCR 与两份 VCI 用于检查新鲜度。不能把 FDB 里的历史 VCR 当成驱动器当前值。真实介质与 FDB 不符时保留原意图，隔离受影响卷或驱动器，按原计划查证。不能根据旧卷尾覆盖尚未记账的数据，也不能拿带上较新一代自动发布。

## 优化顺序

下表路径相对 src。body 指 managed_catalog/reservation/body_admission。

|优先级|流程和入口|已有行为及下一步|
|---|---|---|
|P0|强制 IP，body/durable/checkpoint/ip_maintenance.rs 的 checkpoint_deferred_maintenance_inner|原通用挂载先读 IP，再回 DP，形成额外往返。本轮从 FDB 的原 DP、旧 IP 和 append_tail 开始，先在 DP 核验。只在覆盖前读取旧 IP。保留旧计划的恢复路径。|
|P0|接管与写入恢复，daemon/drive/writing.rs 的 recover_writer、ltfs/volume/recovered_append.rs 的 Takeover::mount、body/durable/checkpoint/ip_maintenance.rs 的 recover_clean_deferred_dp_full|已有逐命令执行权和会话证据。干净卷仍有先挂载再与 FDB 比对的分支。优先区分已结清、只有 IP 欠账、正文或索引结果不明。前两种按已知索引定点读，后一种按原意图查实际物理前缀，不能直接续写。|
|P0|冷写与换卷首写，daemon/drive/write_qualification.rs 的 observe_qualification、drive/writing.rs 的 commit_group|热会话已复用。无会话时仍走通用挂载。合并同一次装载内卷标、布局准入和首写基线的重复观察。保持读卷标证明与写入资格分离，避免为每组 PUT 增加 FDB 或 PR 查询。|
|P1|空闲 DP、分页、混合和共享记录，body/durable/checkpoint.rs、checkpoint/typed_checkpoint.rs、typed_checkpoint/scalable.rs、body/shared_records 下两种 checkpoint|分页热会话可直接恢复。冷分支、共享组和混合组仍会挂载。先按 FDB 固定原组清单、目录指纹、已确认布局与卷尾，复用连续核验。共享记录仍需逐成员核对物理区间及摘要，不套用普通同代 IP 的准入。|
|P1|Range 和中断组，body/durable/range_resume.rs、body/segments.rs、body/durable/checkpoint/interrupted.rs、daemon/drive/writing.rs 的 finish_original_range_recovery|按原分段证明核对连续前缀。优先消除前缀核验和完成时重复的卷头读取。不可推测未确认的最后一条 WRITE 或 WFM。|
|P1|归槽与设备交还，daemon/drive/writing.rs 的 verify_writer_boundary、drive/mount.rs 的 verify_unload_source、device_handoff.rs 的 poll_release|强制检查点后的同通道已复用证明。冷分支仍有通用挂载。可复用同一实际末端证明，保留交还要求的两分区完整构造、身份及原任务回执。|
|P1|改名及目录节点变更，daemon/drive/renames.rs、drive/nodes.rs、rename_media.rs、node_media.rs|目前会重新挂载并同步索引。先从 FDB 的原任务、参与卷和目录投影构造计划，再定点核验旧版。跨卷改名和删除的发布协议须单独验证。|
|P2|回收、复制与回收中断恢复，daemon/executor/reclaim/driver/{checkpoint,copying,upload_recovery}.rs、reclaim_media/recovery.rs、media_write/reclaim_attempt_media.rs|已有捕获和预挂载。消除目标卷重复恢复，保留源卷历史、目标原组、释放及擦除前的独立证明。media_write.rs 中 commit_active_media_batch 的生产调用来自回收复制，不能按普通 PUT 删除。|
|保持|普通 GET，daemon/media_read/session.rs 与 drive/recall 相关流程|FDB 已按版本给出布局，冷读验证卷标，正常读直接到正文。verify_media_head_with_prior_label 属于恢复核验。不要将通用索引扫描加回普通 GET。|
|独立边界|首次导入、外部介质刷新、初始化、独立 LTFS 工具|首次导入尚无受管基线，必须从带上取得实际格式与目录，在 FDB 事务中建立受管状态。已有受管卷刷新先校验 FDB 原任务和卷身份，禁止静默覆盖。独立读带工具仍需独立解析。|

## 必须跨分区的情况

以工作开始时磁头在 DP 为例。表中是需要访问不同分区的原因，实际次数取决于起始带位和有效证据。

|情况|保留的移动|原因|
|---|---|---|
|已结清 DP Full，强制更新落后的 IP|DP → IP|覆盖前实读 IP 卷标与旧索引、文件标记和 EOD。写 Full，执行屏障并实读新 IP。|
|上述流程完成 MAM 更新|IP → DP|真实 SG 仍需在新介质状态下独立核验双分区和最终 DP 末端。仅支持全局介质证明的传输层可按普通归槽合同在 IP 结束。|
|真实目标在另一分区|按 FDB 指定的记录分区移动|例如正文实际位于不同分区，或首次导入和独立恢复需要两分区证据。|
|介质更换、原执行权失效、结果不明、导入或外部交还|按缺少证明的分区访问|先固定原任务。原操作可能已经修改 IP 或 DP，须分别确认受影响的实际边界。无法确定时停止。|

正常连续 PUT、同分区 GET、已验证会话的 DP-only 检查点没有固定跨分区需求。单独读取 VCR、读写分区 VCI、PR IN 和 FDB 查询本身不要求发 LOCATE。

## 必须定位与可消除的 LOCATE

- 正文续写要求已确认的实际追加位置。缺少连续证明或读后带位变化时，定位真实 EOD 并核对 READ POSITION 与 FDB。已确切位于目标的连续 WRITE 不重复定位。
- 非连续 GET、恢复片段、索引及旧版验证按 FDB 给出的起点定位。相邻顺序读取可承接已知带位。卷标读取仅在装载身份需要重新证明时执行。
- 索引写前必须到达正确写点。IP 旧构造实读后在末端，写 Full 需要返回起始文件标记。写后需返回开头核对真实记录、摘要和结束文件标记。屏障或 MAM 改变证据边界时不能沿用过期回执。
- 核验结束标记之后还要排除隐藏尾部。当前采用实际 EOD 定位和位置核验。若同一通道已有已证明的独占 EOD，下一步可评估复用，或用严格空带尾读证明替代额外定位。
- #330 实带中从 DP 末端回本分区标签再回原索引耗时 162.886 秒。新流程将已验证固定布局卷的两次卷标定位安排在屏障后 DP 实读与旧 IP 实读之间，连续访问 DP 标签、IP 标签。保留两份实际卷标，禁止将 GET 专用回执直接转为写许可。验收需统计长距离走带时间及完整归槽，单看跨区次数不足以判断收益。
- 全量历史链回溯适用于证据缺失或协议要求完整审计的任务。正常已知 Full 索引和新鲜 VCI 一致时按摘要、代次及物理边界核验。增量仍需要完整的必要前驱链或等效的已核验物化证明。

## 第 51 代同卷实测及下一步

#331 在同一台 TD8 的相邻两代对照中将强制 IP 从 341.764 秒缩短至 192.447 秒。归槽任务从 475.596 秒缩短至 326.211 秒。第 51 代 MAM 后回到 DP 用时 84.438 秒，后续卸载预检另有一次 DP EOD 定位。两步必须一起处理，单独去掉第一步会把走带移到第二步。

仅在满足[归槽证明条件](../design/media-and-index.md)时保留屏障后实读的 DP 末端，避免上述两次返回定位。本地 SG 会话计数、有效 VCR、预留持有者快照或 FDB 已结清历史均不能单独排除其他句柄或发起端的未跟踪修改。真实 SG 保持原行为。模拟带库的定位次数不能折算成实机节省的秒数。
