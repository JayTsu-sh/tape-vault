# 按层选测 · 跨层重复列出

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

去重主场景 749 个 / 分层执行项 1437 行 · 跨层场景 576 个

## T0 · 63 条

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-SLOT-01](../cases/06-media-movement.md#ft-slot-01)|末页地址报告截断|功能、边界|P1 / G2|T0 T1|共享槽|R1|
|[FT-SLOT-02](../cases/06-media-movement.md#ft-slot-02)|同一 I/E 地址跨页重复|功能、边界|P1 / G2|T0 T1|共享槽|R1|
|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)|物理库共享槽总量边界|功能、边界|P1 / G2|T0 T1|共享槽|R3|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|功能、异常|P1 / G0|T0 T1|通用|R0|
|[FT-SEC-03](../cases/18-security.md#ft-sec-03)|文件名及路径长度边界|功能、边界、输入安全|P1 / G0|T0|通用|R0|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|功能、异常|P1 / G0|T0 T1|通用|R1|
|[FT-SG-01](../cases/21-scsi-protocol.md#ft-sg-01)|SG_IO ABI 与方向|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-02](../cases/21-scsi-protocol.md#ft-sg-02)|无数据命令与双向误设|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-03](../cases/21-scsi-protocol.md#ft-sg-03)|CDB 多字节长度字段|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-04](../cases/21-scsi-protocol.md#ft-sg-04)|实际 sense 长度小于缓冲长度|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-05](../cases/21-scsi-protocol.md#ft-sg-05)|身份与预留命令有符号残差|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-06](../cases/21-scsi-protocol.md#ft-sg-06)|状态读取的残差与错误优先级|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-07](../cases/21-scsi-protocol.md#ft-sg-07)|多源状态原样捕获|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-01](../cases/21-scsi-protocol.md#ft-sense-01)|固定格式 sense 截断|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-02](../cases/21-scsi-protocol.md#ft-sense-02)|描述符格式 sense 越界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-03](../cases/21-scsi-protocol.md#ft-sense-03)|deferred 与 current 的诊断边界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-04](../cases/21-scsi-protocol.md#ft-sense-04)|未知 ASC 与 ASCQ 保真|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-05](../cases/21-scsi-protocol.md#ft-sense-05)|无效声明长度与状态不符|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-06](../cases/21-scsi-protocol.md#ft-sense-06)|文件标记与 EOM、ILI 组合|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-01](../cases/21-scsi-protocol.md#ft-block-01)|变长块按字节计数|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-02](../cases/21-scsi-protocol.md#ft-block-02)|固定块按块数计数|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-03](../cases/21-scsi-protocol.md#ft-block-03)|模式设置与读回矛盾|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-04](../cases/21-scsi-protocol.md#ft-block-04)|短记录与剩余字节|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-05](../cases/21-scsi-protocol.md#ft-block-05)|长度上限与乘积回绕|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-01](../cases/21-scsi-protocol.md#ft-map-01)|未加载地址图时提交搬移|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-02](../cases/21-scsi-protocol.md#ft-map-02)|地址区间首末与相邻空区|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-03](../cases/21-scsi-protocol.md#ft-map-03)|不同类型区间重叠|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-04](../cases/21-scsi-protocol.md#ft-map-04)|元素地址上溢|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-05](../cases/21-scsi-protocol.md#ft-map-05)|刷新失败使旧地址图失效|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-06](../cases/21-scsi-protocol.md#ft-map-06)|短描述符与字段越界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-07](../cases/21-scsi-protocol.md#ft-map-07)|完整扫描遗漏映射地址|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-08](../cases/21-scsi-protocol.md#ft-map-08)|元素访问与异常位|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-09](../cases/21-scsi-protocol.md#ft-map-09)|源槽与目的类型颠倒|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-10](../cases/21-scsi-protocol.md#ft-map-10)|地址图更新与路径顺序改变|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-01](../cases/22-ltfs-validation.md#ft-xml-01)|流式与整片解析的一致性|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-02](../cases/22-ltfs-validation.md#ft-xml-02)|大索引输入的预算阻断|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-03](../cases/22-ltfs-validation.md#ft-xml-03)|深目录嵌套与回退|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-04](../cases/22-ltfs-validation.md#ft-xml-04)|数值字段非法与溢出|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-05](../cases/22-ltfs-validation.md#ft-xml-05)|非法分区字段|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-06](../cases/22-ltfs-validation.md#ft-xml-06)|回调失败与完整索引路径|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-07](../cases/22-ltfs-validation.md#ft-xml-07)|扩展元素跨增量保留|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-EXT-01](../cases/22-ltfs-validation.md#ft-ext-01)|重复逻辑区间|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-02](../cases/22-ltfs-validation.md#ft-ext-02)|乱序但不重叠的区间|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-03](../cases/22-ltfs-validation.md#ft-ext-03)|部分重叠与恰好相接|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-04](../cases/22-ltfs-validation.md#ft-ext-04)|偏移加长度算术溢出|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-05](../cases/22-ltfs-validation.md#ft-ext-05)|末区间超过发布长度|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-01](../cases/22-ltfs-validation.md#ft-chain-01)|上一代指针形成环|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-02](../cases/22-ltfs-validation.md#ft-chain-02)|索引代次回退与冲突|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-03](../cases/22-ltfs-validation.md#ft-chain-03)|分区与索引类型不符|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-04](../cases/22-ltfs-validation.md#ft-chain-04)|跨卷前驱引用|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-UP-01](../cases/08-s3.md#ft-up-01)|摘要头长度与多值冲突|功能、边界|P1 / G1|T0 T1|通用|R1|
|[FT-PAGE-03](../cases/16-task-recovery.md#ft-page-03)|游标截断与重放|功能、边界|P1 / G1|T0 T1|通用|R1|
|[FT-EVENT-03](../cases/17-observability.md#ft-event-03)|多字节 JSON 与非法 UUID|功能、边界|P1 / G1|T0 T1|通用|R1|
|[FT-FILE-11](../cases/07-archive-read.md#ft-file-11)|单传输批缓冲与设备换代时的模式复核|功能、可靠性、边界|P0 / G1|T0 T2 T4|通用|R2|
|[FT-SEC-01](../cases/18-security.md#ft-sec-01)|畸形索引不能部分发布|功能、输入安全|P0 / G1|T0|通用|R2|
|[FT-SEC-02](../cases/18-security.md#ft-sec-02)|外部索引路径越界保护|功能、输入安全|P0 / G1|T0|通用|R2|
|[FT-SEC-06](../cases/18-security.md#ft-sec-06)|索引截断后的刷新回滚|功能、输入安全|P0 / G1|T0|通用|R2|
|[FT-SEC-08](../cases/18-security.md#ft-sec-08)|索引重放的内存与暂存预算|功能、输入安全|P0 / G1|T0|通用|R2|
|[FT-SEC-04](../cases/18-security.md#ft-sec-04)|外部名称编码错误与恢复|功能、异常、输入安全|P1 / G2|T0|通用|R0|
|[FT-SEC-05](../cases/18-security.md#ft-sec-05)|扩展属性超限与原值保护|功能、边界、输入安全|P1 / G2|T0|通用|R0|
|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)|介质过滤与容量告警策略边界|功能、边界|P1 / G2|T0 T1|通用|R1|
|[FT-S3-38](../cases/08-s3.md#ft-s3-38)|带 ACL、标签或服务端加密要求的上传必须拒绝|功能|P0 / G2|T0 T1 T3|通用|R2|
|[FT-S3-39](../cases/08-s3.md#ft-s3-39)|STANDARD 与不支持存储类别的对照|功能|P1 / G2|T0 T3|通用|R2|

## T1 · 306 条

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SREP-05](../cases/11-replication.md#ft-srep-05)|单驱双副本条件覆盖期间读取|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SEQ-02](../cases/13-scheduling.md#ft-seq-02)|单驱写尾与异卷请求先后顺序|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-03](../cases/13-scheduling.md#ft-seq-03)|单驱等待期间 B 客户端退出|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|功能|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-06](../cases/13-scheduling.md#ft-seq-06)|同卷读者全部退出后释放排队位置|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[FT-SEQ-07](../cases/13-scheduling.md#ft-seq-07)|同卷新增等待者不能挤占已排队的另一卷|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[HA-SEQ-02](../cases/13-scheduling.md#ha-seq-02)|冷读入口进程异常退出后等待租期收尾|可靠性、故障恢复|P0 / G2|T1 T2 T3|仅单驱|R3|
|[FT-REC-10](../cases/12-capacity-reclaim.md#ft-rec-10)|单驱池删除文件后申请回收的资源提示与保护|功能|P0 / G2|T1 T3|仅单驱|R4|
|[END-05](../cases/20-endurance.md#end-05)|频繁断连重连后冷召回等待记录回收|性能、长稳|P1 / G3|T1 T2 T3|仅单驱|R3|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)|纯机械共享槽禁止越权操作|功能、可靠性|P0 / G1|T1 T2|共享槽|R3|
|[FT-IE-01](../cases/06-media-movement.md#ft-ie-01)|共享 I/E · 映射|功能、共享槽|P1 / G2|T1 T4|共享槽|R0|
|[FT-SLOT-01](../cases/06-media-movement.md#ft-slot-01)|末页地址报告截断|功能、边界|P1 / G2|T0 T1|共享槽|R1|
|[FT-SLOT-02](../cases/06-media-movement.md#ft-slot-02)|同一 I/E 地址跨页重复|功能、边界|P1 / G2|T0 T1|共享槽|R1|
|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03)|布局提交前盘点代次已变|可靠性、恢复|P1 / G2|T1 T2|共享槽|R1|
|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)|物理库共享槽总量边界|功能、边界|P1 / G2|T0 T1|共享槽|R3|
|[FT-IE-03](../cases/06-media-movement.md#ft-ie-03)|共享 I/E · 冲突|功能、共享槽|P0 / G2|T1 T2|共享槽|R3|
|[FT-LOG-08](../cases/03-logical-library.md#ft-log-08)|逻辑库资源忙时禁止跨域借用|功能|P1 / G1|T1|双驱及以上|R1|
|[FT-TASK-02](../cases/16-task-recovery.md#ft-task-02)|取消尚未开始迁移的双驱回收任务|功能、可靠性|P0 / G1|T1|双驱及以上|R1|
|[FT-REP-02](../cases/11-replication.md#ft-rep-02)|各成员卷已驻驱时归档新文件与逐成员独立读取|功能|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-REP-06](../cases/11-replication.md#ft-rep-06)|慢成员与取消竞争|功能、并发|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-REP-07](../cases/11-replication.md#ft-rep-07)|损坏成员与同版健康副本|功能、异常|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-03](../cases/13-scheduling.md#ft-io-03)|同池双驱并行读|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-05](../cases/13-scheduling.md#ft-io-05)|暂停驱动与矛盾位置|功能|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-ONB-12](../cases/02-library-lifecycle.md#ft-onb-12)|仅第二驱动存在外部注册时拒绝整库纳管|功能、异常|P0 / G1|T1 T4|双驱及以上|R3|
|[FT-ONB-13](../cases/02-library-lifecycle.md#ft-onb-13)|仅第二驱动装带时仍按整库纳管|功能、异常|P0 / G1|T1 T4|双驱及以上|R3|
|[FT-ONB-14](../cases/02-library-lifecycle.md#ft-onb-14)|多驱动全量登记与路径去重|功能|P0 / G1|T1 T4|双驱及以上|R3|
|[FT-CHG-03](../cases/04-drive-changer.md#ft-chg-03)|两个驱动竞争召回同一盘磁带|功能|P0 / G1|T1 T3 T4|双驱及以上|R3|
|[FT-STAT-04](../cases/05-pool-media.md#ft-stat-04)|介质回收后重算源卷与目的卷容量|功能|P1 / G1|T1 T3 T4|双驱及以上|R4|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|功能|P0 / G1|T1 T2 T4|双驱及以上|R4|
|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01)|子上传已提交未收到响应|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02)|两个执行者竞争第三个后继|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[FT-IO-07](../cases/13-scheduling.md#ft-io-07)|双驱混合读写与角色对换|功能|P1 / G2|T1 T3 T4|双驱及以上|R2|
|[FT-POOL-09](../cases/05-pool-media.md#ft-pool-09)|挂载上限约束真实装载|功能、边界|P1 / G2|T1 T4|双驱及以上|R3|
|[FT-SAFE-03](../cases/05-pool-media.md#ft-safe-03)|回收迁移中分别申请源卷和目的卷出库|功能|P0 / G2|T1 T2 T3|双驱及以上|R4|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|可靠性、边界|P1 / G2|T1 T2 T4|双驱及以上|R4|
|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01)|长链断点时接管保留源卷|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02)|退休源引用前跨域增加引用|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-IE-10](../cases/06-media-movement.md#ha-ie-10)|共享 I/E 批次提交未知后继续原队列|可靠性|P1 / G1|T1 T2|受控共享槽|R3|
|[HA-DR-07](../cases/15-fdb-recovery.md#ha-dr-07)|共享 I/E 交接中恢复管理域和原认领|可靠性、故障恢复|P0 / G2|T1 T2 T3|受控共享槽|R2|
|[FT-IE-09](../cases/06-media-movement.md#ft-ie-09)|共享 I/E · 取消与过期|功能、共享槽|P0 / G2|T1 T2|受控共享槽|R3|
|[FT-IE-10](../cases/06-media-movement.md#ft-ie-10)|共享 I/E · 幂等|功能、共享槽|P0 / G2|T1 T4|受控共享槽|R3|
|[FT-EE-01](../cases/10-ltfs.md#ft-ee-01)|EE 历史卷默认导入|功能、兼容|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-02](../cases/10-ltfs.md#ft-ee-02)|多盘导入部分失败|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-03](../cases/10-ltfs.md#ft-ee-03)|自定义导入根目录|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-04](../cases/10-ltfs.md#ft-ee-04)|目录合并遇到同名冲突|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-05](../cases/10-ltfs.md#ft-ee-05)|同卷重复扫描与旧索引|功能、可靠性|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-06](../cases/10-ltfs.md#ft-ee-06)|归档后交还 EE 独立读取|功能、兼容|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-07](../cases/10-ltfs.md#ft-ee-07)|外部新增后刷新|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-08](../cases/10-ltfs.md#ft-ee-08)|外部改写与刷新中断|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-09](../cases/10-ltfs.md#ft-ee-09)|外部删除与旧记录防复活|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-10](../cases/10-ltfs.md#ft-ee-10)|两轮交接与再次归档|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)|在线已分池卷出库保护|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-EXP-08](../cases/06-media-movement.md#ft-exp-08)|目标槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-06](../cases/06-media-movement.md#ft-inb-06)|存储槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-07](../cases/06-media-movement.md#ft-inb-07)|重复条码|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-13](../cases/06-media-movement.md#ft-inb-13)|入库后的资源隔离|功能、可靠性|P0 / G1|T1 T3|独占槽|R3|
|[FT-EXP-15](../cases/06-media-movement.md#ft-exp-15)|原卷已预约未装载时申请出库|功能|P0 / G1|T1 T2 T3|独占槽|R3|
|[FT-INB-08](../cases/06-media-movement.md#ft-inb-08)|条码不可读|功能、可靠性|P1 / G2|T1 T2|独占槽|R3|
|[FT-INB-15](../cases/06-media-movement.md#ft-inb-15)|原卷离库时同路径换版，回库不得复活旧版|功能|P0 / G2|T1 T3 T4|独占槽|R3|
|[FT-RETRY-01](../cases/16-task-recovery.md#ft-retry-01)|搬带响应超时后用户在另一节点重复提交原请求|功能|P0 / G2|T1 T2 T3|独占槽|R3|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|可靠性、并发|P0 / G1|T1 T2|跨物理库|R1|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|功能|P0 / G1|T1 T2 T3 T4|跨物理库|R2|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|功能|P0 / G1|T1 T3 T4|跨物理库|R3|
|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01)|同库持锁执行端崩溃时竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02)|旧释放回调与后继占用竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[FT-DUAL-03](../cases/11-replication.md#ft-dual-03)|多文件连续追加保持两侧历史可读|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[FT-DUAL-05](../cases/11-replication.md#ft-dual-05)|覆盖写期间的双库版本切换|功能|P0 / G2|T1 T2 T4|跨物理库|R2|
|[FT-DUAL-06](../cases/11-replication.md#ft-dual-06)|双库改名与删除的目录及引用保护|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[FT-DUAL-07](../cases/11-replication.md#ft-dual-07)|A 卷容量不足换卷，B 仍有余量|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|功能、异常|P1 / G0|T0 T1|通用|R0|
|[FT-S3-01](../cases/08-s3.md#ft-s3-01)|桶映射及区域查询|功能|P1 / G0|T1|通用|R0|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|功能、异常|P1 / G0|T0 T1|通用|R1|
|[FT-LOG-01](../cases/03-logical-library.md#ft-log-01)|逻辑库资源可见性|功能|P1 / G0|T1|通用|R1|
|[FT-LOG-02](../cases/03-logical-library.md#ft-log-02)|拒绝重复划分独占资源|功能、异常|P0 / G0|T1|通用|R1|
|[FT-ASG-07](../cases/05-pool-media.md#ft-asg-07)|跨池并发认领|功能、并发|P0 / G0|T1|通用|R1|
|[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01)|新建普通池并发现桶|功能、并发|P1 / G0|T1|通用|R1|
|[FT-S3-25](../cases/08-s3.md#ft-s3-25)|摘要分页边界与错误页|功能、异常、边界|P0 / G0|T1 T3|通用|R2|
|[FT-LIB-01](../cases/02-library-lifecycle.md#ft-lib-01)|库清单与设备身份|功能|P1 / G1|T1 T4|通用|R0|
|[FT-LIB-04](../cases/02-library-lifecycle.md#ft-lib-04)|错误库标识隔离|功能、异常|P1 / G1|T1|通用|R0|
|[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01)|介质归属查询与过滤|功能|P1 / G1|T1 T4|通用|R0|
|[FT-S3-03](../cases/08-s3.md#ft-s3-03)|HEAD 元数据查询不装带|功能|P1 / G1|T1|通用|R0|
|[FT-S3-06](../cases/08-s3.md#ft-s3-06)|V2 分页的完整性|功能、边界|P2 / G1|T1|通用|R0|
|[FT-META-02](../cases/19-performance.md#ft-meta-02)|同一文件跨入口查元数据不召回磁带|功能|P1 / G1|T1 T3 T4|通用|R0|
|[FT-CLI-03](../cases/01-cluster.md#ft-cli-03)|CLI 建池、VIP 改名与异节点回查|功能|P1 / G1|T1 T2|通用|R1|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|功能|P1 / G1|T1 T2 T4|通用|R1|
|[FT-LOG-03](../cases/03-logical-library.md#ft-log-03)|划入含未分池数据带的存储槽|功能|P1 / G1|T1|通用|R1|
|[FT-LOG-04](../cases/03-logical-library.md#ft-log-04)|拒绝划入介质身份不明或存在活动引用的槽位|功能、异常|P0 / G1|T1|通用|R1|
|[FT-LOG-06](../cases/03-logical-library.md#ft-log-06)|修改资源清单释放含带槽并重新分配|功能|P1 / G1|T1|通用|R1|
|[FT-LOG-07](../cases/03-logical-library.md#ft-log-07)|含带槽存在引用或库存无效时拒绝释放|功能、异常|P0 / G1|T1|通用|R1|
|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02)|受理后划拨者退出|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03)|解绑准入与新预约竞争|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04)|旧修订回调晚于二次分配|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[FT-DRV-01](../cases/04-drive-changer.md#ft-drv-01)|驱动角色与暂停的调度实效|功能|P1 / G1|T1|通用|R1|
|[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03)|物理设备与策略查询|功能|P2 / G1|T1 T4|通用|R1|
|[FT-ASG-05](../cases/05-pool-media.md#ft-asg-05)|重复分配同一卷|功能、可靠性|P1 / G1|T1|通用|R1|
|[FT-ASG-06](../cases/05-pool-media.md#ft-asg-06)|跨池冲突|功能、异常|P0 / G1|T1|通用|R1|
|[FT-ASG-09](../cases/05-pool-media.md#ft-asg-09)|成员与容量统计|功能、边界|P1 / G1|T1|通用|R1|
|[FT-ASG-14](../cases/05-pool-media.md#ft-asg-14)|跨逻辑库隔离|功能、可靠性|P0 / G1|T1|通用|R1|
|[FT-ASG-17](../cases/05-pool-media.md#ft-asg-17)|无已发布文件但存在未决依赖时解绑|功能、可靠性|P0 / G1|T1|通用|R1|
|[FT-POOL-04](../cases/05-pool-media.md#ft-pool-04)|有成员池禁止删除|功能|P1 / G1|T1|通用|R1|
|[FT-POOL-06](../cases/05-pool-media.md#ft-pool-06)|建池前混合条码预检|功能|P1 / G1|T1|通用|R1|
|[FT-TAPE-07](../cases/05-pool-media.md#ft-tape-07)|拒绝解绑仍有文件引用的卷|功能、异常|P0 / G1|T1|通用|R1|
|[FT-POL-01](../cases/05-pool-media.md#ft-pol-01)|存量低空间池切换告警开关|功能、边界|P1 / G1|T1|通用|R1|
|[FT-POL-02](../cases/05-pool-media.md#ft-pol-02)|同修订同时修改介质与阈值|功能、边界|P1 / G1|T1|通用|R1|
|[FT-POL-03](../cases/05-pool-media.md#ft-pol-03)|介质过滤取消后仍受兼容性限制|功能、边界|P1 / G1|T1|通用|R1|
|[FT-FILE-08](../cases/07-archive-read.md#ft-file-08)|同一读版本内解析目录、历史与布局|功能、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-09](../cases/07-archive-read.md#ft-file-09)|普通批次目录归并的并发上限与失败排空|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-10](../cases/07-archive-read.md#ft-file-10)|同一改名任务的并发清单捕获与旧游标恢复|功能、并发、可靠性|P0 / G1|T1 T2|通用|R1|
|[FT-S3-21](../cases/08-s3.md#ft-s3-21)|启动参数边界与互斥|功能、并发、边界|P0 / G1|T1|通用|R1|
|[FT-S3-23](../cases/08-s3.md#ft-s3-23)|错误配置与重读恢复|功能、异常|P0 / G1|T1|通用|R1|
|[FT-S3-30](../cases/08-s3.md#ft-s3-30)|同一对象在文件属性物化前后的响应一致性|功能、并发|P0 / G1|T1 T2|通用|R1|
|[FT-UP-01](../cases/08-s3.md#ft-up-01)|摘要头长度与多值冲突|功能、边界|P1 / G1|T0 T1|通用|R1|
|[HA-UP-02](../cases/08-s3.md#ha-up-02)|声明长度未收齐时保护旧版本|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-UP-03](../cases/08-s3.md#ha-up-03)|失败上传退出与同键重试隔离|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[FT-PAGE-01](../cases/16-task-recovery.md#ft-page-01)|翻页时新增相同状态任务|功能、边界|P1 / G1|T1|通用|R1|
|[FT-PAGE-02](../cases/16-task-recovery.md#ft-page-02)|页尾任务在两页间转终态|功能、边界|P1 / G1|T1|通用|R1|
|[FT-PAGE-03](../cases/16-task-recovery.md#ft-page-03)|游标截断与重放|功能、边界|P1 / G1|T0 T1|通用|R1|
|[FT-EVT-01](../cases/17-observability.md#ft-evt-01)|真实管理事件与类型过滤|功能、可靠性|P1 / G1|T1|通用|R1|
|[FT-EVT-02](../cases/17-observability.md#ft-evt-02)|未确认批次重读与整批确认|功能、异常|P1 / G1|T1|通用|R1|
|[HA-EVENT-01](../cases/17-observability.md#ha-event-01)|注入提交结果未知|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[FT-EVENT-02](../cases/17-observability.md#ft-event-02)|同 UUID 不同内容同时注入|功能、边界|P1 / G1|T1|通用|R1|
|[FT-EVENT-03](../cases/17-observability.md#ft-event-03)|多字节 JSON 与非法 UUID|功能、边界|P1 / G1|T0 T1|通用|R1|
|[FT-SEC-09](../cases/18-security.md#ft-sec-09)|多字节名称在长度限制两侧的跨入口一致性|功能、边界、输入安全|P1 / G1|T1|通用|R1|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06)|校验卷标及索引链|功能|P1 / G1|T1 T4|通用|R2|
|[FT-TAPE-10](../cases/05-pool-media.md#ft-tape-10)|异常卷上线与黑名单选带|功能、异常|P1 / G1|T1 T3 T4|通用|R2|
|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)|原生准备与首次上传|功能|P1 / G1|T1 T4|通用|R2|
|[FT-FILE-02](../cases/07-archive-read.md#ft-file-02)|拒绝重复创建与过期版本覆盖|功能、异常|P0 / G1|T1 T4|通用|R2|
|[FT-FILE-03](../cases/07-archive-read.md#ft-file-03)|覆盖后查询原始回执|功能|P0 / G1|T1 T3|通用|R2|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06)|原生改名与版本约束|功能|P1 / G1|T1 T3|通用|R2|
|[FT-ID-01](../cases/07-archive-read.md#ft-id-01)|两池同路径同内容，单侧修改不串池|功能|P0 / G1|T1 T3|通用|R2|
|[FT-ID-02](../cases/07-archive-read.md#ft-id-02)|同名文件删除后用相同字节重建|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-02](../cases/08-s3.md#ft-s3-02)|1 GiB 定长 PUT 与完整 GET 校验|功能|P1 / G1|T1 T4|通用|R2|
|[FT-S3-08](../cases/08-s3.md#ft-s3-08)|覆盖与过期 ETag 写保护|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|功能、边界|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-11](../cases/08-s3.md#ft-s3-11)|单次 Range GET 的 256 MiB 边界|功能、边界|P0 / G1|T1 T3|通用|R2|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|功能、异常|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-16](../cases/08-s3.md#ft-s3-16)|非法键与文件目录冲突|功能、异常|P0 / G1|T1 T3|通用|R2|
|[FT-S3-17](../cases/08-s3.md#ft-s3-17)|同桶改名及 token 约束|功能|P1 / G1|T1 T3|通用|R2|
|[FT-S3-18](../cases/08-s3.md#ft-s3-18)|条件删除及重复删除|功能、可靠性|P1 / G1|T1 T3|通用|R2|
|[FT-S3-20](../cases/08-s3.md#ft-s3-20)|默认额度和占满保护|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-22](../cases/08-s3.md#ft-s3-22)|热调低与调高|功能|P1 / G1|T1 T3|通用|R2|
|[FT-S3-24](../cases/08-s3.md#ft-s3-24)|分节点及转发额度隔离|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-26](../cases/08-s3.md#ft-s3-26)|路径改名与候选放置竞争|功能、并发|P1 / G1|T1 T2|通用|R2|
|[FT-S3-28](../cases/08-s3.md#ft-s3-28)|上传校验头与未支持操作拒绝|功能、异常|P0 / G1|T1 T3|通用|R2|
|[FT-S3-29](../cases/08-s3.md#ft-s3-29)|相邻流式读末帧保护|功能|P0 / G1|T1 T4|通用|R2|
|[FT-S3-35](../cases/08-s3.md#ft-s3-35)|跨节点并发 PUT 使用相同操作号|功能|P0 / G1|T1 T2 T3|通用|R2|
|[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02)|创建、偏移写、追加与截断|功能|P0 / G1|T1 T4|通用|R2|
|[FT-FUSE-04](../cases/09-fuse.md#ft-fuse-04)|打开句柄跨改名|功能|P1 / G1|T1 T3|通用|R2|
|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)|连续追加与增量索引位置|功能|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02)|后台同步与前台排队|功能、并发|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-06](../cases/10-ltfs.md#ft-idx-06)|收尾空间不足|功能|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-07](../cases/10-ltfs.md#ft-idx-07)|跨周期完整检查点与冷挂载重放|功能|P0 / G1|T1 T4|通用|R2|
|[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01)|最后可用容量并发预约|功能、并发、边界|P0 / G1|T1 T4|通用|R2|
|[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02)|提前 EOM 与短写|功能|P0 / G1|T1 T4|通用|R2|
|[FT-SEC-07](../cases/18-security.md#ft-sec-07)|标签与索引卷 UUID 冲突|功能、异常、输入安全|P0 / G1|T1|通用|R2|
|[FT-HOF-07](../cases/02-library-lifecycle.md#ft-hof-07)|交还后保留目录及历史|功能、可靠性|P0 / G1|T1 T3|通用|R3|
|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|空清单启动与只读发现|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02)|外部注册或预留阻止首次纳管|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03)|首次整库纳管与上线门槛|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-04](../cases/02-library-lifecycle.md#ft-onb-04)|重复纳管保持目录身份，变更选项被拒绝|功能、异常|P0 / G1|T1 T3|通用|R3|
|[FT-ONB-06](../cases/02-library-lifecycle.md#ft-onb-06)|未纳管候选不能直接使用|功能|P0 / G1|T1 T3|通用|R3|
|[FT-ONB-07](../cases/02-library-lifecycle.md#ft-onb-07)|保留槽内数据带完成首次纳管|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-09](../cases/02-library-lifecycle.md#ft-onb-09)|首次上线后的资源初态|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11)|默认纳管受阻后按原参数手动恢复|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-16](../cases/02-library-lifecycle.md#ft-onb-16)|首次启用自动续跑后解除纳管阻塞|功能|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-01](../cases/02-library-lifecycle.md#ha-onb-01)|受理节点退出后跨节点查询|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-02](../cases/02-library-lifecycle.md#ha-onb-02)|纳管登记期间 Leader 切换|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-04](../cases/02-library-lifecycle.md#ha-onb-04)|纳管响应丢失后找回原结果|可靠性、异常|P0 / G1|T1 T4|通用|R3|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-11](../cases/05-pool-media.md#ft-pool-11)|空池首次写入与加入第一盘卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-13](../cases/05-pool-media.md#ft-pool-13)|池内所有磁带离线再恢复原卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-15](../cases/05-pool-media.md#ft-pool-15)|存储池无合法写驱时的提示与恢复|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-16](../cases/05-pool-media.md#ft-pool-16)|本池余量不足时禁止借用其他池磁带|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-17](../cases/05-pool-media.md#ft-pool-17)|最后一盘空卷解绑再分配|功能|P1 / G1|T1 T3|通用|R3|
|[FT-STAT-02](../cases/05-pool-media.md#ft-stat-02)|普通池和双副本池容量的统计口径|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-SAFE-01](../cases/05-pool-media.md#ft-safe-01)|读取在途时申请解绑，读完后仍有有效引用|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-SEQ-01](../cases/07-archive-read.md#ft-seq-01)|召回先到与介质先到|功能、时序|P0 / G1|T1 T2 T4|通用|R3|
|[FT-S3-04](../cases/08-s3.md#ft-s3-04)|已发布对象的真实冷读|功能|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-03](../cases/10-ltfs.md#ft-idx-03)|同步后重复释放|功能、可靠性|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04)|单卷释放的双分区证明|功能|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)|整库排空后的同步范围|功能|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08)|逻辑停用、原位同步与机械卸载边界|功能、边界|P0 / G1|T1 T4|通用|R3|
|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)|既有 LTFS 卷导入|功能、兼容|P0 / G1|T1 T4|通用|R3|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-05](../cases/12-capacity-reclaim.md#ft-cap-05)|池合计足够但任一单卷均放不下一个文件|功能|P0 / G1|T1 T3|通用|R3|
|[FT-CAP-06](../cases/12-capacity-reclaim.md#ft-cap-06)|并发追加同时触发换卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-07](../cases/12-capacity-reclaim.md#ft-cap-07)|文件数到上限但物理容量仍充足时改选卷|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-IO-06](../cases/13-scheduling.md#ft-io-06)|连续整读的 VCR 锚点边界|功能、边界|P0 / G1|T1 T3 T4|通用|R3|
|[FT-IO-08](../cases/13-scheduling.md#ft-io-08)|排队 GET 与到期释放竞争|功能、并发|P0 / G1|T1 T3 T4|通用|R3|
|[FT-ONB-10](../cases/02-library-lifecycle.md#ft-onb-10)|新库首次建池与业务闭环|功能|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)|新池选单卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-02](../cases/05-pool-media.md#ft-asg-02)|新池选多卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-04](../cases/05-pool-media.md#ft-asg-04)|已有池批量分配|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-08](../cases/05-pool-media.md#ft-asg-08)|批量部分失败|功能、异常|P1 / G1|T1 T4|通用|R4|
|[FT-ASG-10](../cases/05-pool-media.md#ft-asg-10)|新成员业务可用|功能、可靠性|P1 / G1|T1 T4|通用|R4|
|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)|初始化确认门槛|功能|P0 / G1|T1 T2|通用|R4|
|[FT-TAPE-03](../cases/05-pool-media.md#ft-tape-03)|专用空白带分配与初始化|功能|P0 / G1|T1 T4|通用|R4|
|[FT-FMT-07](../cases/05-pool-media.md#ft-fmt-07)|已分池介质保护|功能、可靠性|P0 / G1|T1 T2|通用|R4|
|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)|入池已预约未发令时切换执行权|可靠性、并发|P0 / G1|T1 T2 T4|通用|R4|
|[FT-CLI-02](../cases/01-cluster.md#ft-cli-02)|管理请求超时后跨节点查询|功能|P1 / G2|T1|通用|R0|
|[FT-TAPE-09](../cases/05-pool-media.md#ft-tape-09)|清洗带误导入保护|功能|P1 / G2|T1|通用|R0|
|[FT-S3-05](../cases/08-s3.md#ft-s3-05)|公共前缀与目录分隔符|功能|P2 / G2|T1|通用|R0|
|[FT-S3-07](../cases/08-s3.md#ft-s3-07)|V1 列表兼容与起点|功能、兼容|P2 / G2|T1|通用|R0|
|[FT-META-01](../cases/19-performance.md#ft-meta-01)|目录分页与深层路径|功能、边界|P2 / G2|T1|通用|R0|
|[PERF-X-12](../cases/19-performance.md#perf-x-12)|大规模目录访问|性能|P1 / G2|T1|通用|R0|
|[PERF-X-17](../cases/19-performance.md#perf-x-17)|独立 FDB 元数据读写基线|性能|P1 / G2|T1|通用|R0|
|[FT-LOG-05](../cases/03-logical-library.md#ft-log-05)|修改及删除空逻辑库后释放资源|功能|P1 / G2|T1|通用|R1|
|[FT-LIB-05](../cases/04-drive-changer.md#ft-lib-05)|修改驱动角色并恢复|功能|P1 / G2|T1|通用|R1|
|[FT-ASG-13](../cases/05-pool-media.md#ft-asg-13)|解绑后重新分配|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-POOL-02](../cases/05-pool-media.md#ft-pool-02)|修改空池名称|功能|P2 / G2|T1|通用|R1|
|[FT-POOL-05](../cases/05-pool-media.md#ft-pool-05)|删除独立空池|功能|P1 / G2|T1|通用|R1|
|[FT-POOL-08](../cases/05-pool-media.md#ft-pool-08)|物理库直接建池与改名分页|功能、边界|P1 / G2|T1|通用|R1|
|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)|介质过滤与容量告警策略边界|功能、边界|P1 / G2|T0 T1|通用|R1|
|[FT-FILE-04](../cases/07-archive-read.md#ft-file-04)|目录、属性与子项枚举|功能|P2 / G2|T1|通用|R1|
|[FT-S3-27](../cases/08-s3.md#ft-s3-27)|桶路由补录、退役与列举上限|功能、边界|P1 / G2|T1|通用|R1|
|[FT-ROUTE-01](../cases/08-s3.md#ft-route-01)|池改名与定向读写并行|功能、边界|P1 / G2|T1 T3|通用|R1|
|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02)|退役空池与首次写竞争|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03)|同名新池不继承退役桶|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[FT-S3-36](../cases/08-s3.md#ft-s3-36)|桶管理请求不得创建、删除或重配存储池|功能|P1 / G2|T1 T3|通用|R1|
|[FT-FUSE-05](../cases/09-fuse.md#ft-fuse-05)|目录创建与非空删除保护|功能|P1 / G2|T1|通用|R1|
|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01)|旧挂载恢复晚于新版本提交|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02)|rename 受理后挂载端退出|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03)|rename 成功未送达后重挂|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[FT-BACK-01](../cases/15-fdb-recovery.md#ft-back-01)|备份截点跨越成组目录事务|功能、边界|P1 / G2|T1|通用|R1|
|[FT-BACK-02](../cases/15-fdb-recovery.md#ft-back-02)|增量备份缺段或顺序错误|功能、边界|P1 / G2|T1 T2|通用|R1|
|[FT-BACK-03](../cases/15-fdb-recovery.md#ft-back-03)|恢复目标含异域哨兵|功能、边界|P1 / G2|T1 T2|通用|R1|
|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01)|GET 首次目录点查超时|功能、边界|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03)|归档意图已落盘后准入超时|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04)|持久后发布事务持续冲突|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05)|发布事务结果未知并跨节点查询|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[FT-TASK-01](../cases/16-task-recovery.md#ft-task-01)|按完整任务 ID 核对列表、详情与终态|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-TASK-03](../cases/16-task-recovery.md#ft-task-03)|管理任务列表分页与跨域游标|功能、边界|P2 / G2|T1|通用|R1|
|[FT-RETRY-02](../cases/16-task-recovery.md#ft-retry-02)|分配结果未明时复用原操作号改变参数|功能|P0 / G2|T1 T2|通用|R1|
|[FT-EVT-03](../cases/17-observability.md#ft-evt-03)|同名消费者重建隔离|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-EVT-04](../cases/17-observability.md#ft-evt-04)|七类真实事件与陈旧观测|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-EVT-05](../cases/17-observability.md#ft-evt-05)|注入幂等与业务通知原子提交|功能、可靠性|P1 / G2|T1|通用|R1|
|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01)|消费者积压后断流|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[FT-WATCH-02](../cases/17-observability.md#ft-watch-02)|多消费者独立确认|功能、边界|P1 / G2|T1|通用|R1|
|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03)|重连后旧批迟到 ACK|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[FT-HOF-19](../cases/02-library-lifecycle.md#ft-hof-19)|交还预览过期、强制确认与原请求重放|功能|P0 / G2|T1 T3|通用|R2|
|[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03)|修改挂载上限|功能、边界|P1 / G2|T1 T3|通用|R2|
|[FT-POOL-07](../cases/05-pool-media.md#ft-pool-07)|文件数上限阻止追加但允许读取|功能、边界|P1 / G2|T1 T4|通用|R2|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|功能|P1 / G2|T1 T3 T4|通用|R2|
|[FT-TAPE-11](../cases/05-pool-media.md#ft-tape-11)|校验损坏链与标签诊断|功能、异常|P1 / G2|T1 T3|通用|R2|
|[FT-HEALTH-02](../cases/05-pool-media.md#ft-health-02)|永久介质故障跨重启和重新分配持续保护|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-FILE-07](../cases/07-archive-read.md#ft-file-07)|空文件发布和读回|功能|P1 / G2|T1 T3|通用|R2|
|[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01)|原生 Range 会话乱序接收并按文件偏移提交|功能|P0 / G2|T1 T3|通用|R2|
|[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02)|Range 计划与会话身份校验|功能|P0 / G2|T1 T3|通用|R2|
|[FT-FILE-12](../cases/07-archive-read.md#ft-file-12)|普通受管写统一延迟索引及旧格式兼容|功能|P0 / G2|T1 T3|通用|R2|
|[FT-VIS-01](../cases/07-archive-read.md#ft-vis-01)|新文件已落带但尚未发布时，其他客户端能看到什么|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-ID-03](../cases/07-archive-read.md#ft-id-03)|两个独立文件内容相同，删除一份不影响另一份|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-09](../cases/08-s3.md#ft-s3-09)|条件 GET 与 HEAD|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-12](../cases/08-s3.md#ft-s3-12)|后缀、开放区间与非法范围|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-14](../cases/08-s3.md#ft-s3-14)|元数据持久化与替换|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-15](../cases/08-s3.md#ft-s3-15)|中文、空格和加号的路径语义|功能|P2 / G2|T1 T3|通用|R2|
|[FT-S3-19](../cases/08-s3.md#ft-s3-19)|时间条件与标签优先级|功能|P1 / G2|T1 T3|通用|R2|
|[HA-HTTP-01](../cases/08-s3.md#ha-http-01)|条件 PUT 受理后入口退出|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-03](../cases/08-s3.md#ha-http-03)|发布前条件覆盖与改名竞争|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-04](../cases/08-s3.md#ha-http-04)|条件覆盖已发布但 HTTP 断开|可靠性、恢复|P0 / G2|T1 T3|通用|R2|
|[HA-HTTP-05](../cases/08-s3.md#ha-http-05)|删除结果未知后同名重建|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-06](../cases/08-s3.md#ha-http-06)|RenameObject 成功响应丢失|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[FT-S3-32](../cases/08-s3.md#ft-s3-32)|带操作号的普通 PUT 重放返回原回执|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-33](../cases/08-s3.md#ft-s3-33)|操作号指纹冲突与非法 UUID|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-37](../cases/08-s3.md#ft-s3-37)|批量删除、对象 ACL 和标签请求保护原对象|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-38](../cases/08-s3.md#ft-s3-38)|带 ACL、标签或服务端加密要求的上传必须拒绝|功能|P0 / G2|T0 T1 T3|通用|R2|
|[FT-FUSE-01](../cases/09-fuse.md#ft-fuse-01)|默认只读挂载|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03)|链接与扩展属性|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-06](../cases/09-fuse.md#ft-fuse-06)|多写句柄共享进度|功能|P1 / G2|T1 T3 T4|通用|R2|
|[FT-FUSE-08](../cases/09-fuse.md#ft-fuse-08)|排他创建与禁止覆盖改名|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-09](../cases/09-fuse.md#ft-fuse-09)|旧句柄与同名重建|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-10](../cases/09-fuse.md#ft-fuse-10)|跨卷改名部分完成|功能|P1 / G2|T1 T3|通用|R2|
|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03)|队列准入提交后通知丢失|可靠性、恢复|P1 / G2|T1 T2|通用|R2|
|[HA-DR-04](../cases/15-fdb-recovery.md#ha-dr-04)|正文已发布但索引未追平时恢复目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-05](../cases/15-fdb-recovery.md#ha-dr-05)|仅一份已持久时恢复双副本目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-06](../cases/15-fdb-recovery.md#ha-dr-06)|整库交还中途恢复旧目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[FT-TASK-05](../cases/16-task-recovery.md#ft-task-05)|统一 acquire 分流与生命周期历史任务查询|功能|P0 / G2|T1 T3|通用|R2|
|[FT-OBS-03](../cases/17-observability.md#ft-obs-03)|双副本归档长时间等待时从父任务定位受阻成员|功能|P1 / G2|T1 T2 T3|通用|R2|
|[FT-HOF-08](../cases/02-library-lifecycle.md#ft-hof-08)|相同交还操作幂等重放|功能、可靠性|P1 / G2|T1 T2|通用|R3|
|[FT-HOF-09](../cases/02-library-lifecycle.md#ft-hof-09)|拒绝无效交还引用|功能、异常|P1 / G2|T1 T2|通用|R3|
|[FT-ONB-05](../cases/02-library-lifecycle.md#ft-onb-05)|发现结果保留部分节点的扫描错误|功能、异常|P1 / G2|T1 T4|通用|R3|
|[FT-ONB-08](../cases/02-library-lifecycle.md#ft-onb-08)|跨节点重复提交相同纳管参数|功能、可靠性|P1 / G2|T1 T3|通用|R3|
|[FT-ONB-15](../cases/02-library-lifecycle.md#ft-onb-15)|旧 Active 路由缺少纳管记录时停止接入|功能|P1 / G2|T1 T2|通用|R3|
|[FT-ONB-17](../cases/02-library-lifecycle.md#ft-onb-17)|默认阻塞期间只读查询不触发恢复|功能|P1 / G2|T1 T2|通用|R3|
|[FT-ONB-18](../cases/02-library-lifecycle.md#ft-onb-18)|默认阻塞期间拒绝改变原纳管选项|功能、异常|P1 / G2|T1 T2|通用|R3|
|[HA-ONB-05](../cases/02-library-lifecycle.md#ha-onb-05)|部分节点扫描失败后恢复可见性|可靠性、异常|P1 / G2|T1 T4|通用|R3|
|[HA-ONB-06](../cases/02-library-lifecycle.md#ha-onb-06)|自动恢复与人工处置边界|可靠性、边界|P1 / G2|T1 T4|通用|R3|
|[FT-ONB-19](../cases/02-library-lifecycle.md#ft-onb-19)|预载磁带原位登记与空槽保留|功能|P0 / G2|T1 T4|通用|R3|
|[FT-ONB-20](../cases/02-library-lifecycle.md#ft-onb-20)|预载介质无法分配足够空槽时不提前上线|功能|P0 / G2|T1 T4|通用|R3|
|[FT-CHG-02](../cases/04-drive-changer.md#ft-chg-02)|无合法归槽位置时保护已装载卷|功能|P0 / G2|T1 T2 T3|通用|R3|
|[FT-TAPE-08](../cases/05-pool-media.md#ft-tape-08)|解除空卷归属|功能|P1 / G2|T1 T4|通用|R3|
|[FT-SAFE-02](../cases/05-pool-media.md#ft-safe-02)|磁带预约后改黑名单或离线策略|功能|P0 / G2|T1 T2 T3|通用|R3|
|[FT-MOVE-05](../cases/06-media-movement.md#ft-move-05)|共享 I/E 网关的库存查询|功能、可靠性|P1 / G2|T1 T4|通用|R3|
|[FT-REP-03](../cases/11-replication.md#ft-rep-03)|历史同名异内容的选择|功能|P1 / G2|T1 T4|通用|R3|
|[FT-ASG-15](../cases/05-pool-media.md#ft-asg-15)|入池时客户端退出|功能、可靠性|P1 / G2|T1 T4|通用|R4|
|[FT-ASG-16](../cases/05-pool-media.md#ft-asg-16)|分池竞争及首次写入|功能、并发|P1 / G2|T1 T4|通用|R4|
|[PERF-X-16](../cases/19-performance.md#perf-x-16)|目录规模下的变更和恢复成本|性能|P1 / G3|T1|通用|R0|
|[FT-LAG-01](../cases/15-fdb-recovery.md#ft-lag-01)|旧备份跨越追加、删除与重新格式化|功能、边界|P0 / G3|T1 T2|通用|R1|
|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02)|恢复隔离下误解除保护|功能、边界|P0 / G3|T1 T2|通用|R1|
|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03)|旧恢复轮次迟到核验|可靠性、恢复|P0 / G3|T1 T2|通用|R1|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|可靠性、异常|P0 / G3|T1 T2 T4|通用|R3|

## T2 · 400 条

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-SEQ-02](../cases/13-scheduling.md#ft-seq-02)|单驱写尾与异卷请求先后顺序|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-03](../cases/13-scheduling.md#ft-seq-03)|单驱等待期间 B 客户端退出|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|A 写入提交与 B 退出跨越卸载决策点|功能、并发、恢复|P0 / G1|T2 T3 T4|仅单驱|R3|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|功能|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-06](../cases/13-scheduling.md#ft-seq-06)|同卷读者全部退出后释放排队位置|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[FT-SEQ-07](../cases/13-scheduling.md#ft-seq-07)|同卷新增等待者不能挤占已排队的另一卷|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[FT-SREP-08](../cases/11-replication.md#ft-srep-08)|单驱 S3 双副本上传暂存不足|功能|P1 / G2|T2 T3|仅单驱|R2|
|[HA-SREP-01](../cases/11-replication.md#ha-srep-01)|单驱首份落带后服务中断，恢复第二份归档|可靠性、故障恢复|P0 / G2|T2 T3|仅单驱|R3|
|[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|第二份副本写入期间驱动执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|仅单驱|R3|
|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|卸载已完成但位置回执丢失|可靠性、恢复|P1 / G2|T2 T3|仅单驱|R3|
|[HA-SEQ-02](../cases/13-scheduling.md#ha-seq-02)|冷读入口进程异常退出后等待租期收尾|可靠性、故障恢复|P0 / G2|T1 T2 T3|仅单驱|R3|
|[END-05](../cases/20-endurance.md#end-05)|频繁断连重连后冷召回等待记录回收|性能、长稳|P1 / G3|T1 T2 T3|仅单驱|R3|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)|纯机械共享槽禁止越权操作|功能、可靠性|P0 / G1|T1 T2|共享槽|R3|
|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03)|布局提交前盘点代次已变|可靠性、恢复|P1 / G2|T1 T2|共享槽|R1|
|[FT-IEFLOW-01](../cases/06-media-movement.md#ft-ieflow-01)|取空复核与授权撤销|功能、可靠性|P1 / G2|T2 T4|共享槽|R3|
|[FT-IE-03](../cases/06-media-movement.md#ft-ie-03)|共享 I/E · 冲突|功能、共享槽|P0 / G2|T1 T2|共享槽|R3|
|[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|共享 I/E · 预约后失权|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|共享 I/E · MOVE 回执未知|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)|共享 I/E · 等槽换主|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|共享 I/E · 服务重启|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10)|Drive 1 写入中断|可靠性、异常|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-IDX-03](../cases/10-ltfs.md#ha-idx-03)|整库多卷同步中取消与失权|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R2|
|[HA-REP-01](../cases/11-replication.md#ha-rep-01)|快成员已持久而慢成员失权|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-02](../cases/11-replication.md#ha-rep-02)|成员回执未知与取消竞争|可靠性、异常、并发|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-04](../cases/11-replication.md#ha-rep-04)|跨节点转发与慢成员恢复|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[FT-HOF-15](../cases/02-library-lifecycle.md#ft-hof-15)|一驱装带一驱空闲时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-16](../cases/02-library-lifecycle.md#ft-hof-16)|双驱均装载时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-17](../cases/02-library-lifecycle.md#ft-hof-17)|仅一驱忙碌时拒绝部分交还|功能、异常|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-06](../cases/02-library-lifecycle.md#ha-hof-06)|重新取得时第二驱动不可达|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)|多驱交还封存后回执迟到|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-LOG-09](../cases/03-logical-library.md#ft-log-09)|共享机械手的两个逻辑库并行读写与故障隔离|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01)|双驱并发召回与机械手串行|功能、并发|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-02](../cases/04-drive-changer.md#ha-drv-02)|空闲驱动执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-03](../cases/04-drive-changer.md#ha-drv-03)|Owner 主机断电|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-06](../cases/04-drive-changer.md#ha-drv-06)|Owner 管理网络隔离|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-07](../cases/04-drive-changer.md#ha-drv-07)|旧 Owner 恢复|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-DRV-02](../cases/04-drive-changer.md#ft-drv-02)|双驱维护时降级运行与恢复并行写入|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[HA-FMT-10](../cases/05-pool-media.md#ha-fmt-10)|格式化切换期间独立驱动连续读|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01)|迁移有效文件后初始化并保留池归属|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-03](../cases/12-capacity-reclaim.md#ft-rec-03)|目的卷容量中途耗尽|功能、边界|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-04](../cases/12-capacity-reclaim.md#ft-rec-04)|目的写失败与摘要错误|功能、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-05](../cases/12-capacity-reclaim.md#ft-rec-05)|回收期间阻止覆盖与删除|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06)|初始化前证明变化|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-07](../cases/12-capacity-reclaim.md#ft-rec-07)|源初始化明确失败|功能、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-08](../cases/12-capacity-reclaim.md#ft-rec-08)|回收解除归属后重新分池|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|功能|P0 / G1|T1 T2 T4|双驱及以上|R4|
|[HA-REC-01](../cases/12-capacity-reclaim.md#ha-rec-01)|目的持久后迁移回执丢失|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-02](../cases/12-capacity-reclaim.md#ha-rec-02)|最终初始化前切换|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-03](../cases/12-capacity-reclaim.md#ha-rec-03)|回收最终 FORMAT 结果未知|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-VIP-12](../cases/14-ha-fencing.md#ha-vip-12)|单 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R0|
|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01)|子上传已提交未收到响应|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02)|两个执行者竞争第三个后继|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[HA-READ-05](../cases/07-archive-read.md#ha-read-05)|Drive 1 读取故障|可靠性、业务恢复|P1 / G2|T2 T3|双驱及以上|R2|
|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|多副本父请求的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|双驱及以上|R2|
|[FT-HOF-20](../cases/02-library-lifecycle.md#ft-hof-20)|交还忙碌返回原任务且优先于装载限制|功能|P0 / G2|T2 T4|双驱及以上|R3|
|[HA-CHG-12](../cases/04-drive-changer.md#ha-chg-12)|双驱均忙时第三卷冷读等待写批结清|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-04](../cases/04-drive-changer.md#ha-drv-04)|单 Drive FC 路径断开|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-05](../cases/04-drive-changer.md#ha-drv-05)|整张 HBA 故障|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-08](../cases/04-drive-changer.md#ha-drv-08)|同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-09](../cases/04-drive-changer.md#ha-drv-09)|不同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[FT-DRV-04](../cases/04-drive-changer.md#ft-drv-04)|装载卷卸载失败时隔离故障驱动|功能|P0 / G2|T2 T3|双驱及以上|R3|
|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|双驱多池排队期间单驱故障降级|可靠性、故障恢复|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[HA-VIP-05](../cases/14-ha-fencing.md#ha-vip-05)|VIP 网卡断开|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R3|
|[FT-TASK-04](../cases/16-task-recovery.md#ft-task-04)|双驱回收在途取消与子任务结清|功能|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[FT-SAFE-03](../cases/05-pool-media.md#ft-safe-03)|回收迁移中分别申请源卷和目的卷出库|功能|P0 / G2|T1 T2 T3|双驱及以上|R4|
|[FT-REC-02](../cases/12-capacity-reclaim.md#ft-rec-02)|回收后自动解除归属|功能|P1 / G2|T2 T4|双驱及以上|R4|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|可靠性、边界|P1 / G2|T1 T2 T4|双驱及以上|R4|
|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|迁移与源卷回收的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|双驱及以上|R4|
|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01)|长链断点时接管保留源卷|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02)|退休源引用前跨域增加引用|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-COM-05](../cases/14-ha-fencing.md#ha-com-05)|双 Drive 同一非 Leader 节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R0|
|[HA-COM-02](../cases/14-ha-fencing.md#ha-com-02)|VIP 与 Leader 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-03](../cases/14-ha-fencing.md#ha-com-03)|Leader 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[FT-EXP-09](../cases/06-media-movement.md#ft-exp-09)|共享 I/E 批次部分完成与原批续排|功能、可靠性|P1 / G1|T2 T4|受控共享槽|R3|
|[HA-IE-10](../cases/06-media-movement.md#ha-ie-10)|共享 I/E 批次提交未知后继续原队列|可靠性|P1 / G1|T1 T2|受控共享槽|R3|
|[HA-DR-07](../cases/15-fdb-recovery.md#ha-dr-07)|共享 I/E 交接中恢复管理域和原认领|可靠性、故障恢复|P0 / G2|T1 T2 T3|受控共享槽|R2|
|[FT-IE-09](../cases/06-media-movement.md#ft-ie-09)|共享 I/E · 取消与过期|功能、共享槽|P0 / G2|T1 T2|受控共享槽|R3|
|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)|共享 I/E · 门周期中断|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|共享 I/E · 在位代次变化|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)|离线卷移至独占 I/E 再归位|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)|在线已分池卷出库保护|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-EXP-01](../cases/06-media-movement.md#ft-exp-01)|未分池卷出库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-05](../cases/06-media-movement.md#ft-exp-05)|写入在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-06](../cases/06-media-movement.md#ft-exp-06)|读取在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-08](../cases/06-media-movement.md#ft-exp-08)|目标槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-EXP-10](../cases/06-media-movement.md#ft-exp-10)|出库后的目录与归属|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-11](../cases/06-media-movement.md#ft-exp-11)|出库期间访问|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-12](../cases/06-media-movement.md#ft-exp-12)|人工取走后盘点|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-01](../cases/06-media-movement.md#ft-inb-01)|新空白卷入库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)|原卷取走后重新放入|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-03](../cases/06-media-movement.md#ft-inb-03)|重新上线与复读|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-04](../cases/06-media-movement.md#ft-inb-04)|外部 LTFS 卷|功能、兼容|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-06](../cases/06-media-movement.md#ft-inb-06)|存储槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-07](../cases/06-media-movement.md#ft-inb-07)|重复条码|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)|同条码异卷|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-10](../cases/06-media-movement.md#ft-inb-10)|原 home 已占用|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-14](../cases/06-media-movement.md#ft-inb-14)|回库后追加|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-01](../cases/06-media-movement.md#ha-exp-01)|独占 I/E 出库 · 受理后尚未执行|可靠性、业务恢复|P0 / G1|T2|独占槽|R3|
|[HA-EXP-02](../cases/06-media-movement.md#ha-exp-02)|独占 I/E 出库 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-03](../cases/06-media-movement.md#ha-exp-03)|独占 I/E 出库 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-04](../cases/06-media-movement.md#ha-exp-04)|独占 I/E 出库 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-05](../cases/06-media-movement.md#ha-exp-05)|独占 I/E 出库 · 业务已发布但客户端未收到结果|可靠性、业务恢复|P0 / G1|T2|独占槽|R3|
|[HA-EXP-06](../cases/06-media-movement.md#ha-exp-06)|独占 I/E 出库 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-07](../cases/06-media-movement.md#ha-exp-07)|出库已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-01](../cases/06-media-movement.md#ha-inb-01)|独占 I/E 原卷入库 · 受理后尚未执行|可靠性、业务恢复|P0 / G1|T2|独占槽|R3|
|[HA-INB-02](../cases/06-media-movement.md#ha-inb-02)|独占 I/E 原卷入库 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-03](../cases/06-media-movement.md#ha-inb-03)|独占 I/E 原卷入库 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-04](../cases/06-media-movement.md#ha-inb-04)|独占 I/E 原卷入库 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-05](../cases/06-media-movement.md#ha-inb-05)|独占 I/E 原卷入库 · 业务已发布但客户端未收到结果|可靠性、业务恢复|P0 / G1|T2|独占槽|R3|
|[HA-INB-06](../cases/06-media-movement.md#ha-inb-06)|独占 I/E 原卷入库 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-07](../cases/06-media-movement.md#ha-inb-07)|入库已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-15](../cases/06-media-movement.md#ft-exp-15)|原卷已预约未装载时申请出库|功能|P0 / G1|T1 T2 T3|独占槽|R3|
|[FT-EXP-16](../cases/06-media-movement.md#ft-exp-16)|正文已发布但索引未追平时出库|功能|P0 / G1|T2 T3 T4|独占槽|R3|
|[FT-EXP-07](../cases/06-media-movement.md#ft-exp-07)|批量出库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-EXP-13](../cases/06-media-movement.md#ft-exp-13)|客户端中断|功能、异常|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-05](../cases/06-media-movement.md#ft-inb-05)|多盘入库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-08](../cases/06-media-movement.md#ft-inb-08)|条码不可读|功能、可靠性|P1 / G2|T1 T2|独占槽|R3|
|[FT-INB-12](../cases/06-media-movement.md#ft-inb-12)|接收期间客户端退出|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|出库在途遇到文件访问与执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|独占槽|R3|
|[FT-RETRY-01](../cases/16-task-recovery.md#ft-retry-01)|搬带响应超时后用户在另一节点重复提交原请求|功能|P0 / G2|T1 T2 T3|独占槽|R3|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|可靠性、并发|P0 / G1|T1 T2|跨物理库|R1|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|功能|P0 / G1|T1 T2 T3 T4|跨物理库|R2|
|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01)|同库持锁执行端崩溃时竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02)|旧释放回调与后继占用竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[FT-DUAL-04](../cases/11-replication.md#ft-dual-04)|并发多文件归档不串成员回执|功能|P0 / G2|T2 T3 T4|跨物理库|R2|
|[FT-DUAL-05](../cases/11-replication.md#ft-dual-05)|覆盖写期间的双库版本切换|功能|P0 / G2|T1 T2 T4|跨物理库|R2|
|[HA-START-04](../cases/02-library-lifecycle.md#ha-start-04)|双库启动时仅一库可达|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-START-05](../cases/02-library-lifecycle.md#ha-start-05)|已交还库与正常纳管库同时重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|目标成员已预约、首个正文 WRITE 前失联|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|补提交途中再次失去原故障库|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-CROSS-03](../cases/11-replication.md#ft-cross-03)|双库当前版本均不可用|功能、边界|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-07](../cases/11-replication.md#ft-dual-07)|A 卷容量不足换卷，B 仍有余量|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|双库成员失权与父发布前后切换|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-09](../cases/11-replication.md#ft-dual-09)|单库交还 EE 期间另一库独立业务与父池保护|功能、可靠性|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-10](../cases/11-replication.md#ft-dual-10)|双库归档期间召回另一已发布文件|功能、并发|P1 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|一库自动换卷时另一库成员失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|可靠性、业务恢复|P0 / G0|T2 T3|通用|R2|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|
|[HA-SCAN-01](../cases/02-library-lifecycle.md#ha-scan-01)|不完整盘点与旧库存保护|可靠性、业务恢复|P0 / G1|T2|通用|R0|
|[HA-RAFT-02](../cases/14-ha-fencing.md#ha-raft-02)|Leader 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-03](../cases/14-ha-fencing.md#ha-raft-03)|Leader 主机断电|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-04](../cases/14-ha-fencing.md#ha-raft-04)|Leader 网络隔离|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|可靠性、异常|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-07](../cases/14-ha-fencing.md#ha-raft-07)|多数派恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-08](../cases/14-ha-fencing.md#ha-raft-08)|旧 Leader 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-03](../cases/14-ha-fencing.md#ha-vip-03)|Holder 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-04](../cases/14-ha-fencing.md#ha-vip-04)|旧端失联期间的 VIP 互斥|可靠性、并发|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-07](../cases/14-ha-fencing.md#ha-vip-07)|VIP 进程暂停|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-08](../cases/14-ha-fencing.md#ha-vip-08)|暂停进程恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14)|旧 Holder 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-SEQ-01](../cases/16-task-recovery.md#ha-seq-01)|旧执行者恢复与原响应迟到的顺序|可靠性、时序|P0 / G1|T2|通用|R0|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|可靠性、业务恢复|P0 / G1|T2 T3|通用|R1|
|[FT-CLI-03](../cases/01-cluster.md#ft-cli-03)|CLI 建池、VIP 改名与异节点回查|功能|P1 / G1|T1 T2|通用|R1|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|功能|P1 / G1|T1 T2 T4|通用|R1|
|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02)|受理后划拨者退出|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03)|解绑准入与新预约竞争|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04)|旧修订回调晚于二次分配|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-REN-01](../cases/07-archive-read.md#ha-ren-01)|跨卷子树改名与接管|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[FT-FILE-08](../cases/07-archive-read.md#ft-file-08)|同一读版本内解析目录、历史与布局|功能、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-09](../cases/07-archive-read.md#ft-file-09)|普通批次目录归并的并发上限与失败排空|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-10](../cases/07-archive-read.md#ft-file-10)|同一改名任务的并发清单捕获与旧游标恢复|功能、并发、可靠性|P0 / G1|T1 T2|通用|R1|
|[FT-S3-30](../cases/08-s3.md#ft-s3-30)|同一对象在文件属性物化前后的响应一致性|功能、并发|P0 / G1|T1 T2|通用|R1|
|[HA-UP-02](../cases/08-s3.md#ha-up-02)|声明长度未收齐时保护旧版本|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-UP-03](../cases/08-s3.md#ha-up-03)|失败上传退出与同键重试隔离|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-FUSE-01](../cases/09-fuse.md#ha-fuse-01)|挂载端未决写与改名恢复|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[FT-CACHE-01](../cases/09-fuse.md#ft-cache-01)|缓存目录空间不足|功能、边界|P1 / G1|T2|通用|R1|
|[FT-CACHE-02](../cases/09-fuse.md#ft-cache-02)|缓存落盘 I/O 错误|功能、边界|P1 / G1|T2|通用|R1|
|[FT-CACHE-03](../cases/09-fuse.md#ft-cache-03)|只读挂载与不可写缓存根|功能、边界|P1 / G1|T2|通用|R1|
|[FT-CACHE-04](../cases/09-fuse.md#ft-cache-04)|跨池相同内容并发重挂|功能、边界|P1 / G1|T2 T3|通用|R1|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01)|命令发出后取消与迟到完成|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-EVT-01](../cases/17-observability.md#ha-evt-01)|订阅断流、过滤空批与缺口保护|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-EVENT-01](../cases/17-observability.md#ha-event-01)|注入提交结果未知|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)|部分正文落带后失权|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|可靠性、异常|P0 / G1|T2 T3 T4|通用|R2|
|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04)|持久已证而发布提交结果未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07)|重启时保护延迟正文及索引欠账|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)|读取中 Owner 崩溃|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-02](../cases/07-archive-read.md#ha-read-02)|读取中 FC 断开|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-07](../cases/07-archive-read.md#ha-read-07)|同版本续读|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-09](../cases/07-archive-read.md#ha-read-09)|续读前换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-16](../cases/07-archive-read.md#ha-read-16)|读取中同名对象换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-17](../cases/07-archive-read.md#ha-read-17)|活动队列唤醒丢失|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-READ-18](../cases/07-archive-read.md#ha-read-18)|换主后连续读取锚点失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01)|接收请求时崩溃|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06)|同步索引旧路径的 S4 完成而 FDB 未发布|可靠性、兼容|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|发布后丢失应答的原操作核验|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|客户端确认成功后断电|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)|Owner 网络隔离但 FC 正常|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11)|服务端接管原写入与客户端重提边界|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)|Owner 切换期间 FDB 不可用|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|共享批次回执未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)|写入期间仅 FDB 中断|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17)|覆盖发布前写执行者失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18)|删除提交期间执行者切换|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19)|覆盖后查询首次上传回执|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20)|并发上传期间写执行者切换|可靠性、并发|P0 / G1|T2 T3|通用|R2|
|[FT-FILE-11](../cases/07-archive-read.md#ft-file-11)|单传输批缓冲与设备换代时的模式复核|功能、可靠性、边界|P0 / G1|T0 T2 T4|通用|R2|
|[FT-S3-26](../cases/08-s3.md#ft-s3-26)|路径改名与候选放置竞争|功能、并发|P1 / G1|T1 T2|通用|R2|
|[HA-READ-13](../cases/08-s3.md#ha-read-13)|跨 2 MiB 摘要块的单区间读取|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-14](../cases/08-s3.md#ha-read-14)|执行端切换后按原 ETag 复核 Range 边界|可靠性、边界|P0 / G1|T2 T3 T4|通用|R2|
|[FT-S3-31](../cases/08-s3.md#ft-s3-31)|双后继提前发送前缀与末帧保护|功能、可靠性、并发|P0 / G1|T2|通用|R2|
|[FT-S3-35](../cases/08-s3.md#ft-s3-35)|跨节点并发 PUT 使用相同操作号|功能|P0 / G1|T1 T2 T3|通用|R2|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|功能、异常|P0 / G1|T2 T3 T4|通用|R2|
|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11)|跨池缓存身份与残片隔离|功能|P0 / G1|T2 T3|通用|R2|
|[HA-IDX-01](../cases/10-ltfs.md#ha-idx-01)|DP Full 完成而 IP Full 失败|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[FT-IDX-09](../cases/10-ltfs.md#ft-idx-09)|完整读后首次追加的标签复用边界|功能、可靠性|P0 / G1|T2 T4|通用|R2|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[FT-IO-09](../cases/13-scheduling.md#ft-io-09)|队首准入后的单次收集与 8/16 候选排序|功能、并发、边界|P0 / G1|T2 T4|通用|R2|
|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|相邻后继的数量、布局复用与短记录回退|功能、可靠性、并发|P0 / G1|T2 T4|通用|R2|
|[FT-HOF-01](../cases/02-library-lifecycle.md#ft-hof-01)|空驱整库交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)|装载卷原位交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03)|写入进行中拒绝交还|功能、异常|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-04](../cases/02-library-lifecycle.md#ft-hof-04)|读取进行中拒绝交还|功能、异常|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-05](../cases/02-library-lifecycle.md#ft-hof-05)|交还回执与逐设备预留一致|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-06](../cases/02-library-lifecycle.md#ft-hof-06)|交还后普通设备访问受限|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)|按原交还 UUID 重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-11](../cases/02-library-lifecycle.md#ft-hof-11)|重新取得后原版本实读|功能|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-12](../cases/02-library-lifecycle.md#ft-hof-12)|重新取得后追加并复读新旧数据|功能|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-13](../cases/02-library-lifecycle.md#ft-hof-13)|外部预留阻止重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-14](../cases/02-library-lifecycle.md#ft-hof-14)|外部注销后按原加载恢复|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-01](../cases/02-library-lifecycle.md#ha-hof-01)|交还期间 Leader 切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-02](../cases/02-library-lifecycle.md#ha-hof-02)|部分设备已释放时执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-04](../cases/02-library-lifecycle.md#ha-hof-04)|已交还状态下三节点服务重启|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-05](../cases/02-library-lifecycle.md#ha-hof-05)|重新取得期间执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-07](../cases/02-library-lifecycle.md#ha-hof-07)|交还或加载期间 FDB 暂不可用|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-08](../cases/02-library-lifecycle.md#ha-hof-08)|交还和重新取得期间 VIP 与服务资格|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-ONB-03](../cases/02-library-lifecycle.md#ha-onb-03)|意图已落盘时执行服务中断|可靠性、异常|P0 / G1|T2|通用|R3|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-05](../cases/04-drive-changer.md#ha-chg-05)|装带后 FDB 未提交|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-09](../cases/04-drive-changer.md#ha-chg-09)|Drive 已释放但移动未完成|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)|搬带回执丢失且库存不可读|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[FT-DRV-03](../cases/04-drive-changer.md#ft-drv-03)|全部驱动不可用后恢复服务|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-POOL-14](../cases/05-pool-media.md#ft-pool-14)|池有空间但所有磁带均被禁止写入|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-MOVE-03](../cases/06-media-movement.md#ft-move-03)|已装载卷的出库顺序|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-SEQ-01](../cases/07-archive-read.md#ft-seq-01)|召回先到与介质先到|功能、时序|P0 / G1|T1 T2 T4|通用|R3|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R3|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|可靠性、围栏与接管|P0 / G1|T2 T3 T4|通用|R3|
|[HA-PR-02](../cases/14-ha-fencing.md#ha-pr-02)|旧 Owner 保留 PR|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-18](../cases/14-ha-fencing.md#ha-pr-18)|交还应答丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)|初始化确认门槛|功能|P0 / G1|T1 T2|通用|R4|
|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)|初始化后的卷身份|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-03](../cases/05-pool-media.md#ft-fmt-03)|初始化后的首次读写|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)|已有数据默认保护|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-06](../cases/05-pool-media.md#ft-fmt-06)|写保护介质|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-07](../cases/05-pool-media.md#ft-fmt-07)|已分池介质保护|功能、可靠性|P0 / G1|T1 T2|通用|R4|
|[FT-FMT-08](../cases/05-pool-media.md#ft-fmt-08)|原请求幂等|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-09](../cases/05-pool-media.md#ft-fmt-09)|并发初始化互斥|功能、并发|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-10](../cases/05-pool-media.md#ft-fmt-10)|初始化客户端退出|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-11](../cases/05-pool-media.md#ft-fmt-11)|初始化失败恢复|功能、异常|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-13](../cases/05-pool-media.md#ft-fmt-13)|未知格式与读取错误|功能、异常|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-01](../cases/05-pool-media.md#ha-asg-01)|分配磁带到存储池 · 受理后尚未执行|可靠性、业务恢复|P0 / G1|T2|通用|R4|
|[HA-ASG-02](../cases/05-pool-media.md#ha-asg-02)|分配磁带到存储池 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-03](../cases/05-pool-media.md#ha-asg-03)|分配磁带到存储池 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-04](../cases/05-pool-media.md#ha-asg-04)|分配磁带到存储池 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-05](../cases/05-pool-media.md#ha-asg-05)|分配磁带到存储池 · 业务已发布但客户端未收到结果|可靠性、业务恢复|P0 / G1|T2|通用|R4|
|[HA-ASG-06](../cases/05-pool-media.md#ha-asg-06)|分配磁带到存储池 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)|入池已预约未发令时切换执行权|可靠性、并发|P0 / G1|T1 T2 T4|通用|R4|
|[HA-FMT-01](../cases/05-pool-media.md#ha-fmt-01)|磁带初始化与 FORMAT · 受理后尚未执行|可靠性、业务恢复|P0 / G1|T2|通用|R4|
|[HA-FMT-02](../cases/05-pool-media.md#ha-fmt-02)|磁带初始化与 FORMAT · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R4|
|[HA-FMT-03](../cases/05-pool-media.md#ha-fmt-03)|磁带初始化与 FORMAT · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T3 T4|通用|R4|
|[HA-FMT-04](../cases/05-pool-media.md#ha-fmt-04)|磁带初始化与 FORMAT · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-05](../cases/05-pool-media.md#ha-fmt-05)|磁带初始化与 FORMAT · 业务已发布但客户端未收到结果|可靠性、业务恢复|P0 / G1|T2|通用|R4|
|[HA-FMT-06](../cases/05-pool-media.md#ha-fmt-06)|磁带初始化与 FORMAT · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-07](../cases/05-pool-media.md#ha-fmt-07)|FORMAT 发出后执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-08](../cases/05-pool-media.md#ha-fmt-08)|暂停跨任期与迟到返回|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-09](../cases/05-pool-media.md#ha-fmt-09)|控制网络隔离但 FC 可达|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)|初始化已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|通用|R4|
|[HA-RAFT-05](../cases/14-ha-fencing.md#ha-raft-05)|单 Follower 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-14](../cases/14-ha-fencing.md#ha-raft-14)|区分再均衡与误迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-02](../cases/14-ha-fencing.md#ha-vip-02)|VIP 正常迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-06](../cases/14-ha-fencing.md#ha-vip-06)|VIP 网卡恢复|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-11](../cases/14-ha-fencing.md#ha-vip-11)|ARP 缓存未刷新|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-13](../cases/14-ha-fencing.md#ha-vip-13)|全部 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-SLO-01](../cases/14-ha-fencing.md#ha-slo-01)|按故障域度量业务恢复|可靠性、围栏与接管|P1 / G2|T2|通用|R0|
|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)|资源修订竞争与应答丢失|可靠性、异常、并发|P1 / G2|T2|通用|R1|
|[FT-HEALTH-01](../cases/05-pool-media.md#ft-health-01)|客户看到的介质健康状态与实际读写限制一致|功能|P1 / G2|T2 T3|通用|R1|
|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|子树改名的分阶段恢复|可靠性、时序|P0 / G2|T2|通用|R1|
|[HA-S3-01](../cases/08-s3.md#ha-s3-01)|入口切换后的节点额度与在途请求|可靠性、业务恢复|P1 / G2|T2|通用|R1|
|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02)|退役空池与首次写竞争|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03)|同名新池不继承退役桶|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01)|旧挂载恢复晚于新版本提交|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02)|rename 受理后挂载端退出|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03)|rename 成功未送达后重挂|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04)|多写句柄之一延迟关闭|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-RAFT-13](../cases/14-ha-fencing.md#ha-raft-13)|连续 Leader 切换|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R1|
|[FT-BACK-02](../cases/15-fdb-recovery.md#ft-back-02)|增量备份缺段或顺序错误|功能、边界|P1 / G2|T1 T2|通用|R1|
|[FT-BACK-03](../cases/15-fdb-recovery.md#ft-back-03)|恢复目标含异域哨兵|功能、边界|P1 / G2|T1 T2|通用|R1|
|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01)|GET 首次目录点查超时|功能、边界|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02)|读许可续验时服务失联|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03)|归档意图已落盘后准入超时|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04)|持久后发布事务持续冲突|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05)|发布事务结果未知并跨节点查询|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06)|FDB 恢复后并发唤醒多任务|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[FT-RETRY-02](../cases/16-task-recovery.md#ft-retry-02)|分配结果未明时复用原操作号改变参数|功能|P0 / G2|T1 T2|通用|R1|
|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01)|消费者积压后断流|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03)|重连后旧批迟到 ACK|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[PERF-X-19](../cases/19-performance.md#perf-x-19)|节点并发额度阶梯加压与卸压|性能、边界、并发|P1 / G2|T2|通用|R1|
|[HA-ONB-07](../cases/02-library-lifecycle.md#ha-onb-07)|并行发现的补证、歧义和许可释放|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-HEALTH-02](../cases/05-pool-media.md#ft-health-02)|永久介质故障跨重启和重新分配持续保护|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-SAFE-04](../cases/05-pool-media.md#ft-safe-04)|库存过期或驱动器内实物被替换时禁止写错卷|功能|P0 / G2|T2 T3|通用|R2|
|[HA-CHG-21](../cases/06-media-movement.md#ha-chg-21)|无关 NVMe 事件与未知设备变化的执行权边界|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|归档受理的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[HA-READ-03](../cases/07-archive-read.md#ha-read-03)|已装载磁带 Owner 切换|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-15](../cases/07-archive-read.md#ha-read-15)|下载客户端主动断开|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|原版本冷读的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[FT-RANGE-03](../cases/07-archive-read.md#ft-range-03)|接收额度、同段竞争和最早缺口推进|功能|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|段断流前后不同的重传资格|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)|冷接管只续写已证前缀之后的区间|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|缺冷续传证据时保持冻结|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|会话取消、到期与最终提交竞争|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)|分页成员写组的封存与原组回执|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|未封存原组只读复核与独立任务推进|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-VIS-01](../cases/07-archive-read.md#ft-vis-01)|新文件已落带但尚未发布时，其他客户端能看到什么|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-VIS-02](../cases/07-archive-read.md#ft-vis-02)|并发区间上传已有可证前缀，普通读者仍不可读取|功能|P0 / G2|T2 T3|通用|R2|
|[HA-HTTP-01](../cases/08-s3.md#ha-http-01)|条件 PUT 受理后入口退出|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-02](../cases/08-s3.md#ha-http-02)|PUT 正文已执行未确认|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-HTTP-03](../cases/08-s3.md#ha-http-03)|发布前条件覆盖与改名竞争|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-05](../cases/08-s3.md#ha-http-05)|删除结果未知后同名重建|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-06](../cases/08-s3.md#ha-http-06)|RenameObject 成功响应丢失|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-STREAM-01](../cases/08-s3.md#ha-stream-01)|末帧交付前客户端断开|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02)|末块已读但结果丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[FT-S3-34](../cases/08-s3.md#ft-s3-34)|普通 PUT 排队与带操作号请求限流分流|功能|P0 / G2|T2 T3|通用|R2|
|[FT-MOUNT-01](../cases/09-fuse.md#ft-mount-01)|write 后未触发 flush 即崩溃|功能、边界|P0 / G2|T2|通用|R2|
|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02)|flush 受理时断网|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|fsync 等待时执行端失权|可靠性、恢复|P0 / G2|T2 T3 T4|通用|R2|
|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|设备已写但同步证明未返回|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)|fsync 成功回执丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|显式磁带同步的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R2|
|[HA-READ-08](../cases/11-replication.md#ha-read-08)|同一物理库内的双副本读回|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-QUEUE-01](../cases/13-scheduling.md#ha-queue-01)|预约后超时与队列唤醒竞争|可靠性、恢复|P1 / G2|T2|通用|R2|
|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03)|队列准入提交后通知丢失|可靠性、恢复|P1 / G2|T1 T2|通用|R2|
|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04)|重启后迟到唤醒与新一轮释放|可靠性、恢复|P1 / G2|T2 T3|通用|R2|
|[HA-DR-04](../cases/15-fdb-recovery.md#ha-dr-04)|正文已发布但索引未追平时恢复目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-05](../cases/15-fdb-recovery.md#ha-dr-05)|仅一份已持久时恢复双副本目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-06](../cases/15-fdb-recovery.md#ha-dr-06)|整库交还中途恢复旧目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[FT-OBS-01](../cases/17-observability.md#ft-obs-01)|同一上传失败时区分无空间、介质限制和无写驱|功能|P1 / G2|T2 T3|通用|R2|
|[FT-OBS-02](../cases/17-observability.md#ft-obs-02)|区分文件不存在、卷离线、介质错误和读许可丢失|功能|P1 / G2|T2 T3|通用|R2|
|[FT-OBS-03](../cases/17-observability.md#ft-obs-03)|双副本归档长时间等待时从父任务定位受阻成员|功能|P1 / G2|T1 T2 T3|通用|R2|
|[FT-HOF-08](../cases/02-library-lifecycle.md#ft-hof-08)|相同交还操作幂等重放|功能、可靠性|P1 / G2|T1 T2|通用|R3|
|[FT-HOF-09](../cases/02-library-lifecycle.md#ft-hof-09)|拒绝无效交还引用|功能、异常|P1 / G2|T1 T2|通用|R3|
|[FT-HOF-18](../cases/02-library-lifecycle.md#ft-hof-18)|连续三轮交还与取得|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[FT-ONB-15](../cases/02-library-lifecycle.md#ft-onb-15)|旧 Active 路由缺少纳管记录时停止接入|功能|P1 / G2|T1 T2|通用|R3|
|[FT-ONB-17](../cases/02-library-lifecycle.md#ft-onb-17)|默认阻塞期间只读查询不触发恢复|功能|P1 / G2|T1 T2|通用|R3|
|[FT-ONB-18](../cases/02-library-lifecycle.md#ft-onb-18)|默认阻塞期间拒绝改变原纳管选项|功能、异常|P1 / G2|T1 T2|通用|R3|
|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|整库交还的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[HA-HOF-11](../cases/02-library-lifecycle.md#ha-hof-11)|已封存交还轮接任只读核实原证明|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-START-02](../cases/02-library-lifecycle.md#ha-start-02)|应用启动后 FC 路径延迟恢复|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-START-03](../cases/02-library-lifecycle.md#ha-start-03)|应用先于 FDB 启动|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[HA-CHG-01](../cases/04-drive-changer.md#ha-chg-01)|空闲 Changer Owner 故障|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-07](../cases/04-drive-changer.md#ha-chg-07)|Changer 故障期间新召回|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-DRV-10](../cases/04-drive-changer.md#ha-drv-10)|无可用候选节点|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|装载与归槽的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[FT-CHG-02](../cases/04-drive-changer.md#ft-chg-02)|无合法归槽位置时保护已装载卷|功能|P0 / G2|T1 T2 T3|通用|R3|
|[HA-CHG-14](../cases/04-drive-changer.md#ha-chg-14)|机械手不可用期间已装载卷与新召回隔离|可靠性、故障恢复|P1 / G2|T2 T3 T4|通用|R3|
|[FT-SAFE-02](../cases/05-pool-media.md#ft-safe-02)|磁带预约后改黑名单或离线策略|功能|P0 / G2|T1 T2 T3|通用|R3|
|[FT-MOVE-04](../cases/06-media-movement.md#ft-move-04)|按原请求重试已完成的搬带，验证不重复移动|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)|搬带中 88h 主机超时的原节点复核|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|无显式操作号的 S3 PUT 结果未知后的原操作核实与条件重提交|可靠性、时序|P0 / G2|T2 T3 T4|通用|R3|
|[HA-S3-03](../cases/08-s3.md#ha-s3-03)|带操作号 PUT 的未决及响应丢失恢复|可靠性|P0 / G2|T2 T3 T4|通用|R3|
|[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|多批归档后索引追平期间连续重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|自动换卷预约后执行者失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|写满后备用卷装载失败|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[FT-FMT-12](../cases/05-pool-media.md#ft-fmt-12)|显式重新格式化|功能、可靠性|P1 / G2|T2 T4|通用|R4|
|[FT-FMT-14](../cases/05-pool-media.md#ft-fmt-14)|追加模式格式化许可|功能、可靠性|P1 / G2|T2 T4|通用|R4|
|[HA-COM-01](../cases/14-ha-fencing.md#ha-com-01)|所有角色集中节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-12](../cases/14-ha-fencing.md#ha-com-12)|仅剩一个节点可访问全部设备|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-13](../cases/14-ha-fencing.md#ha-com-13)|少数派持有 VIP、Drive、Changer|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-14](../cases/14-ha-fencing.md#ha-com-14)|多数派无 FC 路径|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-16](../cases/14-ha-fencing.md#ha-com-16)|FDB 不可用且 Owner 故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-18](../cases/14-ha-fencing.md#ha-com-18)|连续两次节点故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-21](../cases/14-ha-fencing.md#ha-com-21)|切换后的连续业务验证|可靠性、围栏与接管|P1 / G3|T2 T3|通用|R1|
|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01)|隔离恢复 FDB 备份|可靠性、业务恢复|P0 / G3|T2|通用|R1|
|[HA-DR-03](../cases/15-fdb-recovery.md#ha-dr-03)|从在线备份到隔离空库恢复|可靠性、业务恢复|P0 / G3|T2 T3|通用|R1|
|[FT-LAG-01](../cases/15-fdb-recovery.md#ft-lag-01)|旧备份跨越追加、删除与重新格式化|功能、边界|P0 / G3|T1 T2|通用|R1|
|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02)|恢复隔离下误解除保护|功能、边界|P0 / G3|T1 T2|通用|R1|
|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03)|旧恢复轮次迟到核验|可靠性、恢复|P0 / G3|T1 T2|通用|R1|
|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01)|第二次接管期间第一任恢复|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04)|原发布暂停后目标空间告急|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05)|重连重试与旧结果乱序|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[END-01](../cases/20-endurance.md#end-01)|慢客户端与中断后的资源回落|长稳、性能|P1 / G3|T2|通用|R2|
|[END-03](../cases/20-endurance.md#end-03)|切换恢复后的孤儿任务与迟到响应|长稳、性能、可靠性|P1 / G3|T2|通用|R2|
|[HA-COM-04](../cases/14-ha-fencing.md#ha-com-04)|VIP 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R3|
|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02)|设备完成未确认再失去 FDB|可靠性、恢复|P0 / G3|T2 T3|通用|R3|
|[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|VIP 已切换而 PR 尚未取得|可靠性、恢复|P0 / G3|T2 T3 T4|通用|R3|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|可靠性、异常|P0 / G3|T1 T2 T4|通用|R3|

## T3 · 306 条

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-IO-04](../cases/13-scheduling.md#ft-io-04)|单驱写入结束后空闲驻留与同卷连续追加|功能|P1 / G0|T3 T4|仅单驱|R3|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SREP-02](../cases/11-replication.md#ft-srep-02)|单驱连续归档多文件，逐成员核对历史|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-03](../cases/11-replication.md#ft-srep-03)|单驱双副本 16 客户端并发上传|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-04](../cases/11-replication.md#ft-srep-04)|两盘成员均写满，另一成员有余量|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-05](../cases/11-replication.md#ft-srep-05)|单驱双副本条件覆盖期间读取|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SREP-06](../cases/11-replication.md#ft-srep-06)|单驱一个成员离线期间读旧写新|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-07](../cases/11-replication.md#ft-srep-07)|单驱双副本归档期间召回历史文件|功能|P1 / G1|T3 T4|仅单驱|R3|
|[FT-IO-01](../cases/13-scheduling.md#ft-io-01)|单驱冷读等待原写批结清后换带|功能|P0 / G1|T3 T4|仅单驱|R3|
|[Q-01](../cases/13-scheduling.md#q-01)|核实装载来源后显式归槽，再召回同一卷|功能|P0 / G1|T3 T4|仅单驱|R3|
|[Q-02](../cases/13-scheduling.md#q-02)|同一卷的并发写入与独立回执|功能、并发|P0 / G1|T3 T4|仅单驱|R3|
|[Q-03](../cases/13-scheduling.md#q-03)|两池两卷同时读与单驱排队|功能、并发|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SEQ-02](../cases/13-scheduling.md#ft-seq-02)|单驱写尾与异卷请求先后顺序|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-03](../cases/13-scheduling.md#ft-seq-03)|单驱等待期间 B 客户端退出|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|A 写入提交与 B 退出跨越卸载决策点|功能、并发、恢复|P0 / G1|T2 T3 T4|仅单驱|R3|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|功能|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-MPOOL-02](../cases/13-scheduling.md#ft-mpool-02)|单驱三池持续写入|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-MPOOL-04](../cases/13-scheduling.md#ft-mpool-04)|大文件连续归档期间小文件等待|功能|P1 / G1|T3 T4|仅单驱|R3|
|[FT-SEQ-06](../cases/13-scheduling.md#ft-seq-06)|同卷读者全部退出后释放排队位置|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[FT-SEQ-07](../cases/13-scheduling.md#ft-seq-07)|同卷新增等待者不能挤占已排队的另一卷|功能|P0 / G1|T1 T2 T3|仅单驱|R3|
|[FT-SREP-08](../cases/11-replication.md#ft-srep-08)|单驱 S3 双副本上传暂存不足|功能|P1 / G2|T2 T3|仅单驱|R2|
|[FT-SREP-01](../cases/11-replication.md#ft-srep-01)|单驱双副本一侧换卷、另一侧耗尽后扩容|功能|P0 / G2|T3 T4|仅单驱|R3|
|[HA-SREP-01](../cases/11-replication.md#ha-srep-01)|单驱首份落带后服务中断，恢复第二份归档|可靠性、故障恢复|P0 / G2|T2 T3|仅单驱|R3|
|[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|第二份副本写入期间驱动执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|仅单驱|R3|
|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|卸载已完成但位置回执丢失|可靠性、恢复|P1 / G2|T2 T3|仅单驱|R3|
|[HA-SEQ-02](../cases/13-scheduling.md#ha-seq-02)|冷读入口进程异常退出后等待租期收尾|可靠性、故障恢复|P0 / G2|T1 T2 T3|仅单驱|R3|
|[FT-REC-10](../cases/12-capacity-reclaim.md#ft-rec-10)|单驱池删除文件后申请回收的资源提示与保护|功能|P0 / G2|T1 T3|仅单驱|R4|
|[END-05](../cases/20-endurance.md#end-05)|频繁断连重连后冷召回等待记录回收|性能、长稳|P1 / G3|T1 T2 T3|仅单驱|R3|
|[END-06](../cases/20-endurance.md#end-06)|单驱双副本持续轮换归档|性能、长稳|P1 / G3|T3 T4|仅单驱|R3|
|[FT-IE-02](../cases/06-media-movement.md#ft-ie-02)|共享 I/E · 预约|功能、共享槽|P0 / G2|T3 T4|共享槽|R3|
|[FT-IE-04](../cases/06-media-movement.md#ft-ie-04)|共享 I/E · 暂存与归槽|功能、共享槽|P0 / G2|T3 T4|共享槽|R3|
|[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10)|Drive 1 写入中断|可靠性、异常|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-01](../cases/11-replication.md#ha-rep-01)|快成员已持久而慢成员失权|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-02](../cases/11-replication.md#ha-rep-02)|成员回执未知与取消竞争|可靠性、异常、并发|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-04](../cases/11-replication.md#ha-rep-04)|跨节点转发与慢成员恢复|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-03](../cases/13-scheduling.md#ft-io-03)|同池双驱并行读|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-05](../cases/13-scheduling.md#ft-io-05)|暂停驱动与矛盾位置|功能|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-LOG-09](../cases/03-logical-library.md#ft-log-09)|共享机械手的两个逻辑库并行读写与故障隔离|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[FT-DRV-02](../cases/04-drive-changer.md#ft-drv-02)|双驱维护时降级运行与恢复并行写入|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[FT-CHG-03](../cases/04-drive-changer.md#ft-chg-03)|两个驱动竞争召回同一盘磁带|功能|P0 / G1|T1 T3 T4|双驱及以上|R3|
|[FT-EXP-19](../cases/06-media-movement.md#ft-exp-19)|双驱同时写入期间出库第三盘卷|功能|P1 / G1|T3 T4|双驱及以上|R3|
|[FT-MPOOL-03](../cases/13-scheduling.md#ft-mpool-03)|双驱五池持续并发归档|功能|P0 / G1|T3 T4|双驱及以上|R3|
|[FT-MPOOL-05](../cases/13-scheduling.md#ft-mpool-05)|不同池同时冷读、写入和排队|功能|P0 / G1|T3 T4|双驱及以上|R3|
|[FT-STAT-04](../cases/05-pool-media.md#ft-stat-04)|介质回收后重算源卷与目的卷容量|功能|P1 / G1|T1 T3 T4|双驱及以上|R4|
|[HA-VIP-12](../cases/14-ha-fencing.md#ha-vip-12)|单 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R0|
|[HA-READ-05](../cases/07-archive-read.md#ha-read-05)|Drive 1 读取故障|可靠性、业务恢复|P1 / G2|T2 T3|双驱及以上|R2|
|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|多副本父请求的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|双驱及以上|R2|
|[FT-IO-07](../cases/13-scheduling.md#ft-io-07)|双驱混合读写与角色对换|功能|P1 / G2|T1 T3 T4|双驱及以上|R2|
|[PERF-X-10](../cases/19-performance.md#perf-x-10)|两驱独立并行|性能、并发|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-11](../cases/19-performance.md#perf-x-11)|多副本慢成员代价|性能|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-14](../cases/19-performance.md#perf-x-14)|多副本独立成员效率|性能|P1 / G2|T3 T4|双驱及以上|R2|
|[FT-DRV-04](../cases/04-drive-changer.md#ft-drv-04)|装载卷卸载失败时隔离故障驱动|功能|P0 / G2|T2 T3|双驱及以上|R3|
|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|双驱多池排队期间单驱故障降级|可靠性、故障恢复|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[HA-VIP-05](../cases/14-ha-fencing.md#ha-vip-05)|VIP 网卡断开|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R3|
|[FT-TASK-04](../cases/16-task-recovery.md#ft-task-04)|双驱回收在途取消与子任务结清|功能|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[FT-SAFE-03](../cases/05-pool-media.md#ft-safe-03)|回收迁移中分别申请源卷和目的卷出库|功能|P0 / G2|T1 T2 T3|双驱及以上|R4|
|[HA-COM-05](../cases/14-ha-fencing.md#ha-com-05)|双 Drive 同一非 Leader 节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R0|
|[HA-COM-02](../cases/14-ha-fencing.md#ha-com-02)|VIP 与 Leader 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-03](../cases/14-ha-fencing.md#ha-com-03)|Leader 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-DR-07](../cases/15-fdb-recovery.md#ha-dr-07)|共享 I/E 交接中恢复管理域和原认领|可靠性、故障恢复|P0 / G2|T1 T2 T3|受控共享槽|R2|
|[FT-IE-05](../cases/06-media-movement.md#ft-ie-05)|共享 I/E · 受控取走|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-06](../cases/06-media-movement.md#ft-ie-06)|共享 I/E · 受控放入|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-07](../cases/06-media-movement.md#ft-ie-07)|共享 I/E · 等待|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-08](../cases/06-media-movement.md#ft-ie-08)|共享 I/E · 恢复|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-STAT-03](../cases/05-pool-media.md#ft-stat-03)|离库与回库时区分归属容量和可写容量|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-INB-13](../cases/06-media-movement.md#ft-inb-13)|入库后的资源隔离|功能、可靠性|P0 / G1|T1 T3|独占槽|R3|
|[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)|归档或读取期间出库另一盘空闲磁带|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-STATE-02](../cases/06-media-movement.md#ft-state-02)|等待出库、到达 I/E 与人工取走的状态|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-STATE-03](../cases/06-media-movement.md#ft-state-03)|重新放入、识别、归槽和上线状态|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-EXP-15](../cases/06-media-movement.md#ft-exp-15)|原卷已预约未装载时申请出库|功能|P0 / G1|T1 T2 T3|独占槽|R3|
|[FT-EXP-16](../cases/06-media-movement.md#ft-exp-16)|正文已发布但索引未追平时出库|功能|P0 / G1|T2 T3 T4|独占槽|R3|
|[FT-EXP-17](../cases/06-media-movement.md#ft-exp-17)|双副本成员卷出库期间保护读写|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-EXP-18](../cases/06-media-movement.md#ft-exp-18)|混合空闲、业务中和受限卷批量出库|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-INB-15](../cases/06-media-movement.md#ft-inb-15)|原卷离库时同路径换版，回库不得复活旧版|功能|P0 / G2|T1 T3 T4|独占槽|R3|
|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|出库在途遇到文件访问与执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|独占槽|R3|
|[FT-RETRY-01](../cases/16-task-recovery.md#ft-retry-01)|搬带响应超时后用户在另一节点重复提交原请求|功能|P0 / G2|T1 T2 T3|独占槽|R3|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|功能|P0 / G1|T1 T2 T3 T4|跨物理库|R2|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|可靠性、业务恢复|P0 / G1|T3 T4|跨物理库|R3|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|功能|P0 / G1|T1 T3 T4|跨物理库|R3|
|[FT-DUAL-03](../cases/11-replication.md#ft-dual-03)|多文件连续追加保持两侧历史可读|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[FT-DUAL-04](../cases/11-replication.md#ft-dual-04)|并发多文件归档不串成员回执|功能|P0 / G2|T2 T3 T4|跨物理库|R2|
|[FT-DUAL-06](../cases/11-replication.md#ft-dual-06)|双库改名与删除的目录及引用保护|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[HA-START-04](../cases/02-library-lifecycle.md#ha-start-04)|双库启动时仅一库可达|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-START-05](../cases/02-library-lifecycle.md#ha-start-05)|已交还库与正常纳管库同时重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|目标成员已预约、首个正文 WRITE 前失联|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|补提交途中再次失去原故障库|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-CROSS-03](../cases/11-replication.md#ft-cross-03)|双库当前版本均不可用|功能、边界|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|双库成员失权与父发布前后切换|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-09](../cases/11-replication.md#ft-dual-09)|单库交还 EE 期间另一库独立业务与父池保护|功能、可靠性|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-10](../cases/11-replication.md#ft-dual-10)|双库归档期间召回另一已发布文件|功能、并发|P1 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|一库自动换卷时另一库成员失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[PERF-CROSS-01](../cases/19-performance.md#perf-cross-01)|跨库双副本写吞吐与并行效率|性能|P1 / G3|T3 T4|跨物理库|R2|
|[PERF-CROSS-02](../cases/19-performance.md#perf-cross-02)|跨库快慢成员互换与父发布等待|性能|P1 / G3|T3 T4|跨物理库|R3|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|可靠性、业务恢复|P0 / G0|T2 T3|通用|R2|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[FT-S3-25](../cases/08-s3.md#ft-s3-25)|摘要分页边界与错误页|功能、异常、边界|P0 / G0|T1 T3|通用|R2|
|[HA-RAFT-02](../cases/14-ha-fencing.md#ha-raft-02)|Leader 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-03](../cases/14-ha-fencing.md#ha-raft-03)|Leader 主机断电|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-04](../cases/14-ha-fencing.md#ha-raft-04)|Leader 网络隔离|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|可靠性、异常|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-07](../cases/14-ha-fencing.md#ha-raft-07)|多数派恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-08](../cases/14-ha-fencing.md#ha-raft-08)|旧 Leader 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-03](../cases/14-ha-fencing.md#ha-vip-03)|Holder 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-04](../cases/14-ha-fencing.md#ha-vip-04)|旧端失联期间的 VIP 互斥|可靠性、并发|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-07](../cases/14-ha-fencing.md#ha-vip-07)|VIP 进程暂停|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-08](../cases/14-ha-fencing.md#ha-vip-08)|暂停进程恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14)|旧 Holder 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[FT-META-02](../cases/19-performance.md#ft-meta-02)|同一文件跨入口查元数据不召回磁带|功能|P1 / G1|T1 T3 T4|通用|R0|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|可靠性、业务恢复|P0 / G1|T2 T3|通用|R1|
|[FT-CACHE-04](../cases/09-fuse.md#ft-cache-04)|跨池相同内容并发重挂|功能、边界|P1 / G1|T2 T3|通用|R1|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-TAPE-10](../cases/05-pool-media.md#ft-tape-10)|异常卷上线与黑名单选带|功能、异常|P1 / G1|T1 T3 T4|通用|R2|
|[FT-FILE-03](../cases/07-archive-read.md#ft-file-03)|覆盖后查询原始回执|功能|P0 / G1|T1 T3|通用|R2|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06)|原生改名与版本约束|功能|P1 / G1|T1 T3|通用|R2|
|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)|部分正文落带后失权|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|可靠性、异常|P0 / G1|T2 T3 T4|通用|R2|
|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04)|持久已证而发布提交结果未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07)|重启时保护延迟正文及索引欠账|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)|读取中 Owner 崩溃|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-02](../cases/07-archive-read.md#ha-read-02)|读取中 FC 断开|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-07](../cases/07-archive-read.md#ha-read-07)|同版本续读|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-09](../cases/07-archive-read.md#ha-read-09)|续读前换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-16](../cases/07-archive-read.md#ha-read-16)|读取中同名对象换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-17](../cases/07-archive-read.md#ha-read-17)|活动队列唤醒丢失|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-READ-18](../cases/07-archive-read.md#ha-read-18)|换主后连续读取锚点失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01)|接收请求时崩溃|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06)|同步索引旧路径的 S4 完成而 FDB 未发布|可靠性、兼容|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|发布后丢失应答的原操作核验|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|客户端确认成功后断电|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)|Owner 网络隔离但 FC 正常|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11)|服务端接管原写入与客户端重提边界|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)|Owner 切换期间 FDB 不可用|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|共享批次回执未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)|写入期间仅 FDB 中断|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17)|覆盖发布前写执行者失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18)|删除提交期间执行者切换|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19)|覆盖后查询首次上传回执|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20)|并发上传期间写执行者切换|可靠性、并发|P0 / G1|T2 T3|通用|R2|
|[FT-ID-01](../cases/07-archive-read.md#ft-id-01)|两池同路径同内容，单侧修改不串池|功能|P0 / G1|T1 T3|通用|R2|
|[FT-ID-02](../cases/07-archive-read.md#ft-id-02)|同名文件删除后用相同字节重建|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-08](../cases/08-s3.md#ft-s3-08)|覆盖与过期 ETag 写保护|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|功能、边界|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-11](../cases/08-s3.md#ft-s3-11)|单次 Range GET 的 256 MiB 边界|功能、边界|P0 / G1|T1 T3|通用|R2|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|功能、异常|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-16](../cases/08-s3.md#ft-s3-16)|非法键与文件目录冲突|功能、异常|P0 / G1|T1 T3|通用|R2|
|[FT-S3-17](../cases/08-s3.md#ft-s3-17)|同桶改名及 token 约束|功能|P1 / G1|T1 T3|通用|R2|
|[FT-S3-18](../cases/08-s3.md#ft-s3-18)|条件删除及重复删除|功能、可靠性|P1 / G1|T1 T3|通用|R2|
|[FT-S3-20](../cases/08-s3.md#ft-s3-20)|默认额度和占满保护|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-22](../cases/08-s3.md#ft-s3-22)|热调低与调高|功能|P1 / G1|T1 T3|通用|R2|
|[FT-S3-24](../cases/08-s3.md#ft-s3-24)|分节点及转发额度隔离|功能|P0 / G1|T1 T3|通用|R2|
|[FT-S3-28](../cases/08-s3.md#ft-s3-28)|上传校验头与未支持操作拒绝|功能、异常|P0 / G1|T1 T3|通用|R2|
|[HA-READ-13](../cases/08-s3.md#ha-read-13)|跨 2 MiB 摘要块的单区间读取|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-14](../cases/08-s3.md#ha-read-14)|执行端切换后按原 ETag 复核 Range 边界|可靠性、边界|P0 / G1|T2 T3 T4|通用|R2|
|[FT-S3-35](../cases/08-s3.md#ft-s3-35)|跨节点并发 PUT 使用相同操作号|功能|P0 / G1|T1 T2 T3|通用|R2|
|[FT-FUSE-04](../cases/09-fuse.md#ft-fuse-04)|打开句柄跨改名|功能|P1 / G1|T1 T3|通用|R2|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|功能、异常|P0 / G1|T2 T3 T4|通用|R2|
|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11)|跨池缓存身份与残片隔离|功能|P0 / G1|T2 T3|通用|R2|
|[FT-REP-01](../cases/11-replication.md#ft-rep-01)|从已有卷创建多副本池|功能|P0 / G1|T3|通用|R2|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[FT-HOF-07](../cases/02-library-lifecycle.md#ft-hof-07)|交还后保留目录及历史|功能、可靠性|P0 / G1|T1 T3|通用|R3|
|[FT-ONB-04](../cases/02-library-lifecycle.md#ft-onb-04)|重复纳管保持目录身份，变更选项被拒绝|功能、异常|P0 / G1|T1 T3|通用|R3|
|[FT-ONB-06](../cases/02-library-lifecycle.md#ft-onb-06)|未纳管候选不能直接使用|功能|P0 / G1|T1 T3|通用|R3|
|[FT-DRV-03](../cases/04-drive-changer.md#ft-drv-03)|全部驱动不可用后恢复服务|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-11](../cases/05-pool-media.md#ft-pool-11)|空池首次写入与加入第一盘卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-12](../cases/05-pool-media.md#ft-pool-12)|归档进行中扩容，后续文件使用新卷|功能|P0 / G1|T3 T4|通用|R3|
|[FT-POOL-13](../cases/05-pool-media.md#ft-pool-13)|池内所有磁带离线再恢复原卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-14](../cases/05-pool-media.md#ft-pool-14)|池有空间但所有磁带均被禁止写入|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-POOL-15](../cases/05-pool-media.md#ft-pool-15)|存储池无合法写驱时的提示与恢复|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-16](../cases/05-pool-media.md#ft-pool-16)|本池余量不足时禁止借用其他池磁带|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-17](../cases/05-pool-media.md#ft-pool-17)|最后一盘空卷解绑再分配|功能|P1 / G1|T1 T3|通用|R3|
|[FT-STAT-02](../cases/05-pool-media.md#ft-stat-02)|普通池和双副本池容量的统计口径|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-SAFE-01](../cases/05-pool-media.md#ft-safe-01)|读取在途时申请解绑，读完后仍有有效引用|功能|P0 / G1|T1 T3 T4|通用|R3|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R3|
|[FT-FUSE-12](../cases/09-fuse.md#ft-fuse-12)|挂载端复制文件遇到池空间耗尽|功能|P0 / G1|T3 T4|通用|R3|
|[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04)|普通池连续写入自动换卷与边界文件读回|功能|P0 / G1|T3 T4|通用|R3|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-04](../cases/12-capacity-reclaim.md#ft-cap-04)|连续两次自动换带后跨三卷读回|功能|P0 / G1|T3 T4|通用|R3|
|[FT-CAP-05](../cases/12-capacity-reclaim.md#ft-cap-05)|池合计足够但任一单卷均放不下一个文件|功能|P0 / G1|T1 T3|通用|R3|
|[FT-CAP-06](../cases/12-capacity-reclaim.md#ft-cap-06)|并发追加同时触发换卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-07](../cases/12-capacity-reclaim.md#ft-cap-07)|文件数到上限但物理容量仍充足时改选卷|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-IO-06](../cases/13-scheduling.md#ft-io-06)|连续整读的 VCR 锚点边界|功能、边界|P0 / G1|T1 T3 T4|通用|R3|
|[FT-IO-08](../cases/13-scheduling.md#ft-io-08)|排队 GET 与到期释放竞争|功能、并发|P0 / G1|T1 T3 T4|通用|R3|
|[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01)|写入池数超过可写驱动数时的排队与推进|功能|P0 / G1|T3 T4|通用|R3|
|[FT-MPOOL-06](../cases/13-scheduling.md#ft-mpool-06)|单池耗尽或介质异常时其他池继续归档|功能|P0 / G1|T3 T4|通用|R3|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|可靠性、围栏与接管|P0 / G1|T2 T3 T4|通用|R3|
|[HA-FMT-02](../cases/05-pool-media.md#ha-fmt-02)|磁带初始化与 FORMAT · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R4|
|[HA-FMT-03](../cases/05-pool-media.md#ha-fmt-03)|磁带初始化与 FORMAT · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T3 T4|通用|R4|
|[FT-STATE-01](../cases/05-pool-media.md#ft-state-01)|从未分配到归槽的介质状态跟踪|功能|P1 / G1|T3 T4|通用|R4|
|[HA-RAFT-05](../cases/14-ha-fencing.md#ha-raft-05)|单 Follower 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-14](../cases/14-ha-fencing.md#ha-raft-14)|区分再均衡与误迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-02](../cases/14-ha-fencing.md#ha-vip-02)|VIP 正常迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-06](../cases/14-ha-fencing.md#ha-vip-06)|VIP 网卡恢复|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-11](../cases/14-ha-fencing.md#ha-vip-11)|ARP 缓存未刷新|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-13](../cases/14-ha-fencing.md#ha-vip-13)|全部 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[FT-HEALTH-01](../cases/05-pool-media.md#ft-health-01)|客户看到的介质健康状态与实际读写限制一致|功能|P1 / G2|T2 T3|通用|R1|
|[FT-ROUTE-01](../cases/08-s3.md#ft-route-01)|池改名与定向读写并行|功能、边界|P1 / G2|T1 T3|通用|R1|
|[FT-S3-36](../cases/08-s3.md#ft-s3-36)|桶管理请求不得创建、删除或重配存储池|功能|P1 / G2|T1 T3|通用|R1|
|[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04)|多写句柄之一延迟关闭|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-RAFT-13](../cases/14-ha-fencing.md#ha-raft-13)|连续 Leader 切换|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R1|
|[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02)|读许可续验时服务失联|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06)|FDB 恢复后并发唤醒多任务|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-ONB-07](../cases/02-library-lifecycle.md#ha-onb-07)|并行发现的补证、歧义和许可释放|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-HOF-19](../cases/02-library-lifecycle.md#ft-hof-19)|交还预览过期、强制确认与原请求重放|功能|P0 / G2|T1 T3|通用|R2|
|[FT-POOL-03](../cases/05-pool-media.md#ft-pool-03)|修改挂载上限|功能、边界|P1 / G2|T1 T3|通用|R2|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|功能|P1 / G2|T1 T3 T4|通用|R2|
|[FT-TAPE-11](../cases/05-pool-media.md#ft-tape-11)|校验损坏链与标签诊断|功能、异常|P1 / G2|T1 T3|通用|R2|
|[FT-HEALTH-02](../cases/05-pool-media.md#ft-health-02)|永久介质故障跨重启和重新分配持续保护|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-SAFE-04](../cases/05-pool-media.md#ft-safe-04)|库存过期或驱动器内实物被替换时禁止写错卷|功能|P0 / G2|T2 T3|通用|R2|
|[HA-CHG-21](../cases/06-media-movement.md#ha-chg-21)|无关 NVMe 事件与未知设备变化的执行权边界|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-FILE-07](../cases/07-archive-read.md#ft-file-07)|空文件发布和读回|功能|P1 / G2|T1 T3|通用|R2|
|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|归档受理的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[HA-READ-03](../cases/07-archive-read.md#ha-read-03)|已装载磁带 Owner 切换|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-15](../cases/07-archive-read.md#ha-read-15)|下载客户端主动断开|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|原版本冷读的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[FT-RANGE-01](../cases/07-archive-read.md#ft-range-01)|原生 Range 会话乱序接收并按文件偏移提交|功能|P0 / G2|T1 T3|通用|R2|
|[FT-RANGE-02](../cases/07-archive-read.md#ft-range-02)|Range 计划与会话身份校验|功能|P0 / G2|T1 T3|通用|R2|
|[FT-RANGE-03](../cases/07-archive-read.md#ft-range-03)|接收额度、同段竞争和最早缺口推进|功能|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|段断流前后不同的重传资格|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)|冷接管只续写已证前缀之后的区间|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|缺冷续传证据时保持冻结|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|会话取消、到期与最终提交竞争|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-FILE-12](../cases/07-archive-read.md#ft-file-12)|普通受管写统一延迟索引及旧格式兼容|功能|P0 / G2|T1 T3|通用|R2|
|[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)|分页成员写组的封存与原组回执|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|未封存原组只读复核与独立任务推进|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-VIS-01](../cases/07-archive-read.md#ft-vis-01)|新文件已落带但尚未发布时，其他客户端能看到什么|功能|P0 / G2|T1 T2 T3|通用|R2|
|[FT-VIS-02](../cases/07-archive-read.md#ft-vis-02)|并发区间上传已有可证前缀，普通读者仍不可读取|功能|P0 / G2|T2 T3|通用|R2|
|[FT-ID-03](../cases/07-archive-read.md#ft-id-03)|两个独立文件内容相同，删除一份不影响另一份|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-09](../cases/08-s3.md#ft-s3-09)|条件 GET 与 HEAD|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-12](../cases/08-s3.md#ft-s3-12)|后缀、开放区间与非法范围|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-14](../cases/08-s3.md#ft-s3-14)|元数据持久化与替换|功能|P1 / G2|T1 T3|通用|R2|
|[FT-S3-15](../cases/08-s3.md#ft-s3-15)|中文、空格和加号的路径语义|功能|P2 / G2|T1 T3|通用|R2|
|[FT-S3-19](../cases/08-s3.md#ft-s3-19)|时间条件与标签优先级|功能|P1 / G2|T1 T3|通用|R2|
|[HA-HTTP-02](../cases/08-s3.md#ha-http-02)|PUT 正文已执行未确认|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-HTTP-04](../cases/08-s3.md#ha-http-04)|条件覆盖已发布但 HTTP 断开|可靠性、恢复|P0 / G2|T1 T3|通用|R2|
|[HA-STREAM-01](../cases/08-s3.md#ha-stream-01)|末帧交付前客户端断开|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02)|末块已读但结果丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[FT-S3-32](../cases/08-s3.md#ft-s3-32)|带操作号的普通 PUT 重放返回原回执|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-33](../cases/08-s3.md#ft-s3-33)|操作号指纹冲突与非法 UUID|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-34](../cases/08-s3.md#ft-s3-34)|普通 PUT 排队与带操作号请求限流分流|功能|P0 / G2|T2 T3|通用|R2|
|[FT-S3-37](../cases/08-s3.md#ft-s3-37)|批量删除、对象 ACL 和标签请求保护原对象|功能|P0 / G2|T1 T3|通用|R2|
|[FT-S3-38](../cases/08-s3.md#ft-s3-38)|带 ACL、标签或服务端加密要求的上传必须拒绝|功能|P0 / G2|T0 T1 T3|通用|R2|
|[FT-S3-39](../cases/08-s3.md#ft-s3-39)|STANDARD 与不支持存储类别的对照|功能|P1 / G2|T0 T3|通用|R2|
|[FT-S3-40](../cases/08-s3.md#ft-s3-40)|常用 SDK 默认上传与兼容配置对照|功能|P1 / G2|T3|通用|R2|
|[FT-S3-41](../cases/08-s3.md#ft-s3-41)|匿名 S3 对 Authorization 字段的处理|功能|P1 / G2|T3|通用|R2|
|[FT-FUSE-01](../cases/09-fuse.md#ft-fuse-01)|默认只读挂载|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03)|链接与扩展属性|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-06](../cases/09-fuse.md#ft-fuse-06)|多写句柄共享进度|功能|P1 / G2|T1 T3 T4|通用|R2|
|[FT-FUSE-08](../cases/09-fuse.md#ft-fuse-08)|排他创建与禁止覆盖改名|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-09](../cases/09-fuse.md#ft-fuse-09)|旧句柄与同名重建|功能|P1 / G2|T1 T3|通用|R2|
|[FT-FUSE-10](../cases/09-fuse.md#ft-fuse-10)|跨卷改名部分完成|功能|P1 / G2|T1 T3|通用|R2|
|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02)|flush 受理时断网|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|fsync 等待时执行端失权|可靠性、恢复|P0 / G2|T2 T3 T4|通用|R2|
|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|设备已写但同步证明未返回|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)|fsync 成功回执丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[FT-REP-04](../cases/11-replication.md#ft-rep-04)|多副本桶和原生视图一致|功能|P1 / G2|T3|通用|R2|
|[HA-READ-08](../cases/11-replication.md#ha-read-08)|同一物理库内的双副本读回|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04)|重启后迟到唤醒与新一轮释放|可靠性、恢复|P1 / G2|T2 T3|通用|R2|
|[HA-DR-04](../cases/15-fdb-recovery.md#ha-dr-04)|正文已发布但索引未追平时恢复目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-05](../cases/15-fdb-recovery.md#ha-dr-05)|仅一份已持久时恢复双副本目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-06](../cases/15-fdb-recovery.md#ha-dr-06)|整库交还中途恢复旧目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[FT-TASK-05](../cases/16-task-recovery.md#ft-task-05)|统一 acquire 分流与生命周期历史任务查询|功能|P0 / G2|T1 T3|通用|R2|
|[FT-OBS-01](../cases/17-observability.md#ft-obs-01)|同一上传失败时区分无空间、介质限制和无写驱|功能|P1 / G2|T2 T3|通用|R2|
|[FT-OBS-02](../cases/17-observability.md#ft-obs-02)|区分文件不存在、卷离线、介质错误和读许可丢失|功能|P1 / G2|T2 T3|通用|R2|
|[FT-OBS-03](../cases/17-observability.md#ft-obs-03)|双副本归档长时间等待时从父任务定位受阻成员|功能|P1 / G2|T1 T2 T3|通用|R2|
|[FT-ONB-08](../cases/02-library-lifecycle.md#ft-onb-08)|跨节点重复提交相同纳管参数|功能、可靠性|P1 / G2|T1 T3|通用|R3|
|[HA-START-01](../cases/02-library-lifecycle.md#ha-start-01)|三节点依次滚动重启|可靠性、故障恢复|P0 / G2|T3 T4|通用|R3|
|[HA-START-02](../cases/02-library-lifecycle.md#ha-start-02)|应用启动后 FC 路径延迟恢复|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-START-03](../cases/02-library-lifecycle.md#ha-start-03)|应用先于 FDB 启动|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[FT-CHG-02](../cases/04-drive-changer.md#ft-chg-02)|无合法归槽位置时保护已装载卷|功能|P0 / G2|T1 T2 T3|通用|R3|
|[HA-CHG-14](../cases/04-drive-changer.md#ha-chg-14)|机械手不可用期间已装载卷与新召回隔离|可靠性、故障恢复|P1 / G2|T2 T3 T4|通用|R3|
|[FT-SAFE-02](../cases/05-pool-media.md#ft-safe-02)|磁带预约后改黑名单或离线策略|功能|P0 / G2|T1 T2 T3|通用|R3|
|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|无显式操作号的 S3 PUT 结果未知后的原操作核实与条件重提交|可靠性、时序|P0 / G2|T2 T3 T4|通用|R3|
|[HA-S3-03](../cases/08-s3.md#ha-s3-03)|带操作号 PUT 的未决及响应丢失恢复|可靠性|P0 / G2|T2 T3 T4|通用|R3|
|[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|多批归档后索引追平期间连续重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|自动换卷预约后执行者失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|写满后备用卷装载失败|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[HA-COM-01](../cases/14-ha-fencing.md#ha-com-01)|所有角色集中节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-12](../cases/14-ha-fencing.md#ha-com-12)|仅剩一个节点可访问全部设备|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-13](../cases/14-ha-fencing.md#ha-com-13)|少数派持有 VIP、Drive、Changer|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-14](../cases/14-ha-fencing.md#ha-com-14)|多数派无 FC 路径|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-16](../cases/14-ha-fencing.md#ha-com-16)|FDB 不可用且 Owner 故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-18](../cases/14-ha-fencing.md#ha-com-18)|连续两次节点故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-21](../cases/14-ha-fencing.md#ha-com-21)|切换后的连续业务验证|可靠性、围栏与接管|P1 / G3|T2 T3|通用|R1|
|[HA-DR-03](../cases/15-fdb-recovery.md#ha-dr-03)|从在线备份到隔离空库恢复|可靠性、业务恢复|P0 / G3|T2 T3|通用|R1|
|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01)|第二次接管期间第一任恢复|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04)|原发布暂停后目标空间告急|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05)|重连重试与旧结果乱序|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[END-02](../cases/20-endurance.md#end-02)|混合归档与后台索引排空|长稳、性能|P1 / G3|T3|通用|R2|
|[HA-COM-04](../cases/14-ha-fencing.md#ha-com-04)|VIP 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R3|
|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02)|设备完成未确认再失去 FDB|可靠性、恢复|P0 / G3|T2 T3|通用|R3|
|[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|VIP 已切换而 PR 尚未取得|可靠性、恢复|P0 / G3|T2 T3 T4|通用|R3|
|[PERF-X-21](../cases/19-performance.md#perf-x-21)|热小文件 P95 与过载拒绝|性能|P1 / G3|T3 T4|通用|R3|
|[PERF-X-22](../cases/19-performance.md#perf-x-22)|普通写与 Range 混合组的资源和复制开销|性能|P1 / G3|T3 T4|通用|R3|
|[END-04](../cases/20-endurance.md#end-04)|持续多池归档与自动换带|性能、长稳|P1 / G3|T3 T4|通用|R3|

## T4 · 362 条

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-IO-04](../cases/13-scheduling.md#ft-io-04)|单驱写入结束后空闲驻留与同卷连续追加|功能|P1 / G0|T3 T4|仅单驱|R3|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SREP-02](../cases/11-replication.md#ft-srep-02)|单驱连续归档多文件，逐成员核对历史|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-03](../cases/11-replication.md#ft-srep-03)|单驱双副本 16 客户端并发上传|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-04](../cases/11-replication.md#ft-srep-04)|两盘成员均写满，另一成员有余量|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-05](../cases/11-replication.md#ft-srep-05)|单驱双副本条件覆盖期间读取|功能|P0 / G1|T1 T3 T4|仅单驱|R3|
|[FT-SREP-06](../cases/11-replication.md#ft-srep-06)|单驱一个成员离线期间读旧写新|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-07](../cases/11-replication.md#ft-srep-07)|单驱双副本归档期间召回历史文件|功能|P1 / G1|T3 T4|仅单驱|R3|
|[FT-IO-01](../cases/13-scheduling.md#ft-io-01)|单驱冷读等待原写批结清后换带|功能|P0 / G1|T3 T4|仅单驱|R3|
|[Q-01](../cases/13-scheduling.md#q-01)|核实装载来源后显式归槽，再召回同一卷|功能|P0 / G1|T3 T4|仅单驱|R3|
|[Q-02](../cases/13-scheduling.md#q-02)|同一卷的并发写入与独立回执|功能、并发|P0 / G1|T3 T4|仅单驱|R3|
|[Q-03](../cases/13-scheduling.md#q-03)|两池两卷同时读与单驱排队|功能、并发|P0 / G1|T3 T4|仅单驱|R3|
|[FT-SEQ-02](../cases/13-scheduling.md#ft-seq-02)|单驱写尾与异卷请求先后顺序|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-03](../cases/13-scheduling.md#ft-seq-03)|单驱等待期间 B 客户端退出|功能、时序|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|A 写入提交与 B 退出跨越卸载决策点|功能、并发、恢复|P0 / G1|T2 T3 T4|仅单驱|R3|
|[FT-SEQ-05](../cases/13-scheduling.md#ft-seq-05)|同卷两个读者先后退出时保留或释放召回|功能|P0 / G1|T1 T2 T3 T4|仅单驱|R3|
|[FT-MPOOL-02](../cases/13-scheduling.md#ft-mpool-02)|单驱三池持续写入|功能|P0 / G1|T3 T4|仅单驱|R3|
|[FT-MPOOL-04](../cases/13-scheduling.md#ft-mpool-04)|大文件连续归档期间小文件等待|功能|P1 / G1|T3 T4|仅单驱|R3|
|[FT-SREP-01](../cases/11-replication.md#ft-srep-01)|单驱双副本一侧换卷、另一侧耗尽后扩容|功能|P0 / G2|T3 T4|仅单驱|R3|
|[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|第二份副本写入期间驱动执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|仅单驱|R3|
|[END-06](../cases/20-endurance.md#end-06)|单驱双副本持续轮换归档|性能、长稳|P1 / G3|T3 T4|仅单驱|R3|
|[FT-IE-01](../cases/06-media-movement.md#ft-ie-01)|共享 I/E · 映射|功能、共享槽|P1 / G2|T1 T4|共享槽|R0|
|[FT-IEFLOW-01](../cases/06-media-movement.md#ft-ieflow-01)|取空复核与授权撤销|功能、可靠性|P1 / G2|T2 T4|共享槽|R3|
|[FT-IE-02](../cases/06-media-movement.md#ft-ie-02)|共享 I/E · 预约|功能、共享槽|P0 / G2|T3 T4|共享槽|R3|
|[FT-IE-04](../cases/06-media-movement.md#ft-ie-04)|共享 I/E · 暂存与归槽|功能、共享槽|P0 / G2|T3 T4|共享槽|R3|
|[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|共享 I/E · 预约后失权|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|共享 I/E · MOVE 回执未知|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)|共享 I/E · 等槽换主|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|共享 I/E · 服务重启|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[PERF-W-01](../cases/19-performance.md#perf-w-01)|单文件 2 GiB 顺序写入|性能|P0 / G1|T4|单驱基线|R2|
|[PERF-W-02](../cases/19-performance.md#perf-w-02)|16 个文件并发写入|性能、并发|P0 / G1|T4|单驱基线|R2|
|[PERF-R-01](../cases/19-performance.md#perf-r-01)|单文件 2 GiB 真实读取|性能|P0 / G1|T4|单驱基线|R2|
|[PERF-R-02](../cases/19-performance.md#perf-r-02)|16 个文件并发读取|性能、并发|P0 / G1|T4|单驱基线|R2|
|[PERF-R-03](../cases/19-performance.md#perf-r-03)|同一文件 16 段并发 Range 读取|性能、并发|P1 / G2|T4|单驱基线|R2|
|[HA-IDX-03](../cases/10-ltfs.md#ha-idx-03)|整库多卷同步中取消与失权|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R2|
|[FT-REP-02](../cases/11-replication.md#ft-rep-02)|各成员卷已驻驱时归档新文件与逐成员独立读取|功能|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-REP-06](../cases/11-replication.md#ft-rep-06)|慢成员与取消竞争|功能、并发|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-REP-07](../cases/11-replication.md#ft-rep-07)|损坏成员与同版健康副本|功能、异常|P0 / G1|T1 T4|双驱及以上|R2|
|[FT-E2E-07](../cases/11-replication.md#ft-e2e-07)|副本异常到健康恢复|功能、异常|P0 / G1|T4|双驱及以上|R2|
|[FT-IO-02](../cases/13-scheduling.md#ft-io-02)|同池双驱并行写|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-03](../cases/13-scheduling.md#ft-io-03)|同池双驱并行读|功能、并发|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[FT-IO-05](../cases/13-scheduling.md#ft-io-05)|暂停驱动与矛盾位置|功能|P1 / G1|T1 T3 T4|双驱及以上|R2|
|[HA-PHY-07](../cases/14-ha-fencing.md#ha-phy-07)|双驱并行与故障域|可靠性、并发|P0 / G1|T4|双驱及以上|R2|
|[FT-HOF-15](../cases/02-library-lifecycle.md#ft-hof-15)|一驱装带一驱空闲时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-16](../cases/02-library-lifecycle.md#ft-hof-16)|双驱均装载时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-17](../cases/02-library-lifecycle.md#ft-hof-17)|仅一驱忙碌时拒绝部分交还|功能、异常|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-ONB-12](../cases/02-library-lifecycle.md#ft-onb-12)|仅第二驱动存在外部注册时拒绝整库纳管|功能、异常|P0 / G1|T1 T4|双驱及以上|R3|
|[FT-ONB-13](../cases/02-library-lifecycle.md#ft-onb-13)|仅第二驱动装带时仍按整库纳管|功能、异常|P0 / G1|T1 T4|双驱及以上|R3|
|[FT-ONB-14](../cases/02-library-lifecycle.md#ft-onb-14)|多驱动全量登记与路径去重|功能|P0 / G1|T1 T4|双驱及以上|R3|
|[HA-HOF-06](../cases/02-library-lifecycle.md#ha-hof-06)|重新取得时第二驱动不可达|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)|多驱交还封存后回执迟到|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-LOG-09](../cases/03-logical-library.md#ft-log-09)|共享机械手的两个逻辑库并行读写与故障隔离|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[FT-CHG-01](../cases/04-drive-changer.md#ft-chg-01)|双驱并发召回与机械手串行|功能、并发|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-02](../cases/04-drive-changer.md#ha-drv-02)|空闲驱动执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-03](../cases/04-drive-changer.md#ha-drv-03)|Owner 主机断电|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-06](../cases/04-drive-changer.md#ha-drv-06)|Owner 管理网络隔离|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-07](../cases/04-drive-changer.md#ha-drv-07)|旧 Owner 恢复|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-DRV-02](../cases/04-drive-changer.md#ft-drv-02)|双驱维护时降级运行与恢复并行写入|功能|P0 / G1|T2 T3 T4|双驱及以上|R3|
|[FT-CHG-03](../cases/04-drive-changer.md#ft-chg-03)|两个驱动竞争召回同一盘磁带|功能|P0 / G1|T1 T3 T4|双驱及以上|R3|
|[FT-EXP-19](../cases/06-media-movement.md#ft-exp-19)|双驱同时写入期间出库第三盘卷|功能|P1 / G1|T3 T4|双驱及以上|R3|
|[FT-MPOOL-03](../cases/13-scheduling.md#ft-mpool-03)|双驱五池持续并发归档|功能|P0 / G1|T3 T4|双驱及以上|R3|
|[FT-MPOOL-05](../cases/13-scheduling.md#ft-mpool-05)|不同池同时冷读、写入和排队|功能|P0 / G1|T3 T4|双驱及以上|R3|
|[HA-FMT-10](../cases/05-pool-media.md#ha-fmt-10)|格式化切换期间独立驱动连续读|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-STAT-04](../cases/05-pool-media.md#ft-stat-04)|介质回收后重算源卷与目的卷容量|功能|P1 / G1|T1 T3 T4|双驱及以上|R4|
|[FT-REC-01](../cases/12-capacity-reclaim.md#ft-rec-01)|迁移有效文件后初始化并保留池归属|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-03](../cases/12-capacity-reclaim.md#ft-rec-03)|目的卷容量中途耗尽|功能、边界|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-04](../cases/12-capacity-reclaim.md#ft-rec-04)|目的写失败与摘要错误|功能、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-05](../cases/12-capacity-reclaim.md#ft-rec-05)|回收期间阻止覆盖与删除|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-06](../cases/12-capacity-reclaim.md#ft-rec-06)|初始化前证明变化|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-07](../cases/12-capacity-reclaim.md#ft-rec-07)|源初始化明确失败|功能、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-08](../cases/12-capacity-reclaim.md#ft-rec-08)|回收解除归属后重新分池|功能|P0 / G1|T2 T4|双驱及以上|R4|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|功能|P0 / G1|T1 T2 T4|双驱及以上|R4|
|[HA-REC-01](../cases/12-capacity-reclaim.md#ha-rec-01)|目的持久后迁移回执丢失|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-02](../cases/12-capacity-reclaim.md#ha-rec-02)|最终初始化前切换|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-03](../cases/12-capacity-reclaim.md#ha-rec-03)|回收最终 FORMAT 结果未知|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|多副本父请求的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|双驱及以上|R2|
|[FT-IO-07](../cases/13-scheduling.md#ft-io-07)|双驱混合读写与角色对换|功能|P1 / G2|T1 T3 T4|双驱及以上|R2|
|[PERF-X-10](../cases/19-performance.md#perf-x-10)|两驱独立并行|性能、并发|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-11](../cases/19-performance.md#perf-x-11)|多副本慢成员代价|性能|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-14](../cases/19-performance.md#perf-x-14)|多副本独立成员效率|性能|P1 / G2|T3 T4|双驱及以上|R2|
|[FT-HOF-20](../cases/02-library-lifecycle.md#ft-hof-20)|交还忙碌返回原任务且优先于装载限制|功能|P0 / G2|T2 T4|双驱及以上|R3|
|[HA-CHG-12](../cases/04-drive-changer.md#ha-chg-12)|双驱均忙时第三卷冷读等待写批结清|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-04](../cases/04-drive-changer.md#ha-drv-04)|单 Drive FC 路径断开|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-05](../cases/04-drive-changer.md#ha-drv-05)|整张 HBA 故障|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-08](../cases/04-drive-changer.md#ha-drv-08)|同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-09](../cases/04-drive-changer.md#ha-drv-09)|不同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[FT-POOL-09](../cases/05-pool-media.md#ft-pool-09)|挂载上限约束真实装载|功能、边界|P1 / G2|T1 T4|双驱及以上|R3|
|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|双驱多池排队期间单驱故障降级|可靠性、故障恢复|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[FT-TASK-04](../cases/16-task-recovery.md#ft-task-04)|双驱回收在途取消与子任务结清|功能|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[FT-REC-02](../cases/12-capacity-reclaim.md#ft-rec-02)|回收后自动解除归属|功能|P1 / G2|T2 T4|双驱及以上|R4|
|[FT-E2E-05](../cases/12-capacity-reclaim.md#ft-e2e-05)|长期覆盖删除与循环利用|功能|P1 / G2|T4|双驱及以上|R4|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|可靠性、边界|P1 / G2|T1 T2 T4|双驱及以上|R4|
|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|迁移与源卷回收的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|双驱及以上|R4|
|[FT-EXP-09](../cases/06-media-movement.md#ft-exp-09)|共享 I/E 批次部分完成与原批续排|功能、可靠性|P1 / G1|T2 T4|受控共享槽|R3|
|[FT-IE-05](../cases/06-media-movement.md#ft-ie-05)|共享 I/E · 受控取走|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-06](../cases/06-media-movement.md#ft-ie-06)|共享 I/E · 受控放入|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-07](../cases/06-media-movement.md#ft-ie-07)|共享 I/E · 等待|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-08](../cases/06-media-movement.md#ft-ie-08)|共享 I/E · 恢复|功能、共享槽|P0 / G2|T3 T4|受控共享槽|R3|
|[FT-IE-10](../cases/06-media-movement.md#ft-ie-10)|共享 I/E · 幂等|功能、共享槽|P0 / G2|T1 T4|受控共享槽|R3|
|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)|共享 I/E · 门周期中断|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|共享 I/E · 在位代次变化|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[FT-EE-01](../cases/10-ltfs.md#ft-ee-01)|EE 历史卷默认导入|功能、兼容|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-02](../cases/10-ltfs.md#ft-ee-02)|多盘导入部分失败|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-03](../cases/10-ltfs.md#ft-ee-03)|自定义导入根目录|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-04](../cases/10-ltfs.md#ft-ee-04)|目录合并遇到同名冲突|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-05](../cases/10-ltfs.md#ft-ee-05)|同卷重复扫描与旧索引|功能、可靠性|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-06](../cases/10-ltfs.md#ft-ee-06)|归档后交还 EE 独立读取|功能、兼容|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-07](../cases/10-ltfs.md#ft-ee-07)|外部新增后刷新|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-08](../cases/10-ltfs.md#ft-ee-08)|外部改写与刷新中断|功能、异常|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-09](../cases/10-ltfs.md#ft-ee-09)|外部删除与旧记录防复活|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-EE-10](../cases/10-ltfs.md#ft-ee-10)|两轮交接与再次归档|功能|P0 / G1|T1 T4|外部互通|R3|
|[FT-STAT-03](../cases/05-pool-media.md#ft-stat-03)|离库与回库时区分归属容量和可写容量|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)|离线卷移至独占 I/E 再归位|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-01](../cases/06-media-movement.md#ft-exp-01)|未分池卷出库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-05](../cases/06-media-movement.md#ft-exp-05)|写入在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-06](../cases/06-media-movement.md#ft-exp-06)|读取在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-10](../cases/06-media-movement.md#ft-exp-10)|出库后的目录与归属|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-11](../cases/06-media-movement.md#ft-exp-11)|出库期间访问|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-12](../cases/06-media-movement.md#ft-exp-12)|人工取走后盘点|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-01](../cases/06-media-movement.md#ft-inb-01)|新空白卷入库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)|原卷取走后重新放入|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-03](../cases/06-media-movement.md#ft-inb-03)|重新上线与复读|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-04](../cases/06-media-movement.md#ft-inb-04)|外部 LTFS 卷|功能、兼容|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)|同条码异卷|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-10](../cases/06-media-movement.md#ft-inb-10)|原 home 已占用|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-14](../cases/06-media-movement.md#ft-inb-14)|回库后追加|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-02](../cases/06-media-movement.md#ha-exp-02)|独占 I/E 出库 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-03](../cases/06-media-movement.md#ha-exp-03)|独占 I/E 出库 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-04](../cases/06-media-movement.md#ha-exp-04)|独占 I/E 出库 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-06](../cases/06-media-movement.md#ha-exp-06)|独占 I/E 出库 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-EXP-07](../cases/06-media-movement.md#ha-exp-07)|出库已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-02](../cases/06-media-movement.md#ha-inb-02)|独占 I/E 原卷入库 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-03](../cases/06-media-movement.md#ha-inb-03)|独占 I/E 原卷入库 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-04](../cases/06-media-movement.md#ha-inb-04)|独占 I/E 原卷入库 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-06](../cases/06-media-movement.md#ha-inb-06)|独占 I/E 原卷入库 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|独占槽|R3|
|[HA-INB-07](../cases/06-media-movement.md#ha-inb-07)|入库已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)|归档或读取期间出库另一盘空闲磁带|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-STATE-02](../cases/06-media-movement.md#ft-state-02)|等待出库、到达 I/E 与人工取走的状态|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-STATE-03](../cases/06-media-movement.md#ft-state-03)|重新放入、识别、归槽和上线状态|功能|P1 / G1|T3 T4|独占槽|R3|
|[FT-EXP-16](../cases/06-media-movement.md#ft-exp-16)|正文已发布但索引未追平时出库|功能|P0 / G1|T2 T3 T4|独占槽|R3|
|[FT-EXP-17](../cases/06-media-movement.md#ft-exp-17)|双副本成员卷出库期间保护读写|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-EXP-18](../cases/06-media-movement.md#ft-exp-18)|混合空闲、业务中和受限卷批量出库|功能|P0 / G1|T3 T4|独占槽|R3|
|[FT-EXP-07](../cases/06-media-movement.md#ft-exp-07)|批量出库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-EXP-13](../cases/06-media-movement.md#ft-exp-13)|客户端中断|功能、异常|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-05](../cases/06-media-movement.md#ft-inb-05)|多盘入库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-12](../cases/06-media-movement.md#ft-inb-12)|接收期间客户端退出|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-15](../cases/06-media-movement.md#ft-inb-15)|原卷离库时同路径换版，回库不得复活旧版|功能|P0 / G2|T1 T3 T4|独占槽|R3|
|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|出库在途遇到文件访问与执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|独占槽|R3|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|功能|P0 / G1|T1 T2 T3 T4|跨物理库|R2|
|[FT-E2E-09](../cases/02-library-lifecycle.md#ft-e2e-09)|第一库持续读写期间在线纳管第二库|功能、可靠性|P1 / G1|T4|跨物理库|R3|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|可靠性、业务恢复|P0 / G1|T3 T4|跨物理库|R3|
|[FT-DUAL-01](../cases/11-replication.md#ft-dual-01)|双库各一成员创建父池|功能|P0 / G1|T1 T3 T4|跨物理库|R3|
|[FT-DUAL-03](../cases/11-replication.md#ft-dual-03)|多文件连续追加保持两侧历史可读|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[FT-DUAL-04](../cases/11-replication.md#ft-dual-04)|并发多文件归档不串成员回执|功能|P0 / G2|T2 T3 T4|跨物理库|R2|
|[FT-DUAL-05](../cases/11-replication.md#ft-dual-05)|覆盖写期间的双库版本切换|功能|P0 / G2|T1 T2 T4|跨物理库|R2|
|[FT-DUAL-06](../cases/11-replication.md#ft-dual-06)|双库改名与删除的目录及引用保护|功能|P0 / G2|T1 T3 T4|跨物理库|R2|
|[HA-START-04](../cases/02-library-lifecycle.md#ha-start-04)|双库启动时仅一库可达|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-START-05](../cases/02-library-lifecycle.md#ha-start-05)|已交还库与正常纳管库同时重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|目标成员已预约、首个正文 WRITE 前失联|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|补提交途中再次失去原故障库|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-CROSS-03](../cases/11-replication.md#ft-cross-03)|双库当前版本均不可用|功能、边界|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-07](../cases/11-replication.md#ft-dual-07)|A 卷容量不足换卷，B 仍有余量|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[FT-DUAL-08](../cases/11-replication.md#ft-dual-08)|A 无可写卷时禁止仅由 B 完成|功能|P0 / G2|T1 T2 T4|跨物理库|R3|
|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|双库成员失权与父发布前后切换|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-09](../cases/11-replication.md#ft-dual-09)|单库交还 EE 期间另一库独立业务与父池保护|功能、可靠性|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-10](../cases/11-replication.md#ft-dual-10)|双库归档期间召回另一已发布文件|功能、并发|P1 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|一库自动换卷时另一库成员失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[PERF-CROSS-01](../cases/19-performance.md#perf-cross-01)|跨库双副本写吞吐与并行效率|性能|P1 / G3|T3 T4|跨物理库|R2|
|[PERF-CROSS-02](../cases/19-performance.md#perf-cross-02)|跨库快慢成员互换与父发布等待|性能|P1 / G3|T3 T4|跨物理库|R3|
|[HA-PHY-01](../cases/14-ha-fencing.md#ha-phy-01)|机房与业务隔离|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-02](../cases/14-ha-fencing.md#ha-phy-02)|逐路径对应实物|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-03](../cases/14-ha-fencing.md#ha-phy-03)|库存与介质清单|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-04](../cases/14-ha-fencing.md#ha-phy-04)|逐设备执行权|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[HA-PHY-05](../cases/14-ha-fencing.md#ha-phy-05)|实带基准读|可靠性、围栏与接管|P0 / G0|T4|通用|R2|
|[HA-PHY-06](../cases/14-ha-fencing.md#ha-phy-06)|受管写入与冷读|可靠性、围栏与接管|P0 / G0|T4|通用|R3|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|
|[FT-LIB-01](../cases/02-library-lifecycle.md#ft-lib-01)|库清单与设备身份|功能|P1 / G1|T1 T4|通用|R0|
|[FT-TAPE-01](../cases/05-pool-media.md#ft-tape-01)|介质归属查询与过滤|功能|P1 / G1|T1 T4|通用|R0|
|[FT-META-02](../cases/19-performance.md#ft-meta-02)|同一文件跨入口查元数据不召回磁带|功能|P1 / G1|T1 T3 T4|通用|R0|
|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|库存重扫与任务回查|功能|P1 / G1|T1 T2 T4|通用|R1|
|[FT-LIB-03](../cases/04-drive-changer.md#ft-lib-03)|物理设备与策略查询|功能|P2 / G1|T1 T4|通用|R1|
|[FT-TAPE-04](../cases/05-pool-media.md#ft-tape-04)|已分池磁带离线、恢复在线与原版本复读|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-TAPE-06](../cases/05-pool-media.md#ft-tape-06)|校验卷标及索引链|功能|P1 / G1|T1 T4|通用|R2|
|[FT-TAPE-10](../cases/05-pool-media.md#ft-tape-10)|异常卷上线与黑名单选带|功能、异常|P1 / G1|T1 T3 T4|通用|R2|
|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)|原生准备与首次上传|功能|P1 / G1|T1 T4|通用|R2|
|[FT-FILE-02](../cases/07-archive-read.md#ft-file-02)|拒绝重复创建与过期版本覆盖|功能、异常|P0 / G1|T1 T4|通用|R2|
|[FT-FILE-05](../cases/07-archive-read.md#ft-file-05)|原生文件、S3 与 FUSE 跨入口版本一致性|功能|P0 / G1|T1 T3 T4|通用|R2|
|[FT-E2E-06](../cases/07-archive-read.md#ft-e2e-06)|CLI、S3 与 FUSE 连续修改|功能|P1 / G1|T4|通用|R2|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|可靠性、异常|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)|读取中 Owner 崩溃|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-02](../cases/07-archive-read.md#ha-read-02)|读取中 FC 断开|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|客户端确认成功后断电|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)|Owner 网络隔离但 FC 正常|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[FT-FILE-11](../cases/07-archive-read.md#ft-file-11)|单传输批缓冲与设备换代时的模式复核|功能、可靠性、边界|P0 / G1|T0 T2 T4|通用|R2|
|[FT-S3-02](../cases/08-s3.md#ft-s3-02)|1 GiB 定长 PUT 与完整 GET 校验|功能|P1 / G1|T1 T4|通用|R2|
|[FT-S3-10](../cases/08-s3.md#ft-s3-10)|跨 2 MiB 边界的切片|功能、边界|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-13](../cases/08-s3.md#ft-s3-13)|上传摘要校验与错误拒绝|功能、异常|P0 / G1|T1 T3 T4|通用|R2|
|[FT-S3-29](../cases/08-s3.md#ft-s3-29)|相邻流式读末帧保护|功能|P0 / G1|T1 T4|通用|R2|
|[HA-READ-14](../cases/08-s3.md#ha-read-14)|执行端切换后按原 ETag 复核 Range 边界|可靠性、边界|P0 / G1|T2 T3 T4|通用|R2|
|[FT-FUSE-02](../cases/09-fuse.md#ft-fuse-02)|创建、偏移写、追加与截断|功能|P0 / G1|T1 T4|通用|R2|
|[FT-FUSE-07](../cases/09-fuse.md#ft-fuse-07)|关闭后未确认的日志恢复|功能、异常|P0 / G1|T2 T3 T4|通用|R2|
|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)|连续追加与增量索引位置|功能|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-02](../cases/10-ltfs.md#ft-idx-02)|后台同步与前台排队|功能、并发|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-06](../cases/10-ltfs.md#ft-idx-06)|收尾空间不足|功能|P0 / G1|T1 T4|通用|R2|
|[FT-IDX-07](../cases/10-ltfs.md#ft-idx-07)|跨周期完整检查点与冷挂载重放|功能|P0 / G1|T1 T4|通用|R2|
|[HA-IDX-01](../cases/10-ltfs.md#ha-idx-01)|DP Full 完成而 IP Full 失败|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[FT-IDX-09](../cases/10-ltfs.md#ft-idx-09)|完整读后首次追加的标签复用边界|功能、可靠性|P0 / G1|T2 T4|通用|R2|
|[FT-CAP-01](../cases/12-capacity-reclaim.md#ft-cap-01)|最后可用容量并发预约|功能、并发、边界|P0 / G1|T1 T4|通用|R2|
|[FT-CAP-02](../cases/12-capacity-reclaim.md#ft-cap-02)|提前 EOM 与短写|功能|P0 / G1|T1 T4|通用|R2|
|[FT-IO-09](../cases/13-scheduling.md#ft-io-09)|队首准入后的单次收集与 8/16 候选排序|功能、并发、边界|P0 / G1|T2 T4|通用|R2|
|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|相邻后继的数量、布局复用与短记录回退|功能、可靠性、并发|P0 / G1|T2 T4|通用|R2|
|[FT-HOF-01](../cases/02-library-lifecycle.md#ft-hof-01)|空驱整库交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)|装载卷原位交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-03](../cases/02-library-lifecycle.md#ft-hof-03)|写入进行中拒绝交还|功能、异常|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-04](../cases/02-library-lifecycle.md#ft-hof-04)|读取进行中拒绝交还|功能、异常|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-05](../cases/02-library-lifecycle.md#ft-hof-05)|交还回执与逐设备预留一致|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-06](../cases/02-library-lifecycle.md#ft-hof-06)|交还后普通设备访问受限|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)|按原交还 UUID 重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-11](../cases/02-library-lifecycle.md#ft-hof-11)|重新取得后原版本实读|功能|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-12](../cases/02-library-lifecycle.md#ft-hof-12)|重新取得后追加并复读新旧数据|功能|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-13](../cases/02-library-lifecycle.md#ft-hof-13)|外部预留阻止重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-14](../cases/02-library-lifecycle.md#ft-hof-14)|外部注销后按原加载恢复|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|空清单启动与只读发现|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-02](../cases/02-library-lifecycle.md#ft-onb-02)|外部注册或预留阻止首次纳管|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03)|首次整库纳管与上线门槛|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-07](../cases/02-library-lifecycle.md#ft-onb-07)|保留槽内数据带完成首次纳管|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-09](../cases/02-library-lifecycle.md#ft-onb-09)|首次上线后的资源初态|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11)|默认纳管受阻后按原参数手动恢复|功能|P0 / G1|T1 T4|通用|R3|
|[FT-ONB-16](../cases/02-library-lifecycle.md#ft-onb-16)|首次启用自动续跑后解除纳管阻塞|功能|P0 / G1|T1 T4|通用|R3|
|[FT-E2E-08](../cases/02-library-lifecycle.md#ft-e2e-08)|整库交还再取得业务连续性|功能|P0 / G1|T4|通用|R3|
|[HA-HOF-01](../cases/02-library-lifecycle.md#ha-hof-01)|交还期间 Leader 切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-02](../cases/02-library-lifecycle.md#ha-hof-02)|部分设备已释放时执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-04](../cases/02-library-lifecycle.md#ha-hof-04)|已交还状态下三节点服务重启|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-05](../cases/02-library-lifecycle.md#ha-hof-05)|重新取得期间执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-07](../cases/02-library-lifecycle.md#ha-hof-07)|交还或加载期间 FDB 暂不可用|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-08](../cases/02-library-lifecycle.md#ha-hof-08)|交还和重新取得期间 VIP 与服务资格|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-ONB-01](../cases/02-library-lifecycle.md#ha-onb-01)|受理节点退出后跨节点查询|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-02](../cases/02-library-lifecycle.md#ha-onb-02)|纳管登记期间 Leader 切换|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-04](../cases/02-library-lifecycle.md#ha-onb-04)|纳管响应丢失后找回原结果|可靠性、异常|P0 / G1|T1 T4|通用|R3|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-05](../cases/04-drive-changer.md#ha-chg-05)|装带后 FDB 未提交|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-09](../cases/04-drive-changer.md#ha-chg-09)|Drive 已释放但移动未完成|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)|搬带回执丢失且库存不可读|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[FT-DRV-03](../cases/04-drive-changer.md#ft-drv-03)|全部驱动不可用后恢复服务|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-STAT-01](../cases/05-pool-media.md#ft-stat-01)|覆盖、删除和归槽后核对容量与有效数据|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-11](../cases/05-pool-media.md#ft-pool-11)|空池首次写入与加入第一盘卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-12](../cases/05-pool-media.md#ft-pool-12)|归档进行中扩容，后续文件使用新卷|功能|P0 / G1|T3 T4|通用|R3|
|[FT-POOL-13](../cases/05-pool-media.md#ft-pool-13)|池内所有磁带离线再恢复原卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-14](../cases/05-pool-media.md#ft-pool-14)|池有空间但所有磁带均被禁止写入|功能|P0 / G1|T2 T3 T4|通用|R3|
|[FT-POOL-15](../cases/05-pool-media.md#ft-pool-15)|存储池无合法写驱时的提示与恢复|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-POOL-16](../cases/05-pool-media.md#ft-pool-16)|本池余量不足时禁止借用其他池磁带|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-STAT-02](../cases/05-pool-media.md#ft-stat-02)|普通池和双副本池容量的统计口径|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-SAFE-01](../cases/05-pool-media.md#ft-safe-01)|读取在途时申请解绑，读完后仍有有效引用|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-MOVE-03](../cases/06-media-movement.md#ft-move-03)|已装载卷的出库顺序|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-E2E-03](../cases/06-media-movement.md#ft-e2e-03)|出入库后读取原版本|功能|P0 / G1|T4|通用|R3|
|[FT-SEQ-01](../cases/07-archive-read.md#ft-seq-01)|召回先到与介质先到|功能、时序|P0 / G1|T1 T2 T4|通用|R3|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R3|
|[FT-S3-04](../cases/08-s3.md#ft-s3-04)|已发布对象的真实冷读|功能|P0 / G1|T1 T4|通用|R3|
|[FT-FUSE-12](../cases/09-fuse.md#ft-fuse-12)|挂载端复制文件遇到池空间耗尽|功能|P0 / G1|T3 T4|通用|R3|
|[FT-IDX-03](../cases/10-ltfs.md#ft-idx-03)|同步后重复释放|功能、可靠性|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-04](../cases/10-ltfs.md#ft-idx-04)|单卷释放的双分区证明|功能|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)|整库排空后的同步范围|功能|P0 / G1|T1 T4|通用|R3|
|[FT-IDX-08](../cases/10-ltfs.md#ft-idx-08)|逻辑停用、原位同步与机械卸载边界|功能、边界|P0 / G1|T1 T4|通用|R3|
|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)|既有 LTFS 卷导入|功能、兼容|P0 / G1|T1 T4|通用|R3|
|[FT-E2E-04](../cases/12-capacity-reclaim.md#ft-e2e-04)|普通池连续写入自动换卷与边界文件读回|功能|P0 / G1|T3 T4|通用|R3|
|[FT-CAP-03](../cases/12-capacity-reclaim.md#ft-cap-03)|整池空间耗尽后扩容并恢复归档|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-04](../cases/12-capacity-reclaim.md#ft-cap-04)|连续两次自动换带后跨三卷读回|功能|P0 / G1|T3 T4|通用|R3|
|[FT-CAP-06](../cases/12-capacity-reclaim.md#ft-cap-06)|并发追加同时触发换卷|功能|P0 / G1|T1 T3 T4|通用|R3|
|[FT-CAP-07](../cases/12-capacity-reclaim.md#ft-cap-07)|文件数到上限但物理容量仍充足时改选卷|功能|P1 / G1|T1 T3 T4|通用|R3|
|[FT-IO-06](../cases/13-scheduling.md#ft-io-06)|连续整读的 VCR 锚点边界|功能、边界|P0 / G1|T1 T3 T4|通用|R3|
|[FT-IO-08](../cases/13-scheduling.md#ft-io-08)|排队 GET 与到期释放竞争|功能、并发|P0 / G1|T1 T3 T4|通用|R3|
|[FT-MPOOL-01](../cases/13-scheduling.md#ft-mpool-01)|写入池数超过可写驱动数时的排队与推进|功能|P0 / G1|T3 T4|通用|R3|
|[FT-MPOOL-06](../cases/13-scheduling.md#ft-mpool-06)|单池耗尽或介质异常时其他池继续归档|功能|P0 / G1|T3 T4|通用|R3|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|可靠性、围栏与接管|P0 / G1|T2 T3 T4|通用|R3|
|[HA-PR-02](../cases/14-ha-fencing.md#ha-pr-02)|旧 Owner 保留 PR|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-18](../cases/14-ha-fencing.md#ha-pr-18)|交还应答丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[FT-ONB-10](../cases/02-library-lifecycle.md#ft-onb-10)|新库首次建池与业务闭环|功能|P0 / G1|T1 T4|通用|R4|
|[FT-E2E-01](../cases/02-library-lifecycle.md#ft-e2e-01)|空库至首次独立读回|功能|P0 / G1|T4|通用|R4|
|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)|新池选单卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-02](../cases/05-pool-media.md#ft-asg-02)|新池选多卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-04](../cases/05-pool-media.md#ft-asg-04)|已有池批量分配|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-08](../cases/05-pool-media.md#ft-asg-08)|批量部分失败|功能、异常|P1 / G1|T1 T4|通用|R4|
|[FT-ASG-10](../cases/05-pool-media.md#ft-asg-10)|新成员业务可用|功能、可靠性|P1 / G1|T1 T4|通用|R4|
|[FT-TAPE-03](../cases/05-pool-media.md#ft-tape-03)|专用空白带分配与初始化|功能|P0 / G1|T1 T4|通用|R4|
|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)|初始化后的卷身份|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-03](../cases/05-pool-media.md#ft-fmt-03)|初始化后的首次读写|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)|已有数据默认保护|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-06](../cases/05-pool-media.md#ft-fmt-06)|写保护介质|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-08](../cases/05-pool-media.md#ft-fmt-08)|原请求幂等|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-09](../cases/05-pool-media.md#ft-fmt-09)|并发初始化互斥|功能、并发|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-10](../cases/05-pool-media.md#ft-fmt-10)|初始化客户端退出|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-11](../cases/05-pool-media.md#ft-fmt-11)|初始化失败恢复|功能、异常|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-13](../cases/05-pool-media.md#ft-fmt-13)|未知格式与读取错误|功能、异常|P0 / G1|T2 T4|通用|R4|
|[FT-E2E-02](../cases/05-pool-media.md#ft-e2e-02)|初始化到释放后追加|功能|P0 / G1|T4|通用|R4|
|[HA-ASG-02](../cases/05-pool-media.md#ha-asg-02)|分配磁带到存储池 · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-03](../cases/05-pool-media.md#ha-asg-03)|分配磁带到存储池 · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-04](../cases/05-pool-media.md#ha-asg-04)|分配磁带到存储池 · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-06](../cases/05-pool-media.md#ha-asg-06)|分配磁带到存储池 · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)|入池已预约未发令时切换执行权|可靠性、并发|P0 / G1|T1 T2 T4|通用|R4|
|[HA-FMT-02](../cases/05-pool-media.md#ha-fmt-02)|磁带初始化与 FORMAT · 设备命令在途时执行权切换|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R4|
|[HA-FMT-03](../cases/05-pool-media.md#ha-fmt-03)|磁带初始化与 FORMAT · 设备已执行但结果未确认|可靠性、异常|P0 / G1|T2 T3 T4|通用|R4|
|[HA-FMT-04](../cases/05-pool-media.md#ha-fmt-04)|磁带初始化与 FORMAT · 物理结果已确认但业务尚未发布|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-06](../cases/05-pool-media.md#ha-fmt-06)|磁带初始化与 FORMAT · 旧执行者恢复|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-07](../cases/05-pool-media.md#ha-fmt-07)|FORMAT 发出后执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-08](../cases/05-pool-media.md#ha-fmt-08)|暂停跨任期与迟到返回|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-09](../cases/05-pool-media.md#ha-fmt-09)|控制网络隔离但 FC 可达|可靠性、业务恢复|P0 / G1|T2 T4|通用|R4|
|[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)|初始化已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|通用|R4|
|[FT-STATE-01](../cases/05-pool-media.md#ft-state-01)|从未分配到归槽的介质状态跟踪|功能|P1 / G1|T3 T4|通用|R4|
|[FT-POOL-07](../cases/05-pool-media.md#ft-pool-07)|文件数上限阻止追加但允许读取|功能、边界|P1 / G2|T1 T4|通用|R2|
|[FT-TAPE-05](../cases/05-pool-media.md#ft-tape-05)|磁带黑名单策略往返|功能|P1 / G2|T1 T3 T4|通用|R2|
|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|归档受理的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|原版本冷读的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[FT-FUSE-06](../cases/09-fuse.md#ft-fuse-06)|多写句柄共享进度|功能|P1 / G2|T1 T3 T4|通用|R2|
|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|fsync 等待时执行端失权|可靠性、恢复|P0 / G2|T2 T3 T4|通用|R2|
|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|显式磁带同步的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R2|
|[PERF-X-18](../cases/19-performance.md#perf-x-18)|FUSE 端到端归档与冷读|性能|P1 / G2|T4|通用|R2|
|[PERF-X-06](../cases/19-performance.md#perf-x-06)|稳定传输窗口|性能|P1 / G2|T4|通用|R2|
|[PERF-X-07](../cases/19-performance.md#perf-x-07)|小文件聚合|性能|P1 / G2|T4|通用|R2|
|[PERF-X-13](../cases/19-performance.md#perf-x-13)|单文件连续窗口充分性|性能|P1 / G2|T4|通用|R2|
|[PERF-X-09](../cases/19-performance.md#perf-x-09)|慢客户端与资源背压|性能|P1 / G2|T4|通用|R2|
|[FT-HOF-18](../cases/02-library-lifecycle.md#ft-hof-18)|连续三轮交还与取得|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[FT-ONB-05](../cases/02-library-lifecycle.md#ft-onb-05)|发现结果保留部分节点的扫描错误|功能、异常|P1 / G2|T1 T4|通用|R3|
|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|整库交还的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[HA-ONB-05](../cases/02-library-lifecycle.md#ha-onb-05)|部分节点扫描失败后恢复可见性|可靠性、异常|P1 / G2|T1 T4|通用|R3|
|[HA-ONB-06](../cases/02-library-lifecycle.md#ha-onb-06)|自动恢复与人工处置边界|可靠性、边界|P1 / G2|T1 T4|通用|R3|
|[FT-ONB-19](../cases/02-library-lifecycle.md#ft-onb-19)|预载磁带原位登记与空槽保留|功能|P0 / G2|T1 T4|通用|R3|
|[FT-ONB-20](../cases/02-library-lifecycle.md#ft-onb-20)|预载介质无法分配足够空槽时不提前上线|功能|P0 / G2|T1 T4|通用|R3|
|[HA-HOF-11](../cases/02-library-lifecycle.md#ha-hof-11)|已封存交还轮接任只读核实原证明|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-START-01](../cases/02-library-lifecycle.md#ha-start-01)|三节点依次滚动重启|可靠性、故障恢复|P0 / G2|T3 T4|通用|R3|
|[HA-START-02](../cases/02-library-lifecycle.md#ha-start-02)|应用启动后 FC 路径延迟恢复|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CHG-01](../cases/04-drive-changer.md#ha-chg-01)|空闲 Changer Owner 故障|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-07](../cases/04-drive-changer.md#ha-chg-07)|Changer 故障期间新召回|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-DRV-10](../cases/04-drive-changer.md#ha-drv-10)|无可用候选节点|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|装载与归槽的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[HA-CHG-14](../cases/04-drive-changer.md#ha-chg-14)|机械手不可用期间已装载卷与新召回隔离|可靠性、故障恢复|P1 / G2|T2 T3 T4|通用|R3|
|[FT-TAPE-08](../cases/05-pool-media.md#ft-tape-08)|解除空卷归属|功能|P1 / G2|T1 T4|通用|R3|
|[FT-MOVE-04](../cases/06-media-movement.md#ft-move-04)|按原请求重试已完成的搬带，验证不重复移动|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[FT-MOVE-05](../cases/06-media-movement.md#ft-move-05)|共享 I/E 网关的库存查询|功能、可靠性|P1 / G2|T1 T4|通用|R3|
|[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)|搬带中 88h 主机超时的原节点复核|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|无显式操作号的 S3 PUT 结果未知后的原操作核实与条件重提交|可靠性、时序|P0 / G2|T2 T3 T4|通用|R3|
|[HA-S3-03](../cases/08-s3.md#ha-s3-03)|带操作号 PUT 的未决及响应丢失恢复|可靠性|P0 / G2|T2 T3 T4|通用|R3|
|[FT-LTFS-02](../cases/10-ltfs.md#ft-ltfs-02)|同卷追加后受管归槽、再召回与读回校验|功能|P1 / G2|T4|通用|R3|
|[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|多批归档后索引追平期间连续重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[FT-REP-03](../cases/11-replication.md#ft-rep-03)|历史同名异内容的选择|功能|P1 / G2|T1 T4|通用|R3|
|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|自动换卷预约后执行者失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[PERF-X-08](../cases/19-performance.md#perf-x-08)|冷读与连续实带读取|性能|P1 / G2|T4|通用|R3|
|[FT-ASG-15](../cases/05-pool-media.md#ft-asg-15)|入池时客户端退出|功能、可靠性|P1 / G2|T1 T4|通用|R4|
|[FT-ASG-16](../cases/05-pool-media.md#ft-asg-16)|分池竞争及首次写入|功能、并发|P1 / G2|T1 T4|通用|R4|
|[FT-FMT-12](../cases/05-pool-media.md#ft-fmt-12)|显式重新格式化|功能、可靠性|P1 / G2|T2 T4|通用|R4|
|[FT-FMT-14](../cases/05-pool-media.md#ft-fmt-14)|追加模式格式化许可|功能、可靠性|P1 / G2|T2 T4|通用|R4|
|[PERF-X-15](../cases/20-endurance.md#perf-x-15)|大索引反复挂载与资源回落|性能、长稳|P1 / G3|T4|通用|R2|
|[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|VIP 已切换而 PR 尚未取得|可靠性、恢复|P0 / G3|T2 T3 T4|通用|R3|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|可靠性、异常|P0 / G3|T1 T2 T4|通用|R3|
|[PERF-X-20](../cases/19-performance.md#perf-x-20)|受管写与原生隔离对照的四档正文速率|性能|P1 / G3|T4|通用|R3|
|[PERF-X-21](../cases/19-performance.md#perf-x-21)|热小文件 P95 与过载拒绝|性能|P1 / G3|T3 T4|通用|R3|
|[PERF-X-22](../cases/19-performance.md#perf-x-22)|普通写与 Range 混合组的资源和复制开销|性能|P1 / G3|T3 T4|通用|R3|
|[END-04](../cases/20-endurance.md#end-04)|持续多池归档与自动换带|性能、长稳|P1 / G3|T3 T4|通用|R3|
