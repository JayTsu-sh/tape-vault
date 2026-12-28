# 可靠性 · 353 个场景（视图可重叠）

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

去重主场景 353 个 / 分层执行项 708 行 · P0 281 · P1 72

M1 26 · M2 21 · M3 55 · M4 28 · M5 24 · M6 31 · M7 42 · 连续观测 105

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|可靠性、业务恢复|P0 / G1|T2 T3|通用|R1|
|[FT-HOF-01](../cases/02-library-lifecycle.md#ft-hof-01)|空驱整库交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-02](../cases/02-library-lifecycle.md#ft-hof-02)|装载卷原位交还|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-05](../cases/02-library-lifecycle.md#ft-hof-05)|交还回执与逐设备预留一致|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-06](../cases/02-library-lifecycle.md#ft-hof-06)|交还后普通设备访问受限|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-07](../cases/02-library-lifecycle.md#ft-hof-07)|交还后保留目录及历史|功能、可靠性|P0 / G1|T1 T3|通用|R3|
|[FT-HOF-08](../cases/02-library-lifecycle.md#ft-hof-08)|相同交还操作幂等重放|功能、可靠性|P1 / G2|T1 T2|通用|R3|
|[FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10)|按原交还 UUID 重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-13](../cases/02-library-lifecycle.md#ft-hof-13)|外部预留阻止重新取得|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-14](../cases/02-library-lifecycle.md#ft-hof-14)|外部注销后按原加载恢复|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-HOF-15](../cases/02-library-lifecycle.md#ft-hof-15)|一驱装带一驱空闲时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-16](../cases/02-library-lifecycle.md#ft-hof-16)|双驱均装载时整库交还|功能、可靠性|P0 / G1|T2 T4|双驱及以上|R3|
|[FT-HOF-18](../cases/02-library-lifecycle.md#ft-hof-18)|连续三轮交还与取得|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[FT-ONB-08](../cases/02-library-lifecycle.md#ft-onb-08)|跨节点重复提交相同纳管参数|功能、可靠性|P1 / G2|T1 T3|通用|R3|
|[FT-E2E-09](../cases/02-library-lifecycle.md#ft-e2e-09)|第一库持续读写期间在线纳管第二库|功能、可靠性|P1 / G1|T4|跨物理库|R3|
|[HA-HOF-01](../cases/02-library-lifecycle.md#ha-hof-01)|交还期间 Leader 切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-02](../cases/02-library-lifecycle.md#ha-hof-02)|部分设备已释放时执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-04](../cases/02-library-lifecycle.md#ha-hof-04)|已交还状态下三节点服务重启|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-05](../cases/02-library-lifecycle.md#ha-hof-05)|重新取得期间执行节点退出|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-06](../cases/02-library-lifecycle.md#ha-hof-06)|重新取得时第二驱动不可达|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-07](../cases/02-library-lifecycle.md#ha-hof-07)|交还或加载期间 FDB 暂不可用|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-08](../cases/02-library-lifecycle.md#ha-hof-08)|交还和重新取得期间 VIP 与服务资格|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)|多驱交还封存后回执迟到|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|整库交还的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[HA-ONB-01](../cases/02-library-lifecycle.md#ha-onb-01)|受理节点退出后跨节点查询|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-02](../cases/02-library-lifecycle.md#ha-onb-02)|纳管登记期间 Leader 切换|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-03](../cases/02-library-lifecycle.md#ha-onb-03)|意图已落盘时执行服务中断|可靠性、异常|P0 / G1|T2|通用|R3|
|[HA-ONB-04](../cases/02-library-lifecycle.md#ha-onb-04)|纳管响应丢失后找回原结果|可靠性、异常|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-05](../cases/02-library-lifecycle.md#ha-onb-05)|部分节点扫描失败后恢复可见性|可靠性、异常|P1 / G2|T1 T4|通用|R3|
|[HA-ONB-06](../cases/02-library-lifecycle.md#ha-onb-06)|自动恢复与人工处置边界|可靠性、边界|P1 / G2|T1 T4|通用|R3|
|[HA-SCAN-01](../cases/02-library-lifecycle.md#ha-scan-01)|不完整盘点与旧库存保护|可靠性、业务恢复|P0 / G1|T2|通用|R0|
|[HA-ONB-07](../cases/02-library-lifecycle.md#ha-onb-07)|并行发现的补证、歧义和许可释放|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-HOF-11](../cases/02-library-lifecycle.md#ha-hof-11)|已封存交还轮接任只读核实原证明|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-START-01](../cases/02-library-lifecycle.md#ha-start-01)|三节点依次滚动重启|可靠性、故障恢复|P0 / G2|T3 T4|通用|R3|
|[HA-START-02](../cases/02-library-lifecycle.md#ha-start-02)|应用启动后 FC 路径延迟恢复|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-START-03](../cases/02-library-lifecycle.md#ha-start-03)|应用先于 FDB 启动|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[HA-START-04](../cases/02-library-lifecycle.md#ha-start-04)|双库启动时仅一库可达|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-START-05](../cases/02-library-lifecycle.md#ha-start-05)|已交还库与正常纳管库同时重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)|资源修订竞争与应答丢失|可靠性、异常、并发|P1 / G2|T2|通用|R1|
|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02)|受理后划拨者退出|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03)|解绑准入与新预约竞争|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04)|旧修订回调晚于二次分配|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-CHG-01](../cases/04-drive-changer.md#ha-chg-01)|空闲 Changer Owner 故障|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-05](../cases/04-drive-changer.md#ha-chg-05)|装带后 FDB 未提交|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-07](../cases/04-drive-changer.md#ha-chg-07)|Changer 故障期间新召回|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-09](../cases/04-drive-changer.md#ha-chg-09)|Drive 已释放但移动未完成|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)|搬带回执丢失且库存不可读|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[HA-CHG-12](../cases/04-drive-changer.md#ha-chg-12)|双驱均忙时第三卷冷读等待写批结清|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-02](../cases/04-drive-changer.md#ha-drv-02)|空闲驱动执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-03](../cases/04-drive-changer.md#ha-drv-03)|Owner 主机断电|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-04](../cases/04-drive-changer.md#ha-drv-04)|单 Drive FC 路径断开|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-05](../cases/04-drive-changer.md#ha-drv-05)|整张 HBA 故障|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-06](../cases/04-drive-changer.md#ha-drv-06)|Owner 管理网络隔离|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-07](../cases/04-drive-changer.md#ha-drv-07)|旧 Owner 恢复|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-08](../cases/04-drive-changer.md#ha-drv-08)|同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-09](../cases/04-drive-changer.md#ha-drv-09)|不同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-10](../cases/04-drive-changer.md#ha-drv-10)|无可用候选节点|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|装载与归槽的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R3|
|[HA-CHG-14](../cases/04-drive-changer.md#ha-chg-14)|机械手不可用期间已装载卷与新召回隔离|可靠性、故障恢复|P1 / G2|T2 T3 T4|通用|R3|
|[FT-ASG-01](../cases/05-pool-media.md#ft-asg-01)|新池选单卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-02](../cases/05-pool-media.md#ft-asg-02)|新池选多卷|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-04](../cases/05-pool-media.md#ft-asg-04)|已有池批量分配|功能、可靠性|P0 / G1|T1 T4|通用|R4|
|[FT-ASG-05](../cases/05-pool-media.md#ft-asg-05)|重复分配同一卷|功能、可靠性|P1 / G1|T1|通用|R1|
|[FT-ASG-10](../cases/05-pool-media.md#ft-asg-10)|新成员业务可用|功能、可靠性|P1 / G1|T1 T4|通用|R4|
|[FT-ASG-13](../cases/05-pool-media.md#ft-asg-13)|解绑后重新分配|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-ASG-14](../cases/05-pool-media.md#ft-asg-14)|跨逻辑库隔离|功能、可靠性|P0 / G1|T1|通用|R1|
|[FT-ASG-15](../cases/05-pool-media.md#ft-asg-15)|入池时客户端退出|功能、可靠性|P1 / G2|T1 T4|通用|R4|
|[FT-ASG-17](../cases/05-pool-media.md#ft-asg-17)|无已发布文件但存在未决依赖时解绑|功能、可靠性|P0 / G1|T1|通用|R1|
|[FT-FMT-02](../cases/05-pool-media.md#ft-fmt-02)|初始化后的卷身份|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-03](../cases/05-pool-media.md#ft-fmt-03)|初始化后的首次读写|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-05](../cases/05-pool-media.md#ft-fmt-05)|已有数据默认保护|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-06](../cases/05-pool-media.md#ft-fmt-06)|写保护介质|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-07](../cases/05-pool-media.md#ft-fmt-07)|已分池介质保护|功能、可靠性|P0 / G1|T1 T2|通用|R4|
|[FT-FMT-08](../cases/05-pool-media.md#ft-fmt-08)|原请求幂等|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-10](../cases/05-pool-media.md#ft-fmt-10)|初始化客户端退出|功能、可靠性|P0 / G1|T2 T4|通用|R4|
|[FT-FMT-12](../cases/05-pool-media.md#ft-fmt-12)|显式重新格式化|功能、可靠性|P1 / G2|T2 T4|通用|R4|
|[FT-FMT-14](../cases/05-pool-media.md#ft-fmt-14)|追加模式格式化许可|功能、可靠性|P1 / G2|T2 T4|通用|R4|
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
|[HA-FMT-10](../cases/05-pool-media.md#ha-fmt-10)|格式化切换期间独立驱动连续读|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)|初始化已预约未发令时切换执行权|可靠性、并发|P0 / G1|T2 T4|通用|R4|
|[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)|离线卷移至独占 I/E 再归位|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-MOVE-03](../cases/06-media-movement.md#ft-move-03)|已装载卷的出库顺序|功能、可靠性|P0 / G1|T2 T4|通用|R3|
|[FT-MOVE-04](../cases/06-media-movement.md#ft-move-04)|按原请求重试已完成的搬带，验证不重复移动|功能、可靠性|P1 / G2|T2 T4|通用|R3|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)|在线已分池卷出库保护|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-MOVE-05](../cases/06-media-movement.md#ft-move-05)|共享 I/E 网关的库存查询|功能、可靠性|P1 / G2|T1 T4|通用|R3|
|[FT-EXP-01](../cases/06-media-movement.md#ft-exp-01)|未分池卷出库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-05](../cases/06-media-movement.md#ft-exp-05)|写入在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-06](../cases/06-media-movement.md#ft-exp-06)|读取在途保护|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-07](../cases/06-media-movement.md#ft-exp-07)|批量出库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-EXP-08](../cases/06-media-movement.md#ft-exp-08)|目标槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-EXP-09](../cases/06-media-movement.md#ft-exp-09)|共享 I/E 批次部分完成与原批续排|功能、可靠性|P1 / G1|T2 T4|受控共享槽|R3|
|[HA-IE-10](../cases/06-media-movement.md#ha-ie-10)|共享 I/E 批次提交未知后继续原队列|可靠性|P1 / G1|T1 T2|受控共享槽|R3|
|[FT-EXP-10](../cases/06-media-movement.md#ft-exp-10)|出库后的目录与归属|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-11](../cases/06-media-movement.md#ft-exp-11)|出库期间访问|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-EXP-12](../cases/06-media-movement.md#ft-exp-12)|人工取走后盘点|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-IEFLOW-01](../cases/06-media-movement.md#ft-ieflow-01)|取空复核与授权撤销|功能、可靠性|P1 / G2|T2 T4|共享槽|R3|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02)|纯机械共享槽禁止越权操作|功能、可靠性|P0 / G1|T1 T2|共享槽|R3|
|[FT-INB-01](../cases/06-media-movement.md#ft-inb-01)|新空白卷入库|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-02](../cases/06-media-movement.md#ft-inb-02)|原卷取走后重新放入|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-03](../cases/06-media-movement.md#ft-inb-03)|重新上线与复读|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-05](../cases/06-media-movement.md#ft-inb-05)|多盘入库|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-06](../cases/06-media-movement.md#ft-inb-06)|存储槽不足|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-07](../cases/06-media-movement.md#ft-inb-07)|重复条码|功能、可靠性|P0 / G1|T1 T2|独占槽|R3|
|[FT-INB-08](../cases/06-media-movement.md#ft-inb-08)|条码不可读|功能、可靠性|P1 / G2|T1 T2|独占槽|R3|
|[FT-INB-09](../cases/06-media-movement.md#ft-inb-09)|同条码异卷|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-10](../cases/06-media-movement.md#ft-inb-10)|原 home 已占用|功能、可靠性|P0 / G1|T2 T4|独占槽|R3|
|[FT-INB-12](../cases/06-media-movement.md#ft-inb-12)|接收期间客户端退出|功能、可靠性|P1 / G2|T2 T4|独占槽|R3|
|[FT-INB-13](../cases/06-media-movement.md#ft-inb-13)|入库后的资源隔离|功能、可靠性|P0 / G1|T1 T3|独占槽|R3|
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
|[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|共享 I/E · 预约后失权|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|共享 I/E · MOVE 回执未知|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)|共享 I/E · 等槽换主|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)|共享 I/E · 门周期中断|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|共享 I/E · 服务重启|可靠性、共享槽|P0 / G3|T2 T4|共享槽|R3|
|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|共享 I/E · 在位代次变化|可靠性、共享槽|P0 / G3|T2 T4|受控共享槽|R3|
|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03)|布局提交前盘点代次已变|可靠性、恢复|P1 / G2|T1 T2|共享槽|R1|
|[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)|搬带中 88h 主机超时的原节点复核|可靠性|P0 / G2|T2 T4|通用|R3|
|[HA-CHG-21](../cases/06-media-movement.md#ha-chg-21)|无关 NVMe 事件与未知设备变化的执行权边界|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|出库在途遇到文件访问与执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|独占槽|R3|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|可靠性、业务恢复|P0 / G0|T2 T3|通用|R2|
|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)|部分正文落带后失权|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|可靠性、异常|P0 / G1|T2 T3 T4|通用|R2|
|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04)|持久已证而发布提交结果未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07)|重启时保护延迟正文及索引欠账|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|归档受理的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)|读取中 Owner 崩溃|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-02](../cases/07-archive-read.md#ha-read-02)|读取中 FC 断开|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-READ-03](../cases/07-archive-read.md#ha-read-03)|已装载磁带 Owner 切换|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-05](../cases/07-archive-read.md#ha-read-05)|Drive 1 读取故障|可靠性、业务恢复|P1 / G2|T2 T3|双驱及以上|R2|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[HA-READ-07](../cases/07-archive-read.md#ha-read-07)|同版本续读|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-09](../cases/07-archive-read.md#ha-read-09)|续读前换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R3|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-15](../cases/07-archive-read.md#ha-read-15)|下载客户端主动断开|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-16](../cases/07-archive-read.md#ha-read-16)|读取中同名对象换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-17](../cases/07-archive-read.md#ha-read-17)|活动队列唤醒丢失|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-READ-18](../cases/07-archive-read.md#ha-read-18)|换主后连续读取锚点失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|原版本冷读的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|通用|R2|
|[HA-REN-01](../cases/07-archive-read.md#ha-ren-01)|跨卷子树改名与接管|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|子树改名的分阶段恢复|可靠性、时序|P0 / G2|T2|通用|R1|
|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01)|接收请求时崩溃|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06)|同步索引旧路径的 S4 完成而 FDB 未发布|可靠性、兼容|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|发布后丢失应答的原操作核验|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|客户端确认成功后断电|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)|Owner 网络隔离但 FC 正常|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R2|
|[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10)|Drive 1 写入中断|可靠性、异常|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11)|服务端接管原写入与客户端重提边界|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)|Owner 切换期间 FDB 不可用|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|共享批次回执未知|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)|写入期间仅 FDB 中断|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17)|覆盖发布前写执行者失效|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18)|删除提交期间执行者切换|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19)|覆盖后查询首次上传回执|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20)|并发上传期间写执行者切换|可靠性、并发|P0 / G1|T2 T3|通用|R2|
|[FT-FILE-09](../cases/07-archive-read.md#ft-file-09)|普通批次目录归并的并发上限与失败排空|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-10](../cases/07-archive-read.md#ft-file-10)|同一改名任务的并发清单捕获与旧游标恢复|功能、并发、可靠性|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-11](../cases/07-archive-read.md#ft-file-11)|单传输批缓冲与设备换代时的模式复核|功能、可靠性、边界|P0 / G1|T0 T2 T4|通用|R2|
|[FT-RANGE-03](../cases/07-archive-read.md#ft-range-03)|接收额度、同段竞争和最早缺口推进|功能|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|段断流前后不同的重传资格|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)|冷接管只续写已证前缀之后的区间|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|缺冷续传证据时保持冻结|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|会话取消、到期与最终提交竞争|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)|分页成员写组的封存与原组回执|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|未封存原组只读复核与独立任务推进|可靠性|P0 / G2|T2 T3|通用|R2|
|[FT-S3-18](../cases/08-s3.md#ft-s3-18)|条件删除及重复删除|功能、可靠性|P1 / G1|T1 T3|通用|R2|
|[HA-READ-13](../cases/08-s3.md#ha-read-13)|跨 2 MiB 摘要块的单区间读取|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-14](../cases/08-s3.md#ha-read-14)|执行端切换后按原 ETag 复核 Range 边界|可靠性、边界|P0 / G1|T2 T3 T4|通用|R2|
|[HA-S3-01](../cases/08-s3.md#ha-s3-01)|入口切换后的节点额度与在途请求|可靠性、业务恢复|P1 / G2|T2|通用|R1|
|[FT-S3-31](../cases/08-s3.md#ft-s3-31)|双后继提前发送前缀与末帧保护|功能、可靠性、并发|P0 / G1|T2|通用|R2|
|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02)|退役空池与首次写竞争|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03)|同名新池不继承退役桶|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-UP-02](../cases/08-s3.md#ha-up-02)|声明长度未收齐时保护旧版本|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-UP-03](../cases/08-s3.md#ha-up-03)|失败上传退出与同键重试隔离|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[HA-HTTP-01](../cases/08-s3.md#ha-http-01)|条件 PUT 受理后入口退出|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-02](../cases/08-s3.md#ha-http-02)|PUT 正文已执行未确认|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-HTTP-03](../cases/08-s3.md#ha-http-03)|发布前条件覆盖与改名竞争|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-04](../cases/08-s3.md#ha-http-04)|条件覆盖已发布但 HTTP 断开|可靠性、恢复|P0 / G2|T1 T3|通用|R2|
|[HA-HTTP-05](../cases/08-s3.md#ha-http-05)|删除结果未知后同名重建|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-HTTP-06](../cases/08-s3.md#ha-http-06)|RenameObject 成功响应丢失|可靠性、恢复|P0 / G2|T1 T2|通用|R2|
|[HA-STREAM-01](../cases/08-s3.md#ha-stream-01)|末帧交付前客户端断开|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02)|末块已读但结果丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|无显式操作号的 S3 PUT 结果未知后的原操作核实与条件重提交|可靠性、时序|P0 / G2|T2 T3 T4|通用|R3|
|[HA-S3-03](../cases/08-s3.md#ha-s3-03)|带操作号 PUT 的未决及响应丢失恢复|可靠性|P0 / G2|T2 T3 T4|通用|R3|
|[FT-S3-34](../cases/08-s3.md#ft-s3-34)|普通 PUT 排队与带操作号请求限流分流|功能|P0 / G2|T2 T3|通用|R2|
|[HA-FUSE-01](../cases/09-fuse.md#ha-fuse-01)|挂载端未决写与改名恢复|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02)|flush 受理时断网|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|fsync 等待时执行端失权|可靠性、恢复|P0 / G2|T2 T3 T4|通用|R2|
|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|设备已写但同步证明未返回|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)|fsync 成功回执丢失|可靠性、恢复|P0 / G2|T2 T3|通用|R2|
|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01)|旧挂载恢复晚于新版本提交|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02)|rename 受理后挂载端退出|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03)|rename 成功未送达后重挂|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04)|多写句柄之一延迟关闭|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[FT-EE-05](../cases/10-ltfs.md#ft-ee-05)|同卷重复扫描与旧索引|功能、可靠性|P0 / G1|T1 T4|外部互通|R3|
|[FT-IDX-03](../cases/10-ltfs.md#ft-idx-03)|同步后重复释放|功能、可靠性|P0 / G1|T1 T4|通用|R3|
|[HA-IDX-01](../cases/10-ltfs.md#ha-idx-01)|DP Full 完成而 IP Full 失败|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|可靠性、异常|P0 / G1|T2 T4|通用|R2|
|[HA-IDX-03](../cases/10-ltfs.md#ha-idx-03)|整库多卷同步中取消与失权|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R2|
|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|显式磁带同步的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|通用|R2|
|[FT-IDX-09](../cases/10-ltfs.md#ft-idx-09)|完整读后首次追加的标签复用边界|功能、可靠性|P0 / G1|T2 T4|通用|R2|
|[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|多批归档后索引追平期间连续重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-READ-08](../cases/11-replication.md#ha-read-08)|同一物理库内的双副本读回|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-REP-01](../cases/11-replication.md#ha-rep-01)|快成员已持久而慢成员失权|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-02](../cases/11-replication.md#ha-rep-02)|成员回执未知与取消竞争|可靠性、异常、并发|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|可靠性、业务恢复|P0 / G1|T3 T4|跨物理库|R3|
|[HA-REP-04](../cases/11-replication.md#ha-rep-04)|跨节点转发与慢成员恢复|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|多副本父请求的分阶段恢复|可靠性、时序|P0 / G2|T2 T3 T4|双驱及以上|R2|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|目标成员已预约、首个正文 WRITE 前失联|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|补提交途中再次失去原故障库|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|双库成员失权与父发布前后切换|可靠性、时序|P0 / G2|T2 T3 T4|跨物理库|R3|
|[FT-DUAL-09](../cases/11-replication.md#ft-dual-09)|单库交还 EE 期间另一库独立业务与父池保护|功能、可靠性|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-SREP-01](../cases/11-replication.md#ha-srep-01)|单驱首份落带后服务中断，恢复第二份归档|可靠性、故障恢复|P0 / G2|T2 T3|仅单驱|R3|
|[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|第二份副本写入期间驱动执行权切换|可靠性、故障恢复|P0 / G2|T2 T3 T4|仅单驱|R3|
|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|一库自动换卷时另一库成员失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-REC-01](../cases/12-capacity-reclaim.md#ha-rec-01)|目的持久后迁移回执丢失|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-02](../cases/12-capacity-reclaim.md#ha-rec-02)|最终初始化前切换|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-03](../cases/12-capacity-reclaim.md#ha-rec-03)|回收最终 FORMAT 结果未知|可靠性、异常|P0 / G1|T2 T4|双驱及以上|R4|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|可靠性、边界|P1 / G2|T1 T2 T4|双驱及以上|R4|
|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|迁移与源卷回收的分阶段恢复|可靠性、时序|P0 / G2|T2 T4|双驱及以上|R4|
|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01)|长链断点时接管保留源卷|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02)|退休源引用前跨域增加引用|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R4|
|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01)|子上传已提交未收到响应|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02)|两个执行者竞争第三个后继|可靠性、恢复|P0 / G2|T1 T2|双驱及以上|R1|
|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|自动换卷预约后执行者失权|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|写满后备用卷装载失败|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|A 写入提交与 B 退出跨越卸载决策点|功能、并发、恢复|P0 / G1|T2 T3 T4|仅单驱|R3|
|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|相邻后继的数量、布局复用与短记录回退|功能、可靠性、并发|P0 / G1|T2 T4|通用|R2|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[HA-QUEUE-01](../cases/13-scheduling.md#ha-queue-01)|预约后超时与队列唤醒竞争|可靠性、恢复|P1 / G2|T2|通用|R2|
|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|卸载已完成但位置回执丢失|可靠性、恢复|P1 / G2|T2 T3|仅单驱|R3|
|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03)|队列准入提交后通知丢失|可靠性、恢复|P1 / G2|T1 T2|通用|R2|
|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04)|重启后迟到唤醒与新一轮释放|可靠性、恢复|P1 / G2|T2 T3|通用|R2|
|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|双驱多池排队期间单驱故障降级|可靠性、故障恢复|P0 / G2|T2 T3 T4|双驱及以上|R3|
|[HA-SEQ-02](../cases/13-scheduling.md#ha-seq-02)|冷读入口进程异常退出后等待租期收尾|可靠性、故障恢复|P0 / G2|T1 T2 T3|仅单驱|R3|
|[HA-PHY-01](../cases/14-ha-fencing.md#ha-phy-01)|机房与业务隔离|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-02](../cases/14-ha-fencing.md#ha-phy-02)|逐路径对应实物|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-03](../cases/14-ha-fencing.md#ha-phy-03)|库存与介质清单|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-04](../cases/14-ha-fencing.md#ha-phy-04)|逐设备执行权|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-05](../cases/14-ha-fencing.md#ha-phy-05)|实带基准读|可靠性、围栏与接管|P0 / G0|T4|通用|R2|
|[HA-PHY-06](../cases/14-ha-fencing.md#ha-phy-06)|受管写入与冷读|可靠性、围栏与接管|P0 / G0|T4|通用|R3|
|[HA-PHY-07](../cases/14-ha-fencing.md#ha-phy-07)|双驱并行与故障域|可靠性、并发|P0 / G1|T4|双驱及以上|R2|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-RAFT-02](../cases/14-ha-fencing.md#ha-raft-02)|Leader 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-03](../cases/14-ha-fencing.md#ha-raft-03)|Leader 主机断电|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-04](../cases/14-ha-fencing.md#ha-raft-04)|Leader 网络隔离|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-05](../cases/14-ha-fencing.md#ha-raft-05)|单 Follower 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|可靠性、异常|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-07](../cases/14-ha-fencing.md#ha-raft-07)|多数派恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-08](../cases/14-ha-fencing.md#ha-raft-08)|旧 Leader 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-13](../cases/14-ha-fencing.md#ha-raft-13)|连续 Leader 切换|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R1|
|[HA-RAFT-14](../cases/14-ha-fencing.md#ha-raft-14)|区分再均衡与误迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|可靠性、围栏与接管|P0 / G1|T2 T3 T4|通用|R3|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|
|[HA-VIP-02](../cases/14-ha-fencing.md#ha-vip-02)|VIP 正常迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-03](../cases/14-ha-fencing.md#ha-vip-03)|Holder 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-04](../cases/14-ha-fencing.md#ha-vip-04)|旧端失联期间的 VIP 互斥|可靠性、并发|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-05](../cases/14-ha-fencing.md#ha-vip-05)|VIP 网卡断开|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R3|
|[HA-VIP-06](../cases/14-ha-fencing.md#ha-vip-06)|VIP 网卡恢复|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-07](../cases/14-ha-fencing.md#ha-vip-07)|VIP 进程暂停|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-08](../cases/14-ha-fencing.md#ha-vip-08)|暂停进程恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-11](../cases/14-ha-fencing.md#ha-vip-11)|ARP 缓存未刷新|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-12](../cases/14-ha-fencing.md#ha-vip-12)|单 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R0|
|[HA-VIP-13](../cases/14-ha-fencing.md#ha-vip-13)|全部 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14)|旧 Holder 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|
|[HA-PR-02](../cases/14-ha-fencing.md#ha-pr-02)|旧 Owner 保留 PR|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-18](../cases/14-ha-fencing.md#ha-pr-18)|交还应答丢失|可靠性、异常|P0 / G1|T2 T4|通用|R3|
|[HA-COM-01](../cases/14-ha-fencing.md#ha-com-01)|所有角色集中节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-02](../cases/14-ha-fencing.md#ha-com-02)|VIP 与 Leader 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-03](../cases/14-ha-fencing.md#ha-com-03)|Leader 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-04](../cases/14-ha-fencing.md#ha-com-04)|VIP 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R3|
|[HA-COM-05](../cases/14-ha-fencing.md#ha-com-05)|双 Drive 同一非 Leader 节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R0|
|[HA-COM-12](../cases/14-ha-fencing.md#ha-com-12)|仅剩一个节点可访问全部设备|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-13](../cases/14-ha-fencing.md#ha-com-13)|少数派持有 VIP、Drive、Changer|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-14](../cases/14-ha-fencing.md#ha-com-14)|多数派无 FC 路径|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-16](../cases/14-ha-fencing.md#ha-com-16)|FDB 不可用且 Owner 故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-18](../cases/14-ha-fencing.md#ha-com-18)|连续两次节点故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-21](../cases/14-ha-fencing.md#ha-com-21)|切换后的连续业务验证|可靠性、围栏与接管|P1 / G3|T2 T3|通用|R1|
|[HA-SLO-01](../cases/14-ha-fencing.md#ha-slo-01)|按故障域度量业务恢复|可靠性、围栏与接管|P1 / G2|T2|通用|R0|
|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01)|第二次接管期间第一任恢复|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02)|设备完成未确认再失去 FDB|可靠性、恢复|P0 / G3|T2 T3|通用|R3|
|[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|VIP 已切换而 PR 尚未取得|可靠性、恢复|P0 / G3|T2 T3 T4|通用|R3|
|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04)|原发布暂停后目标空间告急|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05)|重连重试与旧结果乱序|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|可靠性、恢复|P0 / G3|T2 T3|通用|R2|
|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01)|隔离恢复 FDB 备份|可靠性、业务恢复|P0 / G3|T2|通用|R1|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|可靠性、异常|P0 / G3|T1 T2 T4|通用|R3|
|[HA-DR-03](../cases/15-fdb-recovery.md#ha-dr-03)|从在线备份到隔离空库恢复|可靠性、业务恢复|P0 / G3|T2 T3|通用|R1|
|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03)|旧恢复轮次迟到核验|可靠性、恢复|P0 / G3|T1 T2|通用|R1|
|[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02)|读许可续验时服务失联|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03)|归档意图已落盘后准入超时|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04)|持久后发布事务持续冲突|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05)|发布事务结果未知并跨节点查询|可靠性、恢复|P0 / G2|T1 T2|通用|R1|
|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06)|FDB 恢复后并发唤醒多任务|可靠性、恢复|P0 / G2|T2 T3|通用|R1|
|[HA-DR-04](../cases/15-fdb-recovery.md#ha-dr-04)|正文已发布但索引未追平时恢复目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-05](../cases/15-fdb-recovery.md#ha-dr-05)|仅一份已持久时恢复双副本目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-06](../cases/15-fdb-recovery.md#ha-dr-06)|整库交还中途恢复旧目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-07](../cases/15-fdb-recovery.md#ha-dr-07)|共享 I/E 交接中恢复管理域和原认领|可靠性、故障恢复|P0 / G2|T1 T2 T3|受控共享槽|R2|
|[FT-TASK-01](../cases/16-task-recovery.md#ft-task-01)|按完整任务 ID 核对列表、详情与终态|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-TASK-02](../cases/16-task-recovery.md#ft-task-02)|取消尚未开始迁移的双驱回收任务|功能、可靠性|P0 / G1|T1|双驱及以上|R1|
|[HA-SEQ-01](../cases/16-task-recovery.md#ha-seq-01)|旧执行者恢复与原响应迟到的顺序|可靠性、时序|P0 / G1|T2|通用|R0|
|[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01)|命令发出后取消与迟到完成|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|可靠性、并发|P0 / G1|T1 T2|跨物理库|R1|
|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01)|同库持锁执行端崩溃时竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02)|旧释放回调与后继占用竞争|可靠性、恢复|P0 / G2|T1 T2|跨物理库|R1|
|[FT-EVT-01](../cases/17-observability.md#ft-evt-01)|真实管理事件与类型过滤|功能、可靠性|P1 / G1|T1|通用|R1|
|[FT-EVT-03](../cases/17-observability.md#ft-evt-03)|同名消费者重建隔离|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-EVT-04](../cases/17-observability.md#ft-evt-04)|七类真实事件与陈旧观测|功能、可靠性|P1 / G2|T1|通用|R1|
|[FT-EVT-05](../cases/17-observability.md#ft-evt-05)|注入幂等与业务通知原子提交|功能、可靠性|P1 / G2|T1|通用|R1|
|[HA-EVT-01](../cases/17-observability.md#ha-evt-01)|订阅断流、过滤空批与缺口保护|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01)|消费者积压后断流|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03)|重连后旧批迟到 ACK|可靠性、恢复|P1 / G2|T1 T2|通用|R1|
|[HA-EVENT-01](../cases/17-observability.md#ha-event-01)|注入提交结果未知|可靠性、恢复|P1 / G1|T1 T2|通用|R1|
|[END-03](../cases/20-endurance.md#end-03)|切换恢复后的孤儿任务与迟到响应|长稳、性能、可靠性|P1 / G3|T2|通用|R2|
