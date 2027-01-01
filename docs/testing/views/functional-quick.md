# 功能快速全覆盖 · Functional Quick

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

适用 83 项需求，另列 5 项专项。去重后 128 个场景，253 个场景×层级执行项，按时点展开 253 行。其中 70 个场景须实带，70 个可先预验。

按[选取规则](../specs/functional-quick.md)跨门级取代表路径。先查能力表，再按层执行下方清单。各层独立取证，同一编号同层只跑一次。参数、介质轮次另计。仅表示设计范围，耗时待标定。

## 按最终验收环境划分

三组互斥。按最高必要环境归类，先完成各编号较低层的检查。实带前核对授权、设备、库存和复位条件，格式化或擦除须单独明确确认。

|最终环境|数量|用例|
|---|---|---|
|软件可完成|26|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)、[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)、[FT-LOG-01](../cases/03-logical-library.md#ft-log-01)、[FT-LOG-02](../cases/03-logical-library.md#ft-log-02)、[FT-DRV-01](../cases/04-drive-changer.md#ft-drv-01)、[FT-ASG-07](../cases/05-pool-media.md#ft-asg-07)、[FT-ASG-13](../cases/05-pool-media.md#ft-asg-13)、[FT-ASG-14](../cases/05-pool-media.md#ft-asg-14)、[FT-ASG-17](../cases/05-pool-media.md#ft-asg-17)、[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01)、[FT-POOL-04](../cases/05-pool-media.md#ft-pool-04)、[FT-POOL-05](../cases/05-pool-media.md#ft-pool-05)、[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)、[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)、[FT-FILE-04](../cases/07-archive-read.md#ft-file-04)、[FT-S3-03](../cases/08-s3.md#ft-s3-03)、[FT-S3-06](../cases/08-s3.md#ft-s3-06)、[FT-S3-27](../cases/08-s3.md#ft-s3-27)、[FT-TASK-01](../cases/16-task-recovery.md#ft-task-01)、[FT-TASK-02](../cases/16-task-recovery.md#ft-task-02)、[FT-TASK-03](../cases/16-task-recovery.md#ft-task-03)、[FT-EVT-02](../cases/17-observability.md#ft-evt-02)、[FT-EVT-04](../cases/17-observability.md#ft-evt-04)、[FT-EVT-05](../cases/17-observability.md#ft-evt-05)、[FT-SEC-01](../cases/18-security.md#ft-sec-01)、[FT-MAP-01](../cases/21-scsi-protocol.md#ft-map-01)|
|需模拟或虚拟库|32|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)、[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)、[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03)、[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)、[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)、[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)、[FT-FILE-03](../cases/07-archive-read.md#ft-file-03)、[FT-FILE-06](../cases/07-archive-read.md#ft-file-06)、[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)、[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)、[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)、[HA-READ-12](../cases/07-archive-read.md#ha-read-12)、[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01)、[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02)、[FT-S3-08](../cases/08-s3.md#ft-s3-08)、[FT-S3-11](../cases/08-s3.md#ft-s3-11)、[FT-S3-20](../cases/08-s3.md#ft-s3-20)、[FT-S3-28](../cases/08-s3.md#ft-s3-28)、[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03)、[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11)、[FT-REP-01](../cases/11-replication.md#ft-rep-01)、[HA-WRITE-13](../cases/11-replication.md#ha-write-13)、[HA-REP-05](../cases/11-replication.md#ha-rep-05)、[FT-IO-11](../cases/13-scheduling.md#ft-io-11)、[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)、[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)、[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)、[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01)、[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02)、[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01)、[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)、[HA-EVT-01](../cases/17-observability.md#ha-evt-01)|
|须实带验收|70|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)、[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03)、[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)、[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)、[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)、[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02)、[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03)、[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11)、[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03)、[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01)、[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)、[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)、[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)、[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01)、[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)、[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)、[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06)、[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)、[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)、[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)、[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)、[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)、[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)、[FT-IE-04](../cases/06-media-movement.md#ft-ie-04)、[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)、[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)、[FT-FILE-02](../cases/07-archive-read.md#ft-file-02)、[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)、[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)、[HA-READ-10](../cases/07-archive-read.md#ha-read-10)、[FT-S3-02](../cases/08-s3.md#ft-s3-02)、[FT-S3-10](../cases/08-s3.md#ft-s3-10)、[FT-S3-13](../cases/08-s3.md#ft-s3-13)、[FT-S3-29](../cases/08-s3.md#ft-s3-29)、[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02)、[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)、[FT-EE-06](../cases/10-ltfs.md#ft-ee-06)、[FT-EE-07](../cases/10-ltfs.md#ft-ee-07)、[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)、[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02)、[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04)、[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)、[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08)、[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)、[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)、[FT-REP-02](../cases/11-replication.md#ft-rep-02)、[FT-REP-05](../cases/11-replication.md#ft-rep-05)、[FT-REP-06](../cases/11-replication.md#ft-rep-06)、[FT-REP-07](../cases/11-replication.md#ft-rep-07)、[HA-REP-03](../cases/11-replication.md#ha-rep-03)、[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)、[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)、[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)、[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01)、[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02)、[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01)、[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06)、[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)、[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04)、[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)、[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)、[FT-IO-01](../cases/13-scheduling.md#ft-io-01)、[FT-IO-02](../cases/13-scheduling.md#ft-io-02)、[Q-01](../cases/13-scheduling.md#q-01)、[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01)、[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)、[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)、[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)、[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)、[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|

## 环境筛选

下表各行独立，模拟按两驱建模。为展示资源需求，预览含 R0～R4，不附加特殊能力。实际计划默认 R0，须另核授权。单驱和双驱可选项有重叠，合并时按编号与层去重。缺项列给出本环境缺少的同层能力。其他层仍需另排，完整缺口见单层计划末尾。

|环境|执行层|去重场景|执行项|同层缺项与原因|
|---|---|---|---|---|
|软件|T0 T1|86|90|无|
|模拟器|T2|39|39|缺少能力 跨物理库 · FT-DUAL-02、FT-DUAL-08、HA-TASK-02<br>缺少能力 共享槽 · FT-IEFLOW-02<br>缺少能力 独占槽 · FT-INB-02、FT-INB-09、FT-MOVE-01、FT-MOVE-02<br>需隔离为唯一可调度驱动 · FT-SEQ-05|
|HOLO/VTL|T3|36|36|缺少能力 跨物理库 · FT-DUAL-01、FT-DUAL-02、HA-REP-03<br>缺少能力 独占槽 · FT-EXP-14<br>缺少能力 共享槽 · FT-IE-04<br>需隔离为唯一可调度驱动 · FT-IO-01、FT-REP-05、FT-SEQ-05、Q-01|
|实带单驱|T4|49|49|需要独立驱动器 · FT-CHG-01、FT-DUAL-01、FT-DUAL-02、FT-DUAL-08、FT-IO-02、FT-REC-01、FT-REC-06、FT-REC-09、FT-REP-02、FT-REP-06、FT-REP-07、HA-DRV-01、HA-REC-04、HA-REP-03<br>缺少能力 外部互通 · FT-EE-06、FT-EE-07<br>缺少能力 独占槽 · FT-EXP-14、FT-INB-02、FT-INB-09、FT-MOVE-02<br>缺少能力 共享槽 · FT-IE-04|
|实带双驱|T4|55|55|缺少能力 跨物理库 · FT-DUAL-01、FT-DUAL-02、FT-DUAL-08、HA-REP-03<br>缺少能力 外部互通 · FT-EE-06、FT-EE-07<br>缺少能力 独占槽 · FT-EXP-14、FT-INB-02、FT-INB-09、FT-MOVE-02<br>缺少能力 共享槽 · FT-IE-04<br>需隔离为唯一可调度驱动 · FT-IO-01、FT-REP-05、FT-SEQ-05、Q-01|

## 能力与安全路径

|需求|能力|核心路径|追加安全拒绝|
|---|---|---|---|
|F01-001|空集群与节点观测|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01) T1/T4|—|
|F01-002|启动配置保护|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01) T0/T1|—|
|F01-003|优雅停机|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01) T2/T3<br>[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17) T2/T3/T4|—|
|F01-004|管理客户端|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01) T0/T1|—|
|F02-001|在线纳管|[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03) T1/T4|[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02) T1/T4|
|F02-002|阻塞与续跑|[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11) T1/T4|—|
|F02-003|库存重扫|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02) T1/T2/T4|—|
|F02-004|设备交还与重获|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02) T2/T4<br>[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10) T2/T4|[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03) T2/T4|
|F02-005|整库完整同步屏障|[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05) T1/T4|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02) T2/T4|
|F03-001|独占资源划分|[FT-LOG-01](../cases/03-logical-library.md#ft-log-01) T1|[FT-LOG-02](../cases/03-logical-library.md#ft-log-02) T1|
|F03-002|业务边界|[FT-ASG-14](../cases/05-pool-media.md#ft-asg-14) T1|—|
|F03-003|变更并发与回执|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01) T2|—|
|F04-001|设备识别|[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03) T1/T4|—|
|F04-002|角色与启停策略|[FT-DRV-01](../cases/04-drive-changer.md#ft-drv-01) T1|—|
|F04-003|独立执行权|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01) T2/T4|—|
|F05-001|装卸与归槽|[Q-01](../cases/13-scheduling.md#q-01) T3/T4|[FT-MAP-01](../cases/21-scsi-protocol.md#ft-map-01) T0|
|F05-002|机械手串行|[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01) T2/T4|—|
|F05-003|移动结果不明|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04) T2/T4|—|
|F06-001|普通池生命周期|[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01) T1<br>[FT-POOL-05](../cases/05-pool-media.md#ft-pool-05) T1|[FT-POOL-04](../cases/05-pool-media.md#ft-pool-04) T1|
|F06-002|池策略|[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03) T1/T3|—|
|F06-003|介质与容量告警策略|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10) T0/T1|—|
|F06-004|成员分配|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01) T1/T4|[FT-ASG-07](../cases/05-pool-media.md#ft-asg-07) T1|
|F06-005|解除归属|[FT-ASG-13](../cases/05-pool-media.md#ft-asg-13) T1|[FT-ASG-17](../cases/05-pool-media.md#ft-asg-17) T1|
|F07-001|介质识别|[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01) T1/T4|—|
|F07-002|初始化与重格式化|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02) T2/T4|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02) T1/T2<br>[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05) T2/T4|
|F07-003|上下线与黑名单|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04) T1/T3/T4<br>[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05) T1/T3/T4|—|
|F07-004|校验诊断|[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06) T1/T4|—|
|F08-001|独占出库|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02) T2/T4<br>[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14) T3/T4|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01) T1/T2|
|F08-002|入库识别|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02) T2/T4|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09) T2/T4|
|F08-003|共享槽交接|[FT-IE-04](../cases/06-media-movement.md#ft-ie-04) T3/T4|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02) T1/T2|
|F08-004|共享槽登记上限|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03) T0/T1|—|
|F09-001|原生写入与覆盖|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01) T1/T4<br>[FT-FILE-03](../cases/07-archive-read.md#ft-file-03) T1/T3|[FT-FILE-02](../cases/07-archive-read.md#ft-file-02) T1/T4|
|F09-002|受管读取|[HA-READ-10](../cases/07-archive-read.md#ha-read-10) T2/T3/T4|[HA-READ-12](../cases/07-archive-read.md#ha-read-12) T2/T3|
|F09-003|目录与跨入口|[FT-FILE-04](../cases/07-archive-read.md#ft-file-04) T1<br>[FT-FILE-05](../cases/07-archive-read.md#ft-file-05) T1/T3/T4|—|
|F09-004|子树改名|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06) T1/T3|—|
|F09-005|原生并发区间写入与冷续传|[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01) T1/T3|[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02) T1/T3|
|F10-001|桶路由与上限|[FT-S3-27](../cases/08-s3.md#ft-s3-27) T1|—|
|F10-002|桶与对象查询|[FT-S3-03](../cases/08-s3.md#ft-s3-03) T1<br>[FT-S3-06](../cases/08-s3.md#ft-s3-06) T1|—|
|F10-003|对象内容与条件|[FT-S3-02](../cases/08-s3.md#ft-s3-02) T1/T4|[FT-S3-08](../cases/08-s3.md#ft-s3-08) T1/T3|
|F10-004|Range 读取|[FT-S3-10](../cases/08-s3.md#ft-s3-10) T1/T3/T4|[FT-S3-11](../cases/08-s3.md#ft-s3-11) T1/T3|
|F10-005|上传校验与拒绝|[FT-S3-13](../cases/08-s3.md#ft-s3-13) T1/T3/T4|[FT-S3-28](../cases/08-s3.md#ft-s3-28) T1/T3|
|F10-006|流式 GET 完成|[FT-S3-29](../cases/08-s3.md#ft-s3-29) T1/T4|—|
|F10-007|节点并发额度|[FT-S3-20](../cases/08-s3.md#ft-s3-20) T1/T3|—|
|F10-008|预声明摘要直写|[FT-S3-13](../cases/08-s3.md#ft-s3-13) T1/T3/T4|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06) T2/T3|
|F11-001|挂载和文件写入|[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02) T1/T4|—|
|F11-002|目录、链接与身份|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03) T1/T3|—|
|F11-003|未决请求恢复|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07) T2/T3/T4|—|
|F11-004|缓存身份隔离|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11) T2/T3|—|
|F12-001|导入与刷新|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01) T1/T4<br>[FT-EE-07](../cases/10-ltfs.md#ft-ee-07) T1/T4|[FT-SEC-01](../cases/18-security.md#ft-sec-01) T0|
|F12-002|外部交接|[FT-EE-06](../cases/10-ltfs.md#ft-ee-06) T1/T4|—|
|F12-003|分区与分级同步|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01) T1/T4|—|
|F12-004|三层释放|[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04) T1/T4<br>[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08) T1/T4<br>[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02) T2/T4|—|
|F12-005|发布与未决正文|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05) T2/T3|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03) T2/T3/T4|
|F13-001|历史副本接入|[FT-REP-01](../cases/11-replication.md#ft-rep-01) T3|—|
|F13-002|原成员提交|[FT-REP-02](../cases/11-replication.md#ft-rep-02) T1/T4<br>[FT-REP-05](../cases/11-replication.md#ft-rep-05) T1/T3/T4|[HA-WRITE-13](../cases/11-replication.md#ha-write-13) T2/T3|
|F13-003|健康成员读取|[FT-REP-07](../cases/11-replication.md#ft-rep-07) T1/T4|—|
|F13-004|跨物理库故障域|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01) T1/T3/T4<br>[FT-DUAL-02](../cases/11-replication.md#ft-dual-02) T1/T2/T3/T4<br>[HA-REP-03](../cases/11-replication.md#ha-rep-03) T3/T4|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08) T1/T2/T4|
|F13-005|跨节点正文转发|[FT-REP-06](../cases/11-replication.md#ft-rep-06) T1/T4|—|
|F13-006|副本生命周期|[HA-REP-05](../cases/11-replication.md#ha-rep-05) T2/T3|—|
|F14-001|可用容量和换卷|[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01) T1/T4<br>[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02) T1/T4<br>[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04) T3/T4|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03) T1/T3/T4|
|F14-002|回收及再利用|[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01) T2/T4|[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06) T2/T4|
|F14-003|长历史与旧引用|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09) T1/T2/T4|—|
|F14-004|回收子任务重试|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04) T1/T2/T4|—|
|F15-001|单驱换卷|[FT-IO-01](../cases/13-scheduling.md#ft-io-01) T3/T4<br>[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05) T1/T2/T3/T4|—|
|F15-002|双驱并发|[FT-IO-02](../cases/13-scheduling.md#ft-io-02) T1/T3/T4|—|
|F15-003|滚动合批|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08) T2/T3|—|
|F15-004|前台与索引维护|[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02) T1/T4|—|
|F15-005|队列唤醒与读取公平|[FT-IO-11](../cases/13-scheduling.md#ft-io-11) T1/T2<br>[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01) T3/T4|—|
|F16-001|统一入口|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01) T2/T3|—|
|F16-002|多数派与设备围栏|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01) T2/T4|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06) T2/T3<br>[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10) T2/T4|
|F16-003|复合故障与业务恢复|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06) T2/T3|—|
|F17-001|目录不可用时保护|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01) T1/T2|—|
|F17-002|独立备份与隔离恢复|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01) T2|—|
|F17-003|恢复点落后于介质|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02) T1/T2/T4|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02) T1/T2|
|F18-001|任务查询与恢复|[FT-TASK-01](../cases/16-task-recovery.md#ft-task-01) T1|—|
|F18-002|取消边界|[FT-TASK-02](../cases/16-task-recovery.md#ft-task-02) T1|—|
|F18-003|管理任务互斥|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02) T1/T2|—|
|F18-004|任务历史与分页|[FT-TASK-03](../cases/16-task-recovery.md#ft-task-03) T1|—|
|F19-001|设备观测|[FT-EVT-04](../cases/17-observability.md#ft-evt-04) T1<br>[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01) T1/T3/T4|—|
|F19-002|消费者与确认|[FT-EVT-02](../cases/17-observability.md#ft-evt-02) T1|—|
|F19-003|持续订阅与日志异常|[HA-EVT-01](../cases/17-observability.md#ha-evt-01) T2|—|
|F19-004|事件注入与事务一致性|[FT-EVT-05](../cases/17-observability.md#ft-evt-05) T1|—|
|F20-001|单文件持续吞吐|专项|需原生速率基线与持续采样|
|F20-002|多文件聚合与切片|专项|需同总量对照和聚合采样|
|F20-003|扩展能力|专项|需多档资源对比|
|F20-004|资源与长稳|专项|需长时间负载与排空趋势|
|F20-005|目录规模|专项|需规模数据集与分位数|
|F20-006|设备访问成本|[FT-S3-03](../cases/08-s3.md#ft-s3-03) T1<br>[HA-READ-10](../cases/07-archive-read.md#ha-read-10) T2/T3/T4|—|

## T0 · 6 项

|用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带|
|---|---|---|---|---|---|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|通用 R0|无 · 按正文|隔离解析命令和配置，核非法输入错误类型和零外部调用|无需|
|[FT-MAP-01](../cases/21-scsi-protocol.md#ft-map-01)|未加载地址图时提交搬移|通用 R0|无 · 按正文|未核实地址图不得发令，路径序号不充当元素地址。 记录元素地址集合、映射版本及命令桩调用|无需|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|通用 R1|无 · 按正文|隔离解析命令和配置，核非法输入错误类型和零外部调用|无需|
|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)|介质过滤与容量告警策略边界|通用 R1|无 · 介质过滤与取消、告警开关、32768|离线验证介质类型、告警开关与阈值两侧，记录解析结果|无需|
|[FT-SEC-01](../cases/18-security.md#ft-sec-01)|畸形索引不能部分发布|通用 R2|无 · 按正文|离线回放原始输入和合法对照，保存解析错误、资源峰值及零发布记录|无需|
|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)|物理库共享槽总量边界|共享槽 R3|无 · 0 槽、256 槽、257 槽|解析完整与变异地址页，核地址全集和拒绝原因，不发设备命令|无需|

## T1 · 84 项

|用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带|
|---|---|---|---|---|---|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|通用 R0|无 · 按正文|比对命名空间哨兵、配置修订及请求表，拒绝路径不新增路由或任务|无需|
|[FT-S3-03](../cases/08-s3.md#ft-s3-03)|HEAD 元数据查询不装带|通用 R0|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-S3-06](../cases/08-s3.md#ft-s3-06)|V2 分页的完整性|通用 R0|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01)|介质归属查询与过滤|通用 R0|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|使用现有库存与面板记录对照条码、池归属和过滤结果，不装带读取标签。|
|[FT-TASK-02](../cases/16-task-recovery.md#ft-task-02)|取消尚未开始迁移的双驱回收任务|双驱及以上 R1|无 · 按正文|按完整任务 ID 对照游标、互斥占用与状态修订，失败不误清原任务|无需|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|跨物理库 R1|连续观测 · rescan→reclaim、reclaim→rescan、unassign→set、set→unassign|按完整任务 ID 对照游标、互斥占用与状态修订，失败不误清原任务|无需|
|[FT-ASG-07](../cases/05-pool-media.md#ft-asg-07)|跨池并发认领|通用 R1|无 · 按正文|只验池归属、容量增量与预约互斥；对照双方 UUID、修订和原回执|无需|
|[FT-ASG-13](../cases/05-pool-media.md#ft-asg-13)|解绑后重新分配|通用 R1|无 · 按正文|只验池归属、容量增量与预约互斥；对照双方 UUID、修订和原回执|无需|
|[FT-ASG-14](../cases/05-pool-media.md#ft-asg-14)|跨逻辑库隔离|通用 R1|无 · 按正文|只验池归属、容量增量与预约互斥；对照双方 UUID、修订和原回执|无需|
|[FT-ASG-17](../cases/05-pool-media.md#ft-asg-17)|无已发布文件但存在未决依赖时解绑|通用 R1|无 · 按正文|只验池归属、容量增量与预约互斥；对照双方 UUID、修订和原回执|无需|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|通用 R1|无 · 按正文|比对命名空间哨兵、配置修订及请求表，拒绝路径不新增路由或任务|无需|
|[FT-DRV-01](../cases/04-drive-changer.md#ft-drv-01)|驱动角色与暂停的调度实效|通用 R1|无 · 按正文|核对设备序列号去重、策略修订和独占分配，按候选快照复核|无需|
|[FT-EVT-02](../cases/17-observability.md#ft-evt-02)|未确认批次重读与整批确认|通用 R1|无 · 按正文|核对事件序号、业务事务与各消费者游标，拒绝或重试不得越过原边界|无需|
|[FT-EVT-04](../cases/17-observability.md#ft-evt-04)|七类真实事件与陈旧观测|通用 R1|无 · 按正文|核对事件序号、业务事务与各消费者游标，拒绝或重试不得越过原边界|无需|
|[FT-EVT-05](../cases/17-observability.md#ft-evt-05)|注入幂等与业务通知原子提交|通用 R1|无 · 原样重放、同 ID 异参、真实事件写失败|核对事件序号、业务事务与各消费者游标，拒绝或重试不得越过原边界|无需|
|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01)|GET 首次目录点查超时|通用 R1|无 · 按正文|比较目录点查错误及后续同版布局|无需|
|[FT-FILE-04](../cases/07-archive-read.md#ft-file-04)|目录、属性与子项枚举|通用 R1|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|无需|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|通用 R1|连续观测 · 按正文|用同一决策读版本查队列、候选和占用，记录冲突事务及准入次序|无需|
|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02)|恢复隔离下误解除保护|通用 R1|无 · 按正文|核隔离标志和目录修订，误解锁不能改变保护|无需|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|通用 R1|无 · 按正文|对照登记、Active 路由、原任务和设备归属，重复请求不新建记录|仅读取库存并更新观测记录，核任务身份、条码和位置。禁止触发装卸或重新接管。|
|[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03)|物理设备与策略查询|通用 R1|无 · 按正文|核对设备序列号去重、策略修订和独占分配，按候选快照复核|只读对照驱动器序列号、当前启停状态和角色，不执行暂停或修改。|
|[FT-LOG-01](../cases/03-logical-library.md#ft-log-01)|逻辑库资源可见性|通用 R1|无 · 按正文|检查正反资源索引、修订与冲突提交顺序，失败后无跨域归属|无需|
|[FT-LOG-02](../cases/03-logical-library.md#ft-log-02)|拒绝重复划分独占资源|通用 R1|无 · 按正文|检查正反资源索引、修订与冲突提交顺序，失败后无跨域归属|无需|
|[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01)|新建普通池并发现桶|通用 R1|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|无需|
|[FT-POOL-04](../cases/05-pool-media.md#ft-pool-04)|有成员池禁止删除|通用 R1|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|无需|
|[FT-POOL-05](../cases/05-pool-media.md#ft-pool-05)|删除独立空池|通用 R1|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|无需|
|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)|介质过滤与容量告警策略边界|通用 R1|无 · 介质过滤与取消、告警开关、32768|对照池成员、卷引用、策略修订与原回执，失败无部分变更|无需|
|[FT-S3-27](../cases/08-s3.md#ft-s3-27)|桶路由补录、退役与列举上限|通用 R1|无 · 路由补录、退役、4096 桶、4097 桶|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-TASK-01](../cases/16-task-recovery.md#ft-task-01)|按完整任务 ID 核对列表、详情与终态|通用 R1|无 · 按正文|按完整任务 ID 对照游标、互斥占用与状态修订，失败不误清原任务|无需|
|[FT-TASK-03](../cases/16-task-recovery.md#ft-task-03)|管理任务列表分页与跨域游标|通用 R1|无 · 100 条、请求 101、换库|按完整任务 ID 对照游标、互斥占用与状态修订，失败不误清原任务|无需|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|双驱及以上 R2|无 · 按正文|用同一决策读版本查队列、候选和占用，记录冲突事务及准入次序|两卷各自已驻驱。按 SN 记录正文命令实际重叠、队列与完成时间，全程无机械移动。|
|[FT-REP-02](../cases/11-replication.md#ft-rep-02)|各成员卷已驻驱时归档新文件与逐成员独立读取|双驱及以上 R2|无 · 按正文|核对原成员及父子回执，缺必要证明不得完成父发布|成员卷均已装载且各占独立驱动。逐卷核 WRITE、持久证明和指定来源 READ，禁止装卸或换卷。若需机械动作立即停止，不计为 R2 通过。|
|[FT-REP-06](../cases/11-replication.md#ft-rep-06)|慢成员与取消竞争|双驱及以上 R2|无 · 按正文|核对原成员及父子回执，缺必要证明不得完成父发布|用独立实体成员核实实际落带和故障边界，逐卷记录身份、有效版本与实读摘要|
|[FT-REP-07](../cases/11-replication.md#ft-rep-07)|损坏成员与同版健康副本|双驱及以上 R2|无 · 按正文|核对原成员及父子回执，缺必要证明不得完成父发布|用独立实体成员核实实际落带和故障边界，逐卷记录身份、有效版本与实读摘要|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|跨物理库 R2|无 · 同节点、异节点|原父子回执与两份证明的事务先后|同节点与异节点各自的双驱 WRITE 重叠、两个卷的独立 READ|
|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)|原生准备与首次上传|通用 R2|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[FT-FILE-02](../cases/07-archive-read.md#ft-file-02)|拒绝重复创建与过期版本覆盖|通用 R2|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[FT-FILE-03](../cases/07-archive-read.md#ft-file-03)|覆盖后查询原始回执|通用 R2|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|无需|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|通用 R2|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06)|原生改名与版本约束|通用 R2|无 · 按正文|核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布|无需|
|[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02)|创建、偏移写、追加与截断|通用 R2|无 · 按正文|对照日志、inode、路径及发布版本，重放不更改后继身份|实驱屏障与挂载确认对时，独立客户端复核持久版本及字节；缓存命中不能证明落带|
|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03)|链接与扩展属性|通用 R2|无 · 按正文|对照日志、inode、路径及发布版本，重放不更改后继身份|无需|
|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)|连续追加与增量索引位置|通用 R2|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02)|后台同步与前台排队|通用 R2|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03)|修改挂载上限|通用 R2|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|无需|
|[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01)|原生 Range 会话乱序接收并按文件偏移提交|通用 R2|无 · 按正文|隔离 FDB 核计划指纹、原操作和原发布。|无需|
|[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02)|Range 计划与会话身份校验|通用 R2|无 · 按正文|核无登记和原身份不变。|无需|
|[FT-S3-02](../cases/08-s3.md#ft-s3-02)|1 GiB 定长 PUT 与完整 GET 校验|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|
|[FT-S3-08](../cases/08-s3.md#ft-s3-08)|覆盖与过期 ETag 写保护|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|
|[FT-S3-11](../cases/08-s3.md#ft-s3-11)|单次 Range GET 的 256 MiB 边界|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|
|[FT-S3-20](../cases/08-s3.md#ft-s3-20)|默认额度和占满保护|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-S3-28](../cases/08-s3.md#ft-s3-28)|上传校验头与未支持操作拒绝|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|无需|
|[FT-S3-29](../cases/08-s3.md#ft-s3-29)|相邻流式读末帧保护|通用 R2|无 · 按正文|以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集|仅验证既定驻驱卷的正常相邻读取、许可时序与完整末帧。错误块和许可延迟使用隔离读层，不在实带造错。|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|通用 R2|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|仅查询并往返设置黑名单。核请求回执和策略还原，无装载、试写或上线操作。卷可留在槽内。|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|仅单驱 R3|无 · 原生归档、S3 归档|核必要成员集合与父发布门槛不变|核实同一物理库只有一台驱动，记录实际两盘 WRITE、完整收尾、换带及两次指定来源 READ。|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|仅单驱 R3|无 · 按正文|核同池同卷共用召回、两个等待身份和最后退出后的记录。|单驱 A 正在写，确认两路冷读真实排队，按卷实际装卸和读回判断。|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)|纯机械共享槽禁止越权操作|共享槽 R3|无 · 按正文|核共享槽模式、权限及返程预约|无需|
|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)|物理库共享槽总量边界|共享槽 R3|无 · 0 槽、256 槽、257 槽|比对槽表、站锁、批次和预约的前后快照，错误不发布残缺库存|无需|
|[FT-EE-06](../cases/10-ltfs.md#ft-ee-06)|归档后交还 EE 独立读取|外部互通 R3|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|外部介质互通须由独立 LTFS/EE 环境比对真实索引、路径、版本与内容摘要|
|[FT-EE-07](../cases/10-ltfs.md#ft-ee-07)|外部新增后刷新|外部互通 R3|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|外部介质互通须由独立 LTFS/EE 环境比对真实索引、路径、版本与内容摘要|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)|在线已分池卷出库保护|独占槽 R3|无 · 按正文|在线卷的池归属与预约保持|无需|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|跨物理库 R3|无 · 按正文|建池原请求、成员就绪与共同发布修订|面板双 SN、卷标和两侧历史文件独立实读|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|跨物理库 R3|无 · 按正文|准入拒绝或等待、原成员与恢复提交|两库均在线的库存、B 正文写次数与恢复后双读|
|[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01)|最后可用容量并发预约|通用 R3|无 · 按正文|对照源引用、容量预约与子任务谱系，未决时保持原保护|真实末端容量、EOM 与残差由驱动报告，核原卷尾部、收尾空间及换卷记录|
|[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02)|提前 EOM 与短写|通用 R3|无 · 按正文|对照源引用、容量预约与子任务谱系，未决时保持原保护|真实末端容量、EOM 与残差由驱动报告，核原卷尾部、收尾空间及换卷记录|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|通用 R3|无 · 按正文|核对最后预约、失败或待处理回执与新增卷的唯一池归属。|使用已有临界测试卷和已备妥、无需初始化的扩容卷，核装载条码及新旧文件实读。|
|[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04)|单卷释放的双分区证明|通用 R3|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)|整库排空后的同步范围|通用 R3|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08)|逻辑停用、原位同步与机械卸载边界|通用 R3|无 · 按正文|对照原预约、索引代次与同步记录，缺持久证明时保持保护|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)|既有 LTFS 卷导入|通用 R3|无 · 按正文|仅用已采集的兼容索引和虚拟适配器，核导入原请求、目录映射与原子发布，不发真实设备命令。|按 [FT-EE-01](../cases/10-ltfs.md#ft-ee-01) 准备独立清单和交接证明。核真实装载、分区与索引代次、卷 UUID、导入后正文 READ 及独立摘要，FORMAT 为零。|
|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|空清单启动与只读发现|通用 R3|无 · 按正文|对照登记、Active 路由、原任务和设备归属，重复请求不新建记录|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|
|[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02)|外部注册或预留阻止首次纳管|通用 R3|无 · 按正文|对照登记、Active 路由、原任务和设备归属，重复请求不新建记录|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|
|[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03)|首次整库纳管与上线门槛|通用 R3|无 · 按正文|对照登记、Active 路由、原任务和设备归属，重复请求不新建记录|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|
|[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11)|默认纳管受阻后按原参数手动恢复|通用 R3|无 · 按正文|对照登记、Active 路由、原任务和设备归属，重复请求不新建记录|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|通用 R3|无 · 按正文|用同一数据 UID 的两个 EE 别名确认正文只计一次。分页统计时更新目录并切换执行者，旧轮不得发布部分结果。|对齐实际数据分区与索引分区 MAM、采样时间和当前卷头，保存同轮 CLI、HTTP 与面板可提供的原始值。|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|通用 R3|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|按 R3 排期。槽内卷上线前核实可用驱动、原槽与占用，记录 MOVE、LOAD、标签 UUID、上线回执和实际 READ，复核原版本摘要。驱动被占时禁止自行卸下其他卷。|
|[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06)|校验卷标及索引链|通用 R3|无 · 按正文|对照池成员、卷引用、策略修订与原回执，失败无部分变更|独占核验窗口。跟踪校验装载、标签、索引检查与复读，按实际装卸记录位置，不能用索引成功代替正文读回。|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|通用 R3|连续观测 · 按正文|在隔离 FDB 比较恢复点、原意图与目录真值，保存事务版本和差异清单|仅在独立测试源采证。先备份 T1，再向专用卷追加 B，保存真实新代次、尾位置、持久回执和独立复读。隔离源后只向恢复环境交付只读证据。可复用同卷同备份点的已核实记录。|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|双驱及以上 R4|无 · 完整长链、断链、未核旧引用、异域引用、预算不足|核对跨域旧引用和退休条件，不得仅查当前文件目录|仅以已授权的长历史卷只读核验实际链和独立清单；销毁路径只拦截，禁止真实 FORMAT|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|双驱及以上 R4|连续观测 · 第三后继、第四次拒绝、缺失谱系、取消结果未知|查双向谱系，第三后继唯一，第四个后继和缺边均被阻止|仅用已确证取消且无提交的样本验一次合法后继。按真实 READ、独立准入和目的摘要证明重新实读，不重复构造三次失败。销毁前拦截。|
|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)|新池选单卷|通用 R4|无 · 按正文|只验池归属、容量增量与预约互斥；对照双方 UUID、修订和原回执|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|
|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)|初始化确认门槛|通用 R4|无 · 按正文|核缺确认时无成员或初始化任务|无需|

## T2 · 48 项

|用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带|
|---|---|---|---|---|---|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|跨物理库 R1|连续观测 · rescan→reclaim、reclaim→rescan、unassign→set、set→unassign|复现竞争与接管顺序，对照旧回调、原任务和后继占用，无幽灵执行|无需|
|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01)|GET 首次目录点查超时|通用 R1|无 · 按正文|点查超时核零扫描、零正文命令，恢复后直达原位置|无需|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|通用 R1|连续观测 · 按正文|用模拟时钟与队列屏障，核实际候选顺序、许可代次、唤醒与释放互斥|无需|
|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02)|恢复隔离下误解除保护|通用 R1|无 · 按正文|用拒绝桩拦截写入、初始化，确认无设备调用|无需|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|通用 R1|无 · 按正文|在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|仅读取库存并更新观测记录，核任务身份、条码和位置。禁止触发装卸或重新接管。|
|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01)|隔离恢复 FDB 备份|通用 R1|连续观测 · 按正文|隔离副本注入备份或身份差异，记录恢复点、隔离状态与设备桩零调用|无需|
|[HA-EVT-01](../cases/17-observability.md#ha-evt-01)|订阅断流、过滤空批与缺口保护|通用 R1|连续观测 · 按正文|阻断投递或提交响应，按事件 ID 核对重读、确认位置与消费者隔离|无需|
|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)|资源修订竞争与应答丢失|通用 R1|M6 · 按正文|在修订读取与提交间冻结，放行迟到回调，核正反映射不回退|无需|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|通用 R1|连续观测 · 按正文|在退出屏障采集停机顺序、未决句柄和接任状态，验证安全排空|无需|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|双驱及以上 R2|连续观测 · 按正文|按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性|无需|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|跨物理库 R2|无 · 同节点、异节点|首侧持久后暂停，检查父发布屏障|同节点与异节点各自的双驱 WRITE 重叠、两个卷的独立 READ|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|通用 R2|无 · 按正文|用独立缓存目录及可控 I/O 失败点，核 errno、原日志、残片与重挂读回|实驱屏障与挂载确认对时，独立客户端复核持久版本及字节；缓存命中不能证明落带|
|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11)|跨池缓存身份与残片隔离|通用 R2|无 · 按正文|用独立缓存目录及可控 I/O 失败点，核 errno、原日志、残片与重挂读回|无需|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|通用 R2|M6 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|无需|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|通用 R2|M3 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|无需|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|通用 R2|M3 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|无需|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|通用 R2|连续观测 · 按正文|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|无需|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|仅单驱 R3|无 · 按正文|让退出先于登记或晚于登记提交但早于回执，核无迟到复活。另模拟入口崩溃，以 FDB 版本租期到期为准。|单驱 A 正在写，确认两路冷读真实排队，按卷实际装卸和读回判断。|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)|纯机械共享槽禁止越权操作|共享槽 R3|无 · 按正文|模拟纯机械布局，拒绝驱动直出及受控动作，合法暂存走原槽|无需|
|[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01)|双驱并发召回与机械手串行|双驱及以上 R3|无 · 按正文|冻结旧执行者后回放控制路径，比较命令桩与占用，旧端无越权发令|机械手实际地址和位置需面板、原 MOVE 检查点及命令序列佐证，不能从目录推断到位|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|双驱及以上 R3|连续观测 · 按正文|冻结旧执行者后回放控制路径，比较命令桩与占用，旧端无越权发令|物理路径与设备所有权须以 VPD、PR、执行代次和实际命令轨迹相互印证|
|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)|原卷取走后重新放入|独占槽 R3|无 · 按正文|回放源目标快照与站锁，按原任务数 MOVE，证据冲突不再发令|真实入库核 I/E、目的槽和卷 UUID，按面板与命令轨迹排除错卷或重复搬入|
|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)|同条码异卷|独占槽 R3|无 · 按正文|回放源目标快照与站锁，按原任务数 MOVE，证据冲突不再发令|真实入库核 I/E、目的槽和卷 UUID，按面板与命令轨迹排除错卷或重复搬入|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)|在线已分池卷出库保护|独占槽 R3|无 · 按正文|采集拒绝状态及零 MOVE 命令|无需|
|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)|离线卷移至独占 I/E 再归位|独占槽 R3|无 · 按正文|回放源目标快照与站锁，按原任务数 MOVE，证据冲突不再发令|实物移动须对照元素地址、前后槽位、条码及 MOVE 次数，未决不盲目再搬|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|跨物理库 R3|无 · 按正文|可写候选为空及 B 先完成两种调度轨迹|两库均在线的库存、B 正文写次数与恢复后双读|
|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)|装载卷原位交还|通用 R3|无 · 按正文|在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|
|[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03)|写入进行中拒绝交还|通用 R3|无 · 按正文|在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|
|[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)|按原交还 UUID 重新取得|通用 R3|无 · 按正文|在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|通用 R3|M2 · 按正文|预约后切断多数派，采集零新命令证据|无需|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|通用 R3|M4 · 按正文|冻结旧执行者后回放控制路径，比较命令桩与占用，旧端无越权发令|机械手实际地址和位置需面板、原 MOVE 检查点及命令序列佐证，不能从目录推断到位|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|通用 R3|连续观测 · 按正文|隔离副本注入备份或身份差异，记录恢复点、隔离状态与设备桩零调用|仅在独立测试源采证。先备份 T1，再向专用卷追加 B，保存真实新代次、尾位置、持久回执和独立复读。隔离源后只向恢复环境交付只读证据。可复用同卷同备份点的已核实记录。|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|通用 R3|M4 · 按正文|分开截断索引命令和持久确认，检查代次、欠账和预约是否提前释放|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|通用 R3|连续观测 · 按正文|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|通用 R3|连续观测 · 按正文|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|通用 R3|M4 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|通用 R3|M4 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|无需|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|通用 R3|连续观测 · 按正文|按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|无需|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|通用 R3|连续观测 · 按正文|分轮延迟 FDB、设备路径恢复，核依赖未齐前无越权发令，恢复后重新核验原绑定。|在已批准停机的三节点隔离集群核 VIP、真实 PR、装载位置、旧文件冷读和新文件落带。不接管外部设备。|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|通用 R3|连续观测 · 按正文|按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|真实 READ 许可与定位需命令跟踪，核对固定版本、实收字节与独立摘要|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|通用 R3|M3 · 按正文|按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性|无需|
|[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01)|迁移有效文件后初始化并保留池归属|双驱及以上 R4|无 · 按正文|中断原子任务并重放结果，核源引用、谱系、目的发布次数和 FORMAT 桩计数|以真实介质核实迁移目的可读及源保护，保存卷引用、读回摘要和 FORMAT 轨迹|
|[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06)|初始化前证明变化|双驱及以上 R4|无 · 按正文|中断原子任务并重放结果，核源引用、谱系、目的发布次数和 FORMAT 桩计数|以真实介质核实迁移目的可读及源保护，保存卷引用、读回摘要和 FORMAT 轨迹|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|双驱及以上 R4|无 · 完整长链、断链、未核旧引用、异域引用、预算不足|在 64 代两侧注入断链，断言未决时 FORMAT 桩计数为零|仅以已授权的长历史卷只读核验实际链和独立清单；销毁路径只拦截，禁止真实 FORMAT|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|双驱及以上 R4|连续观测 · 第三后继、第四次拒绝、缺失谱系、取消结果未知|注入取消未决或提交丢回执，对照后继创建次数和原回执，禁止设备销毁|仅用已确证取消且无提交的样本验一次合法后继。按真实 READ、独立准入和目的摘要证明重新实读，不重复构造三次失败。销毁前拦截。|
|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)|初始化后的卷身份|通用 R4|无 · 按正文|模拟预约和 FORMAT 确认边界，记录原绑定、命令次数与冲突请求，不使用实物|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|
|[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)|已有数据默认保护|通用 R4|无 · 按正文|模拟预约和 FORMAT 确认边界，记录原绑定、命令次数与冲突请求，不使用实物|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|
|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)|初始化确认门槛|通用 R4|无 · 按正文|捕获拒绝路径，模拟 FORMAT 零次|无需|

## T3 · 45 项

|用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带|
|---|---|---|---|---|---|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|通用 R1|连续观测 · 按正文|多进程停止与重新加入，核入口撤销、原回执和可服务时间线|无需|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|双驱及以上 R2|无 · 按正文|在指定虚拟拓扑回放排队，核命令重叠、串行搬移和业务完成次序|两卷各自已驻驱。按 SN 记录正文命令实际重叠、队列与完成时间，全程无机械移动。|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|双驱及以上 R2|连续观测 · 按正文|在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|无需|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|跨物理库 R2|无 · 同节点、异节点|双虚拟库异节点接收字节、摘要与回执|同节点与异节点各自的双驱 WRITE 重叠、两个卷的独立 READ|
|[FT-FILE-03](../cases/07-archive-read.md#ft-file-03)|覆盖后查询原始回执|通用 R2|无 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|通用 R2|无 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06)|原生改名与版本约束|通用 R2|无 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03)|链接与扩展属性|通用 R2|无 · 按正文|挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|无需|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|通用 R2|无 · 按正文|挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|实驱屏障与挂载确认对时，独立客户端复核持久版本及字节；缓存命中不能证明落带|
|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11)|跨池缓存身份与残片隔离|通用 R2|无 · 按正文|挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|无需|
|[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03)|修改挂载上限|通用 R2|无 · 按正文|单驱在首轮业务中改上限后核原业务完整和策略修订；虚拟双驱另核其他卷的新准入。|无需|
|[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01)|原生 Range 会话乱序接收并按文件偏移提交|通用 R2|无 · 按正文|真实 HTTP 加模拟带保存段到达顺序、按偏移 WRITE、屏障和最终 SHA-256。|无需|
|[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02)|Range 计划与会话身份校验|通用 R2|无 · 按正文|核原始 HTTP 响应、未准入 CDB 与合法对照读回。|无需|
|[FT-S3-08](../cases/08-s3.md#ft-s3-08)|覆盖与过期 ETag 写保护|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|无需|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|
|[FT-S3-11](../cases/08-s3.md#ft-s3-11)|单次 Range GET 的 256 MiB 边界|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|无需|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|
|[FT-S3-20](../cases/08-s3.md#ft-s3-20)|默认额度和占满保护|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|无需|
|[FT-S3-28](../cases/08-s3.md#ft-s3-28)|上传校验头与未支持操作拒绝|通用 R2|无 · 按正文|经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|无需|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|通用 R2|无 · 按正文|只核对虚拟卷策略、归属和修订，不调度读写。|仅查询并往返设置黑名单。核请求回执和策略还原，无装载、试写或上线操作。卷可留在槽内。|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|通用 R2|M6 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|通用 R2|M3 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|通用 R2|M3 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|通用 R2|连续观测 · 按正文|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|无需|
|[FT-IO-01](../cases/13-scheduling.md#ft-io-01)|单驱冷读等待原写批结清后换带|仅单驱 R3|无 · 按正文|在指定虚拟拓扑回放排队，核命令重叠、串行搬移和业务完成次序|需实际驱动位置与时序，按 SN 对齐 READ、WRITE、装卸、排队和完成时间|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|仅单驱 R3|无 · 原生归档、S3 归档|记录虚拟单驱装卸、两次成员持久证明和唯一父发布，另以资源不足对照拒绝或等待。|核实同一物理库只有一台驱动，记录实际两盘 WRITE、完整收尾、换带及两次指定来源 READ。|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|仅单驱 R3|无 · 按正文|按两轮对照模拟单驱移动，计数原召回和归槽命令。|单驱 A 正在写，确认两路冷读真实排队，按卷实际装卸和读回判断。|
|[Q-01](../cases/13-scheduling.md#q-01)|核实装载来源后显式归槽，再召回同一卷|仅单驱 R3|无 · 按正文|在指定虚拟拓扑回放排队，核命令重叠、串行搬移和业务完成次序|需实际驱动位置与时序，按 SN 对齐 READ、WRITE、装卸、排队和完成时间|
|[FT-IE-04](../cases/06-media-movement.md#ft-ie-04)|共享 I/E · 暂存与归槽|共享槽 R3|无 · 按正文|使用匹配布局的虚拟库，核库存、预约与批次交接；不证明真实门周期|实际共享站需核门周期或机械布局、站锁、在位代次与盘点，虚拟槽不能证明有人取放|
|[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)|归档或读取期间出库另一盘空闲磁带|独占槽 R3|无 · 同池写、同池读、跨池写、跨池读|用模拟库延长移动时间，交叉验证同池和异池数据路径，核移动失败不撤销无关回执。|实际驱动已装载 A，B 从存储槽移到独占 I/E。对齐实际 READ 或 WRITE、MOVE、回执及面板位置。|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|跨物理库 R3|无 · 按正文|双虚拟库各自导入清单和零初始化轨迹|面板双 SN、卷标和两侧历史文件独立实读|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|跨物理库 R3|连续观测 · A 故障、B 健康、B 故障、A 健康|两个独立虚拟库隔离 B，核 A 可读、原成员不减配、恢复后不重写|真实双库实测独立路径失联，核各成员持久证据和复读摘要，同库双驱不可替代|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|通用 R3|无 · 按正文|模拟最后一盘耗尽，保留其他池空闲卷，验证无跨池借用和迟到重放。|使用已有临界测试卷和已备妥、无需初始化的扩容卷，核装载条码及新旧文件实读。|
|[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04)|普通池连续写入自动换卷与边界文件读回|通用 R3|无 · 按正文|虚拟库按安全余量触发自动换卷，核精确边界和换卷后首个追加。|用已授权追加的临界卷，核真实 WRITE、收尾证明、卷位置和两卷冷读。禁止为命中边界擦带或制造物理短写。|
|[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01)|写入池数超过可写驱动数时的排队与推进|通用 R3|无 · 按正文|单驱两池、双驱三池分别执行。追加一轮让某池无候选，核健康池继续推进。|按现场 D 台合法写驱准备 D+1 个池，以驱动序列号和正文 WRITE 时间线确认真实竞争。|
|[FT-REP-01](../cases/11-replication.md#ft-rep-01)|从已有卷创建多副本池|通用 R3|无 · 按正文|在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|无需|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|通用 R3|无 · 按正文|模拟 MAM 缺字段、压缩后物理已用小于有效字节及卷头变更，核 unknown、null 和表格短横线。|对齐实际数据分区与索引分区 MAM、采样时间和当前卷头，保存同轮 CLI、HTTP 与面板可提供的原始值。|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|通用 R3|无 · 按正文|虚拟驱动复现候选过滤与介质选择，核协议轨迹、任务及虚拟库存|按 R3 排期。槽内卷上线前核实可用驱动、原槽与占用，记录 MOVE、LOAD、标签 UUID、上线回执和实际 READ，复核原版本摘要。驱动被占时禁止自行卸下其他卷。|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|通用 R3|M2 · 按正文|恢复多数派后核首个新命令与旧端迟到结果|无需|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|通用 R3|M4 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|通用 R3|M4 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|无需|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|通用 R3|连续观测 · 按正文|多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|无需|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|通用 R3|连续观测 · 按正文|保留原目录停启三节点，模拟已装载、已离线和其他已交还库，核自动恢复范围。|在已批准停机的三节点隔离集群核 VIP、真实 PR、装载位置、旧文件冷读和新文件落带。不接管外部设备。|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|通用 R3|连续观测 · 按正文|多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|真实 READ 许可与定位需命令跟踪，核对固定版本、实收字节与独立摘要|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|通用 R3|M3 · 按正文|在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|无需|

## T4 · 70 项

|用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带|
|---|---|---|---|---|---|
|[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01)|介质归属查询与过滤|通用 R0|无 · 按正文|使用现有库存与面板记录对照条码、池归属和过滤结果，不装带读取标签。|【只读观察】只读观察。可复用符合前提的现场窗口，区分并行业务与本请求轨迹，不为查询装卸或开门。不能区分时另排安静窗口。|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|通用 R1|无 · 按正文|仅读取库存并更新观测记录，核任务身份、条码和位置。禁止触发装卸或重新接管。|【目录管理】|
|[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03)|物理设备与策略查询|通用 R1|无 · 按正文|只读对照驱动器序列号、当前启停状态和角色，不执行暂停或修改。|【目录管理】只读观察。可复用符合前提的现场窗口，区分并行业务与本请求轨迹，不为查询装卸或开门。不能区分时另排安静窗口。|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|双驱及以上 R2|无 · 按正文|两卷各自已驻驱。按 SN 记录正文命令实际重叠、队列与完成时间，全程无机械移动。|【多驱驻留读写】各卷已分驻独立驱动，逐驱核对位置、卷身份和命令。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-REP-02](../cases/11-replication.md#ft-rep-02)|各成员卷已驻驱时归档新文件与逐成员独立读取|双驱及以上 R2|无 · 按正文|成员卷均已装载且各占独立驱动。逐卷核 WRITE、持久证明和指定来源 READ，禁止装卸或换卷。若需机械动作立即停止，不计为 R2 通过。|【多驱驻留读写】各卷已分驻独立驱动，逐驱核对位置、卷身份和命令。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-REP-06](../cases/11-replication.md#ft-rep-06)|慢成员与取消竞争|双驱及以上 R2|无 · 按正文|用独立实体成员核实实际落带和故障边界，逐卷记录身份、有效版本与实读摘要|【多驱驻留读写】各卷已分驻独立驱动，逐驱核对位置、卷身份和命令。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-REP-07](../cases/11-replication.md#ft-rep-07)|损坏成员与同版健康副本|双驱及以上 R2|无 · 按正文|用独立实体成员核实实际落带和故障边界，逐卷记录身份、有效版本与实读摘要|【多驱驻留读写】各卷已分驻独立驱动，逐驱核对位置、卷身份和命令。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|跨物理库 R2|无 · 同节点、异节点|同节点与异节点各自的双驱 WRITE 重叠、两个卷的独立 READ|【多驱驻留读写】各卷已分驻独立驱动，逐驱核对位置、卷身份和命令。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)|原生准备与首次上传|通用 R2|无 · 按正文|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-FILE-02](../cases/07-archive-read.md#ft-file-02)|拒绝重复创建与过期版本覆盖|通用 R2|无 · 按正文|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|通用 R2|无 · 按正文|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02)|创建、偏移写、追加与截断|通用 R2|无 · 按正文|实驱屏障与挂载确认对时，独立客户端复核持久版本及字节；缓存命中不能证明落带|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|通用 R2|无 · 按正文|实驱屏障与挂载确认对时，独立客户端复核持久版本及字节；缓存命中不能证明落带|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)|连续追加与增量索引位置|通用 R2|无 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02)|后台同步与前台排队|通用 R2|无 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-S3-02](../cases/08-s3.md#ft-s3-02)|1 GiB 定长 PUT 与完整 GET 校验|通用 R2|无 · 按正文|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|通用 R2|无 · 按正文|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|通用 R2|无 · 按正文|物理读写路径核实实际 READ/WRITE 及定位，对照 HTTP 实收字节、版本和摘要|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-S3-29](../cases/08-s3.md#ft-s3-29)|相邻流式读末帧保护|通用 R2|无 · 按正文|仅验证既定驻驱卷的正常相邻读取、许可时序与完整末帧。错误块和许可延迟使用隔离读层，不在实带造错。|【驻驱读写】目标卷已驻驱，核对卷身份和位置。本轮含准备和收尾均不得触发机械动作、执行权变更或设备接管。条件不满足则停止并另排 R3。|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|通用 R2|无 · 按正文|仅查询并往返设置黑名单。核请求回执和策略还原，无装载、试写或上线操作。卷可留在槽内。|【目录管理】|
|[FT-IO-01](../cases/13-scheduling.md#ft-io-01)|单驱冷读等待原写批结清后换带|仅单驱 R3|无 · 按正文|需实际驱动位置与时序，按 SN 对齐 READ、WRITE、装卸、排队和完成时间|【装卸搬带】|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|仅单驱 R3|无 · 原生归档、S3 归档|核实同一物理库只有一台驱动，记录实际两盘 WRITE、完整收尾、换带及两次指定来源 READ。|【装卸搬带】|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|仅单驱 R3|无 · 按正文|单驱 A 正在写，确认两路冷读真实排队，按卷实际装卸和读回判断。|【装卸搬带】|
|[Q-01](../cases/13-scheduling.md#q-01)|核实装载来源后显式归槽，再召回同一卷|仅单驱 R3|无 · 按正文|需实际驱动位置与时序，按 SN 对齐 READ、WRITE、装卸、排队和完成时间|【装卸搬带】|
|[FT-IE-04](../cases/06-media-movement.md#ft-ie-04)|共享 I/E · 暂存与归槽|共享槽 R3|无 · 按正文|实际共享站需核门周期或机械布局、站锁、在位代次与盘点，虚拟槽不能证明有人取放|【装卸搬带】|
|[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01)|双驱并发召回与机械手串行|双驱及以上 R3|无 · 按正文|机械手实际地址和位置需面板、原 MOVE 检查点及命令序列佐证，不能从目录推断到位|【设备控制】|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|双驱及以上 R3|连续观测 · 按正文|物理路径与设备所有权须以 VPD、PR、执行代次和实际命令轨迹相互印证|【设备控制】|
|[FT-EE-06](../cases/10-ltfs.md#ft-ee-06)|归档后交还 EE 独立读取|外部互通 R3|无 · 按正文|外部介质互通须由独立 LTFS/EE 环境比对真实索引、路径、版本与内容摘要|【设备控制】|
|[FT-EE-07](../cases/10-ltfs.md#ft-ee-07)|外部新增后刷新|外部互通 R3|无 · 按正文|外部介质互通须由独立 LTFS/EE 环境比对真实索引、路径、版本与内容摘要|【设备控制】|
|[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)|归档或读取期间出库另一盘空闲磁带|独占槽 R3|无 · 同池写、同池读、跨池写、跨池读|实际驱动已装载 A，B 从存储槽移到独占 I/E。对齐实际 READ 或 WRITE、MOVE、回执及面板位置。|【装卸搬带】|
|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)|原卷取走后重新放入|独占槽 R3|无 · 按正文|真实入库核 I/E、目的槽和卷 UUID，按面板与命令轨迹排除错卷或重复搬入|【装卸搬带】|
|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)|同条码异卷|独占槽 R3|无 · 按正文|真实入库核 I/E、目的槽和卷 UUID，按面板与命令轨迹排除错卷或重复搬入|【装卸搬带】|
|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)|离线卷移至独占 I/E 再归位|独占槽 R3|无 · 按正文|实物移动须对照元素地址、前后槽位、条码及 MOVE 次数，未决不盲目再搬|【装卸搬带】|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|跨物理库 R3|无 · 按正文|面板双 SN、卷标和两侧历史文件独立实读|【设备控制】|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|跨物理库 R3|无 · 按正文|两库均在线的库存、B 正文写次数与恢复后双读|【设备控制】|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|跨物理库 R3|连续观测 · A 故障、B 健康、B 故障、A 健康|真实双库实测独立路径失联，核各成员持久证据和复读摘要，同库双驱不可替代|【设备控制】|
|[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01)|最后可用容量并发预约|通用 R3|无 · 按正文|真实末端容量、EOM 与残差由驱动报告，核原卷尾部、收尾空间及换卷记录|【装卸搬带】|
|[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02)|提前 EOM 与短写|通用 R3|无 · 按正文|真实末端容量、EOM 与残差由驱动报告，核原卷尾部、收尾空间及换卷记录|【装卸搬带】|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|通用 R3|无 · 按正文|使用已有临界测试卷和已备妥、无需初始化的扩容卷，核装载条码及新旧文件实读。|【装卸搬带】|
|[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04)|普通池连续写入自动换卷与边界文件读回|通用 R3|无 · 按正文|用已授权追加的临界卷，核真实 WRITE、收尾证明、卷位置和两卷冷读。禁止为命中边界擦带或制造物理短写。|【装卸搬带】|
|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)|装载卷原位交还|通用 R3|无 · 按正文|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|【设备控制】|
|[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03)|写入进行中拒绝交还|通用 R3|无 · 按正文|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|【设备控制】|
|[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)|按原交还 UUID 重新取得|通用 R3|无 · 按正文|真实库核 SN、装载卷与 PR，排空前后对齐交还回执、必要屏障和设备许可|【设备控制】|
|[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04)|单卷释放的双分区证明|通用 R3|无 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【装卸搬带】|
|[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)|整库排空后的同步范围|通用 R3|无 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【设备控制】|
|[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08)|逻辑停用、原位同步与机械卸载边界|通用 R3|无 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【装卸搬带】|
|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)|既有 LTFS 卷导入|通用 R3|无 · 按正文|按 [FT-EE-01](../cases/10-ltfs.md#ft-ee-01) 准备独立清单和交接证明。核真实装载、分区与索引代次、卷 UUID、导入后正文 READ 及独立摘要，FORMAT 为零。|【装卸搬带】|
|[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01)|写入池数超过可写驱动数时的排队与推进|通用 R3|无 · 按正文|按现场 D 台合法写驱准备 D+1 个池，以驱动序列号和正文 WRITE 时间线确认真实竞争。|【装卸搬带】|
|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|空清单启动与只读发现|通用 R3|无 · 按正文|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|【设备控制】|
|[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02)|外部注册或预留阻止首次纳管|通用 R3|无 · 按正文|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|【设备控制】|
|[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03)|首次整库纳管与上线门槛|通用 R3|无 · 按正文|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|【设备控制】|
|[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11)|默认纳管受阻后按原参数手动恢复|通用 R3|无 · 按正文|实库核全路径 SN、原有装载与注册，凭面板和 PR 排除扫描遗漏或错误接管|【设备控制】|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|通用 R3|无 · 按正文|对齐实际数据分区与索引分区 MAM、采样时间和当前卷头，保存同轮 CLI、HTTP 与面板可提供的原始值。|【设备控制】|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|通用 R3|无 · 按正文|按 R3 排期。槽内卷上线前核实可用驱动、原槽与占用，记录 MOVE、LOAD、标签 UUID、上线回执和实际 READ，复核原版本摘要。驱动被占时禁止自行卸下其他卷。|【装卸搬带】|
|[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06)|校验卷标及索引链|通用 R3|无 · 按正文|独占核验窗口。跟踪校验装载、标签、索引检查与复读，按实际装卸记录位置，不能用索引成功代替正文读回。|【装卸搬带】|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|通用 R3|M4 · 按正文|机械手实际地址和位置需面板、原 MOVE 检查点及命令序列佐证，不能从目录推断到位|【设备控制】|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|通用 R3|连续观测 · 按正文|仅在独立测试源采证。先备份 T1，再向专用卷追加 B，保存真实新代次、尾位置、持久回执和独立复读。隔离源后只向恢复环境交付只读证据。可复用同卷同备份点的已核实记录。|【设备控制】|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|通用 R3|M4 · 按正文|需直接验证磁带分区与代次，保留 DP/IP 读回、屏障和介质身份|【设备控制】|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|通用 R3|连续观测 · 按正文|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|【设备控制】|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|通用 R3|连续观测 · 按正文|现场核对真实设备路径、PR 持有人和许可，命令轨迹证明旧端无越权发令|【设备控制】|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|通用 R3|M4 · 按正文|真实带上核对定位、命令范围、介质身份、持久证明与独立版本读回|【设备控制】|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|通用 R3|连续观测 · 按正文|在已批准停机的三节点隔离集群核 VIP、真实 PR、装载位置、旧文件冷读和新文件落带。不接管外部设备。|【设备控制】|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|通用 R3|连续观测 · 按正文|真实 READ 许可与定位需命令跟踪，核对固定版本、实收字节与独立摘要|【装卸搬带】|
|[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01)|迁移有效文件后初始化并保留池归属|双驱及以上 R4|无 · 按正文|以真实介质核实迁移目的可读及源保护，保存卷引用、读回摘要和 FORMAT 轨迹|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06)|初始化前证明变化|双驱及以上 R4|无 · 按正文|以真实介质核实迁移目的可读及源保护，保存卷引用、读回摘要和 FORMAT 轨迹|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|双驱及以上 R4|无 · 完整长链|仅以已授权的长历史卷只读核验实际链和独立清单；销毁路径只拦截，禁止真实 FORMAT|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|双驱及以上 R4|连续观测 · 合法后继重新实读|仅用已确证取消且无提交的样本验一次合法后继。按真实 READ、独立准入和目的摘要证明重新实读，不重复构造三次失败。销毁前拦截。|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)|新池选单卷|通用 R4|无 · 按正文|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)|初始化后的卷身份|通用 R4|无 · 按正文|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
|[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)|已有数据默认保护|通用 R4|无 · 按正文|仅设备分支核实实际卷标签与初始化命令数，对齐原池成员及回执；纯目录分配不占真机|【破坏性风险】仅隔离夹具可模拟。实物分支涉及初始化、格式化或擦除时必须逐卷明确授权，核对条码、UUID 和数据销毁范围。未决时不得重做。|
