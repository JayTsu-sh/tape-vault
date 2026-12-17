# B 库磁带分配与回收记录（含 2026-11-06 实测）

以下从[分配协议](../fdb-tape-assign.md)移入，按原记录中的版本和时间解读。现场位置和通知游标只代表对应验收时点。

## 分配、预检与故障恢复

当前原生分配后的直接 S3/FUSE 读写及空卷解除分配、同 UUID 重新导入，已在真实 B 库验证。下面的旧版本验证记录只说明当时的行为和证据，不是当前接口或成功契约。

已在真实 B 库以显式 force 格式化并分配8A0042L8，验证原请求在 FDB 故障后恢复、完成后计划切换 owner 及已分配带归槽；未导入文件索引。01ee927 的非强制实物补测因大索引整树挂载触及 4GiB cgroup 内存上限而失败。128e2c3 已在原4GiB限制下恢复同一AA43请求，发现内容后结束为 loaded_not_formatted，并完成三节点原回执重放及归槽；三个新进程峰值RSS约33–36MiB。旧失败及暂停证据保留，当前服务已恢复。纯软件检查与真实硬件结果分别记录，不能将 Sim 故障注入当实物故障。真实 B 使用范围、A及备用路径禁用要求见最新本地交接记录。

本片软件反例已复现并修复 MOVE 前 FDB 核验遗漏、数据分区标签未核对和永久诊断未上达控制器。私有 FDB + Sim 覆盖完整格式化回执丢失、部分初始化、P1 UUID 错误/截断、旧 FORMAT 仍在后台执行时同 initiator 新 epoch 接管，保持原 UUID/gate 且不重复 FORMAT；FDB TCP 黑洞在 Moving stage 已确认后及 FORMAT 前阻止新设备命令。这些不是物理设备故障注入结果。

## 回收、通知与当时的库存

默认测试复现回收完成事件已发出、Raft 尚未应用时重复 FORMAT 的窗口；执行器保留 completed 工作状态，等共享状态离开 reformatting 才释放。2026-11-06 在真实 B 库 AA0000L8 上，直接运行生产 finish_reclaim/drive_reclaim：一次 FORMAT 取得 GOOD，留置原完成回执后连续推进50次，零新增CDB、FORMAT仍为一次；应用原 TapeReclaimed 后释放 completed，磁带归home1002、预留释放。此次使用独立 operator/SQLite 已reformatting阶段夹具，不验证此前文件迁移、真实Raft共识或多机HA；不能把它扩展成整条回收命令全部通过。硬件测试保持 ignore，须提供 TAPE_RS_RECLAIM_ACCEPT_ROOT 下显式 confirm_format/allow_data_loss 计划及原设备owner撤权证明。源码b9a66cb，测试ELF SHA256 0bc0a63c252670810539e3dc47f4f332d96f65becd3266f47e8a9bfedb082607，原始证据 /work/tmp/tape-legacy-reclaim-evidence-20261106。

两既有通知消费者在完整原始事件及批次落盘后，从ACK194推进到210；旧40个终态及历史事件字节保留。最后B主路径三节点就绪、PR与FDB owner一致，AA42仍assigned且未导入、位于home1007，AA43未分配且位于home1003。2026-11-06 正式128/main2b70的实际CLI/HTTP另完成AA47非强制空LTFS分配正例：force=false/confirm=true，任务e7141fd1-0290-4cc2-92fa-7c0325d5bf3f，卷cadebf8a-71fb-4df1-ab96-391440073b44，归lto8后以原homeslot任务归1005，仍index_imported=false。当前共有69个终态管理任务，原67条字节及AA42归属不变；两原消费者ACK仍210，新增事件保留未盲ACK。随后独立回收实验仅清空未分配AA0000L8并归1002，AA47/42归属保持。证据 /work/tmp/tape-format-safety-evidence-20261106/main-empty-positive/COMPLETE.json。其余场景和边界见[实物验收矩阵](../physical-acceptance-20261106.md)。
