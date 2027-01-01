# 参数与时点覆盖

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

主场景 749 个，必要层组合 1437 个。已显式列名的 40 个主场景共 156 个参数分支。明确 M 时点 227 个（按编号与时点去重）。未拆分的步骤不推算为单分支。层、参数、时点不作笛卡尔积，实际轮次按环境与计划登记。

|编号|业务|必要层|时点|逐项判定的参数分支|
|---|---|---|---|---|
|[HA-HOF-02](../cases/02-library-lifecycle.md#ha-hof-02)|部分设备已释放时执行节点退出|T2 T4|M3|见步骤|
|[HA-HOF-05](../cases/02-library-lifecycle.md#ha-hof-05)|重新取得期间执行节点退出|T2 T4|M3|见步骤|
|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)|多驱交还封存后回执迟到|T2 T4|M7|见步骤|
|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|整库交还的分阶段恢复|T2 T4|M1 M2 M4 M5|见步骤|
|[HA-ONB-01](../cases/02-library-lifecycle.md#ha-onb-01)|受理节点退出后跨节点查询|T1 T4|M1|见步骤|
|[HA-ONB-03](../cases/02-library-lifecycle.md#ha-onb-03)|意图已落盘时执行服务中断|T2|M1|见步骤|
|[HA-ONB-04](../cases/02-library-lifecycle.md#ha-onb-04)|纳管响应丢失后找回原结果|T1 T4|M6|见步骤|
|[HA-HOF-11](../cases/02-library-lifecycle.md#ha-hof-11)|已封存交还轮接任只读核实原证明|T2 T4|M7|见步骤|
|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)|资源修订竞争与应答丢失|T2|M6|见步骤|
|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02)|受理后划拨者退出|T1 T2|M1|见步骤|
|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03)|解绑准入与新预约竞争|T1 T2|M2|见步骤|
|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04)|旧修订回调晚于二次分配|T1 T2|M7|见步骤|
|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)|移动成功但响应丢失|T2 T4|M4|见步骤|
|[HA-CHG-05](../cases/04-drive-changer.md#ha-chg-05)|装带后 FDB 未提交|T2 T4|M5|见步骤|
|[HA-CHG-09](../cases/04-drive-changer.md#ha-chg-09)|Drive 已释放但移动未完成|T2 T4|M3|见步骤|
|[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)|搬带回执丢失且库存不可读|T2 T4|M4|见步骤|
|[HA-DRV-07](../cases/04-drive-changer.md#ha-drv-07)|旧 Owner 恢复|T2 T4|M7|见步骤|
|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|装载与归槽的分阶段恢复|T2 T4|M1 M2 M6 M7|见步骤|
|[FT-POOL-10](../cases/05-pool-media.md#ft-pool-10)|介质过滤与容量告警策略边界|T0 T1|无|介质过滤与取消<br>告警开关<br>-1<br>0<br>32767<br>32768<br>非法介质与混合提交|
|[HA-ASG-01](../cases/05-pool-media.md#ha-asg-01)|分配磁带到存储池 · 受理后尚未执行|T2|M1|见步骤|
|[HA-ASG-02](../cases/05-pool-media.md#ha-asg-02)|分配磁带到存储池 · 设备命令在途时执行权切换|T2 T4|M3|见步骤|
|[HA-ASG-03](../cases/05-pool-media.md#ha-asg-03)|分配磁带到存储池 · 设备已执行但结果未确认|T2 T4|M4|见步骤|
|[HA-ASG-04](../cases/05-pool-media.md#ha-asg-04)|分配磁带到存储池 · 物理结果已确认但业务尚未发布|T2 T4|M5|见步骤|
|[HA-ASG-05](../cases/05-pool-media.md#ha-asg-05)|分配磁带到存储池 · 业务已发布但客户端未收到结果|T2|M6|见步骤|
|[HA-ASG-06](../cases/05-pool-media.md#ha-asg-06)|分配磁带到存储池 · 旧执行者恢复|T2 T4|M7|见步骤|
|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)|入池已预约未发令时切换执行权|T1 T2 T4|M2|见步骤|
|[HA-FMT-01](../cases/05-pool-media.md#ha-fmt-01)|磁带初始化与 FORMAT · 受理后尚未执行|T2|M1|见步骤|
|[HA-FMT-02](../cases/05-pool-media.md#ha-fmt-02)|磁带初始化与 FORMAT · 设备命令在途时执行权切换|T2 T3 T4|M3|见步骤|
|[HA-FMT-03](../cases/05-pool-media.md#ha-fmt-03)|磁带初始化与 FORMAT · 设备已执行但结果未确认|T2 T3 T4|M4|见步骤|
|[HA-FMT-04](../cases/05-pool-media.md#ha-fmt-04)|磁带初始化与 FORMAT · 物理结果已确认但业务尚未发布|T2 T4|M5|见步骤|
|[HA-FMT-05](../cases/05-pool-media.md#ha-fmt-05)|磁带初始化与 FORMAT · 业务已发布但客户端未收到结果|T2|M6|见步骤|
|[HA-FMT-06](../cases/05-pool-media.md#ha-fmt-06)|磁带初始化与 FORMAT · 旧执行者恢复|T2 T4|M7|见步骤|
|[HA-FMT-07](../cases/05-pool-media.md#ha-fmt-07)|FORMAT 发出后执行进程崩溃|T2 T4|M3|见步骤|
|[HA-FMT-08](../cases/05-pool-media.md#ha-fmt-08)|暂停跨任期与迟到返回|T2 T4|M3 M7|见步骤|
|[HA-FMT-09](../cases/05-pool-media.md#ha-fmt-09)|控制网络隔离但 FC 可达|T2 T4|M3|见步骤|
|[HA-FMT-10](../cases/05-pool-media.md#ha-fmt-10)|格式化切换期间独立驱动连续读|T2 T4|M3|见步骤|
|[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)|初始化已预约未发令时切换执行权|T2 T4|M2|见步骤|
|[HA-IE-10](../cases/06-media-movement.md#ha-ie-10)|共享 I/E 批次提交未知后继续原队列|T1 T2|M6|见步骤|
|[FT-IEFLOW-03](../cases/06-media-movement.md#ft-ieflow-03)|物理库共享槽总量边界|T0 T1|无|0 槽<br>256 槽<br>257 槽|
|[HA-EXP-01](../cases/06-media-movement.md#ha-exp-01)|独占 I/E 出库 · 受理后尚未执行|T2|M1|见步骤|
|[HA-EXP-02](../cases/06-media-movement.md#ha-exp-02)|独占 I/E 出库 · 设备命令在途时执行权切换|T2 T4|M3|见步骤|
|[HA-EXP-03](../cases/06-media-movement.md#ha-exp-03)|独占 I/E 出库 · 设备已执行但结果未确认|T2 T4|M4|见步骤|
|[HA-EXP-04](../cases/06-media-movement.md#ha-exp-04)|独占 I/E 出库 · 物理结果已确认但业务尚未发布|T2 T4|M5|见步骤|
|[HA-EXP-05](../cases/06-media-movement.md#ha-exp-05)|独占 I/E 出库 · 业务已发布但客户端未收到结果|T2|M6|见步骤|
|[HA-EXP-06](../cases/06-media-movement.md#ha-exp-06)|独占 I/E 出库 · 旧执行者恢复|T2 T4|M7|见步骤|
|[HA-EXP-07](../cases/06-media-movement.md#ha-exp-07)|出库已预约未发令时切换执行权|T2 T4|M2|见步骤|
|[HA-INB-01](../cases/06-media-movement.md#ha-inb-01)|独占 I/E 原卷入库 · 受理后尚未执行|T2|M1|见步骤|
|[HA-INB-02](../cases/06-media-movement.md#ha-inb-02)|独占 I/E 原卷入库 · 设备命令在途时执行权切换|T2 T4|M3|见步骤|
|[HA-INB-03](../cases/06-media-movement.md#ha-inb-03)|独占 I/E 原卷入库 · 设备已执行但结果未确认|T2 T4|M4|见步骤|
|[HA-INB-04](../cases/06-media-movement.md#ha-inb-04)|独占 I/E 原卷入库 · 物理结果已确认但业务尚未发布|T2 T4|M5|见步骤|
|[HA-INB-05](../cases/06-media-movement.md#ha-inb-05)|独占 I/E 原卷入库 · 业务已发布但客户端未收到结果|T2|M6|见步骤|
|[HA-INB-06](../cases/06-media-movement.md#ha-inb-06)|独占 I/E 原卷入库 · 旧执行者恢复|T2 T4|M7|见步骤|
|[HA-INB-07](../cases/06-media-movement.md#ha-inb-07)|入库已预约未发令时切换执行权|T2 T4|M2|见步骤|
|[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|共享 I/E · 预约后失权|T2 T4|M2|见步骤|
|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|共享 I/E · MOVE 回执未知|T2 T4|M4|见步骤|
|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)|共享 I/E · 等槽换主|T2 T4|M1|见步骤|
|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)|共享 I/E · 门周期中断|T2 T4|M3|见步骤|
|[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|共享 I/E · 服务重启|T2 T4|M1|见步骤|
|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|共享 I/E · 在位代次变化|T2 T4|M7|见步骤|
|[FT-SLOT-01](../cases/06-media-movement.md#ft-slot-01)|末页地址报告截断|T0 T1|无|在线刷新截断<br>离线登记截断|
|[FT-SLOT-02](../cases/06-media-movement.md#ft-slot-02)|同一 I/E 地址跨页重复|T0 T1|无|同地址同条码<br>同地址异条码|
|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03)|布局提交前盘点代次已变|T1 T2|M5|见步骤|
|[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)|搬带中 88h 主机超时的原节点复核|T2 T4|M3 M4|见步骤|
|[FT-EXP-14](../cases/06-media-movement.md#ft-exp-14)|归档或读取期间出库另一盘空闲磁带|T3 T4|无|同池写<br>同池读<br>跨池写<br>跨池读|
|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|出库在途遇到文件访问与执行权切换|T2 T3 T4|M3|见步骤|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|T2 T3|M2|见步骤|
|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)|部分正文落带后失权|T2 T3|M3|见步骤|
|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)|正文结束但持久性未知|T2 T3 T4|M4|见步骤|
|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04)|持久已证而发布提交结果未知|T2 T3|M5|见步骤|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)|发布成功后客户端断开|T2 T3|M6|见步骤|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|直写开始后断流与摘要不符|T2 T3|M3|见步骤|
|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07)|重启时保护延迟正文及索引欠账|T2 T3|M7|见步骤|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)|滚动写组封存与共享屏障恢复|T2 T3|M4|见步骤|
|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|归档受理的分阶段恢复|T2 T3 T4|M1|见步骤|
|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)|读取中 Owner 崩溃|T2 T3 T4|M3|见步骤|
|[HA-READ-02](../cases/07-archive-read.md#ha-read-02)|读取中 FC 断开|T2 T3 T4|M3|见步骤|
|[HA-READ-05](../cases/07-archive-read.md#ha-read-05)|Drive 1 读取故障|T2 T3|M3|见步骤|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|T2 T3 T4|M3|见步骤|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)|只断 FDB 读许可|T2 T3|M3|见步骤|
|[HA-READ-15](../cases/07-archive-read.md#ha-read-15)|下载客户端主动断开|T2 T3|M3|见步骤|
|[HA-READ-16](../cases/07-archive-read.md#ha-read-16)|读取中同名对象换版|T2 T3|M3|见步骤|
|[HA-READ-18](../cases/07-archive-read.md#ha-read-18)|换主后连续读取锚点失效|T2 T3|M3|见步骤|
|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|原版本冷读的分阶段恢复|T2 T3 T4|M1 M2 M4 M7|见步骤|
|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|子树改名的分阶段恢复|T2|M1 M2 M5 M6 M7|见步骤|
|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01)|接收请求时崩溃|T2 T3|M1|见步骤|
|[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06)|同步索引旧路径的 S4 完成而 FDB 未发布|T2 T3|M5|见步骤|
|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|发布后丢失应答的原操作核验|T2 T3|M6|见步骤|
|[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|客户端确认成功后断电|T2 T3 T4|M7|见步骤|
|[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)|Owner 网络隔离但 FC 正常|T2 T3 T4|M3|见步骤|
|[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10)|Drive 1 写入中断|T2 T3|M3|见步骤|
|[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11)|服务端接管原写入与客户端重提边界|T2 T3|M3|新 PUT 易失正文丢失<br>旧版已封存兼容恢复|
|[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)|Owner 切换期间 FDB 不可用|T2 T3|M3|见步骤|
|[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|共享批次回执未知|T2 T3|M4|见步骤|
|[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)|写入期间仅 FDB 中断|T2 T3|M3|见步骤|
|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17)|覆盖发布前写执行者失效|T2 T3|M5|见步骤|
|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18)|删除提交期间执行者切换|T2 T3|M6|见步骤|
|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19)|覆盖后查询首次上传回执|T2 T3|M6|见步骤|
|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20)|并发上传期间写执行者切换|T2 T3|M3|见步骤|
|[FT-FILE-10](../cases/07-archive-read.md#ft-file-10)|同一改名任务的并发清单捕获与旧游标恢复|T1 T2|M7|见步骤|
|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|段断流前后不同的重传资格|T2 T3|M1 M3|见步骤|
|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)|冷接管只续写已证前缀之后的区间|T2 T3|M4 M7|见步骤|
|[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|缺冷续传证据时保持冻结|T2 T3|M4 M7|见步骤|
|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|会话取消、到期与最终提交竞争|T2 T3|M2 M5 M6|见步骤|
|[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)|分页成员写组的封存与原组回执|T2 T3|M5 M7|见步骤|
|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|未封存原组只读复核与独立任务推进|T2 T3|M3 M4 M7|见步骤|
|[FT-S3-27](../cases/08-s3.md#ft-s3-27)|桶路由补录、退役与列举上限|T1|无|路由补录<br>退役<br>4096 桶<br>4097 桶|
|[HA-READ-14](../cases/08-s3.md#ha-read-14)|执行端切换后按原 ETag 复核 Range 边界|T2 T3 T4|M3|见步骤|
|[FT-S3-31](../cases/08-s3.md#ft-s3-31)|双后继提前发送前缀与末帧保护|T2|M3|见步骤|
|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02)|退役空池与首次写竞争|T1 T2|M1|见步骤|
|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03)|同名新池不继承退役桶|T1 T2|M7|见步骤|
|[FT-UP-01](../cases/08-s3.md#ft-up-01)|摘要头长度与多值冲突|T0 T1|无|少一字节<br>多一字节<br>重复冲突<br>合法对照|
|[HA-UP-02](../cases/08-s3.md#ha-up-02)|声明长度未收齐时保护旧版本|T1 T2|M1|见步骤|
|[HA-UP-03](../cases/08-s3.md#ha-up-03)|失败上传退出与同键重试隔离|T1 T2|M7|见步骤|
|[HA-HTTP-01](../cases/08-s3.md#ha-http-01)|条件 PUT 受理后入口退出|T1 T2|M1|见步骤|
|[HA-HTTP-02](../cases/08-s3.md#ha-http-02)|PUT 正文已执行未确认|T2 T3|M4|见步骤|
|[HA-HTTP-03](../cases/08-s3.md#ha-http-03)|发布前条件覆盖与改名竞争|T1 T2|M5|见步骤|
|[HA-HTTP-04](../cases/08-s3.md#ha-http-04)|条件覆盖已发布但 HTTP 断开|T1 T3|M6|见步骤|
|[HA-HTTP-05](../cases/08-s3.md#ha-http-05)|删除结果未知后同名重建|T1 T2|M6|见步骤|
|[HA-HTTP-06](../cases/08-s3.md#ha-http-06)|RenameObject 成功响应丢失|T1 T2|M6|见步骤|
|[HA-STREAM-01](../cases/08-s3.md#ha-stream-01)|末帧交付前客户端断开|T2 T3|M3|见步骤|
|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02)|末块已读但结果丢失|T2 T3|M4|见步骤|
|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|无显式操作号的 S3 PUT 结果未知后的原操作核实与条件重提交|T2 T3 T4|M1 M2 M3 M4 M5 M6 M7|见步骤|
|[HA-S3-03](../cases/08-s3.md#ha-s3-03)|带操作号 PUT 的未决及响应丢失恢复|T2 T3 T4|M4 M6|见步骤|
|[FT-S3-36](../cases/08-s3.md#ft-s3-36)|桶管理请求不得创建、删除或重配存储池|T1 T3|无|建桶<br>删桶<br>ACL<br>policy<br>versioning<br>notification|
|[FT-S3-37](../cases/08-s3.md#ft-s3-37)|批量删除、对象 ACL 和标签请求保护原对象|T1 T3|无|批量删除<br>写 ACL<br>写标签<br>删除标签|
|[FT-S3-38](../cases/08-s3.md#ft-s3-38)|带 ACL、标签或服务端加密要求的上传必须拒绝|T0 T1 T3|无|ACL<br>标签<br>服务端加密|
|[FT-S3-39](../cases/08-s3.md#ft-s3-39)|STANDARD 与不支持存储类别的对照|T0 T3|无|默认<br>STANDARD<br>GLACIER<br>自定义|
|[FT-S3-40](../cases/08-s3.md#ft-s3-40)|常用 SDK 默认上传与兼容配置对照|T3|无|默认低于分段阈值<br>默认超过分段阈值<br>兼容单次 PUT|
|[FT-S3-41](../cases/08-s3.md#ft-s3-41)|匿名 S3 对 Authorization 字段的处理|T3|无|匿名<br>带签名形式字段<br>签名形式字段但缺整件摘要|
|[FT-CACHE-03](../cases/09-fuse.md#ft-cache-03)|只读挂载与不可写缓存根|T2|无|只读挂载<br>缓存根不可写|
|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02)|flush 受理时断网|T2 T3|M1|见步骤|
|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|fsync 等待时执行端失权|T2 T3 T4|M3|见步骤|
|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|设备已写但同步证明未返回|T2 T3|M4|见步骤|
|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)|fsync 成功回执丢失|T2 T3|M6|见步骤|
|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01)|旧挂载恢复晚于新版本提交|T1 T2|M7|见步骤|
|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02)|rename 受理后挂载端退出|T1 T2|M1|见步骤|
|[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03)|rename 成功未送达后重挂|T1 T2|M6|见步骤|
|[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04)|多写句柄之一延迟关闭|T2 T3|M7|见步骤|
|[HA-IDX-01](../cases/10-ltfs.md#ha-idx-01)|DP Full 完成而 IP Full 失败|T2 T4|M3|见步骤|
|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|双区写完但屏障结果未知|T2 T4|M4|见步骤|
|[HA-IDX-03](../cases/10-ltfs.md#ha-idx-03)|整库多卷同步中取消与失权|T2 T4|M3|见步骤|
|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|显式磁带同步的分阶段恢复|T2 T4|M1 M2 M5 M6 M7|见步骤|
|[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|多批归档后索引追平期间连续重启|T2 T3 T4|M5|见步骤|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05)|同库单驱双副本串行归档与两侧读回（2+1 盘）|T1 T3 T4|无|原生归档<br>S3 归档|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)|多副本发布门槛|T2 T3|M3|见步骤|
|[HA-REP-01](../cases/11-replication.md#ha-rep-01)|快成员已持久而慢成员失权|T2 T3|M3|见步骤|
|[HA-REP-02](../cases/11-replication.md#ha-rep-02)|成员回执未知与取消竞争|T2 T3|M4|见步骤|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|T3 T4|连续观测|A 故障、B 健康<br>B 故障、A 健康|
|[HA-REP-04](../cases/11-replication.md#ha-rep-04)|跨节点转发与慢成员恢复|T2 T3|M3|见步骤|
|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|多副本父请求的分阶段恢复|T2 T3 T4|M1 M2 M5 M6 M7|见步骤|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|T2 T3 T4|连续观测|A 故障、B 健康<br>B 故障、A 健康|
|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|目标成员已预约、首个正文 WRITE 前失联|T2 T3 T4|M2|失联后恢复<br>发令前取消<br>接管后旧执行者恢复|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|补提交途中再次失去原故障库|T2 T3 T4|M7|A 故障、B 健康<br>B 故障、A 健康|
|[FT-DUAL-02](../cases/11-replication.md#ft-dual-02)|单文件一次归档至两库并按 A、B 独立读回|T1 T2 T3 T4|无|同节点<br>异节点|
|[FT-DUAL-06](../cases/11-replication.md#ft-dual-06)|双库改名与删除的目录及引用保护|T1 T3 T4|无|改名<br>删除|
|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|双库成员失权与父发布前后切换|T2 T3 T4|M3 M4 M5 M6|见步骤|
|[HA-SREP-01](../cases/11-replication.md#ha-srep-01)|单驱首份落带后服务中断，恢复第二份归档|T2 T3|M5|见步骤|
|[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|第二份副本写入期间驱动执行权切换|T2 T3 T4|M3|见步骤|
|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|一库自动换卷时另一库成员失权|T2 T3 T4|M3|见步骤|
|[FT-REC-09](../cases/12-capacity-reclaim.md#ft-rec-09)|长索引历史与跨域引用阻止销毁|T1 T2 T4|无|完整长链<br>断链<br>未核旧引用<br>异域引用<br>预算不足|
|[HA-REC-01](../cases/12-capacity-reclaim.md#ha-rec-01)|目的持久后迁移回执丢失|T2 T4|M4|见步骤|
|[HA-REC-02](../cases/12-capacity-reclaim.md#ha-rec-02)|最终初始化前切换|T2 T4|M2|见步骤|
|[HA-REC-03](../cases/12-capacity-reclaim.md#ha-rec-03)|回收最终 FORMAT 结果未知|T2 T4|M4|见步骤|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|T1 T2 T4|连续观测|第三后继<br>第四次拒绝<br>缺失谱系<br>取消结果未知<br>合法后继重新实读|
|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|迁移与源卷回收的分阶段恢复|T2 T4|M1 M3 M5 M6 M7|见步骤|
|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01)|长链断点时接管保留源卷|T1 T2|M7|63 代<br>64 代<br>65 代|
|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02)|退休源引用前跨域增加引用|T1 T2|M5|见步骤|
|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01)|子上传已提交未收到响应|T1 T2|M6|见步骤|
|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02)|两个执行者竞争第三个后继|T1 T2|M7|见步骤|
|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|自动换卷预约后执行者失权|T2 T3 T4|M2|见步骤|
|[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|写满后备用卷装载失败|T2 T3|M3|见步骤|
|[FT-SEQ-03](../cases/13-scheduling.md#ft-seq-03)|单驱等待期间 B 客户端退出|T1 T2 T3 T4|无|正常完成<br>主动取消<br>TCP 断开<br>进程退出|
|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|A 写入提交与 B 退出跨越卸载决策点|T2 T3 T4|M2 M3|见步骤|
|[FT-IO-09](../cases/13-scheduling.md#ft-io-09)|队首准入后的单次收集与 8/16 候选排序|T2 T4|无|8 候选<br>9 候选<br>16 候选<br>17 候选<br>延迟预算两侧<br>正常连续读|
|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|相邻后继的数量、布局复用与短记录回退|T2 T4|M3|见步骤|
|[HA-QUEUE-01](../cases/13-scheduling.md#ha-queue-01)|预约后超时与队列唤醒竞争|T2|M2|期限前<br>截止点<br>期限后|
|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|卸载已完成但位置回执丢失|T2 T3|M4|见步骤|
|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03)|队列准入提交后通知丢失|T1 T2|M6|见步骤|
|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04)|重启后迟到唤醒与新一轮释放|T2 T3|M7|见步骤|
|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|双驱多池排队期间单驱故障降级|T2 T3 T4|M3|见步骤|
|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14)|旧 Holder 恢复|T2 T3|M7|见步骤|
|[HA-PR-18](../cases/14-ha-fencing.md#ha-pr-18)|交还应答丢失|T2 T4|M6|见步骤|
|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01)|第二次接管期间第一任恢复|T2 T3|M7|见步骤|
|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02)|设备完成未确认再失去 FDB|T2 T3|M4|先恢复设备响应<br>先恢复共享目录|
|[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|VIP 已切换而 PR 尚未取得|T2 T3 T4|M3|见步骤|
|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04)|原发布暂停后目标空间告急|T2 T3|M5|见步骤|
|[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05)|重连重试与旧结果乱序|T2 T3|M7|见步骤|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|预约后节点失联叠加多数派丢失|T2 T3|M2|见步骤|
|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03)|旧恢复轮次迟到核验|T1 T2|M7|见步骤|
|[FT-BACK-02](../cases/15-fdb-recovery.md#ft-back-02)|增量备份缺段或顺序错误|T1 T2|无|增量缺段<br>标识错序<br>完整链|
|[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02)|读许可续验时服务失联|T2 T3|M3|见步骤|
|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03)|归档意图已落盘后准入超时|T1 T2|M1|见步骤|
|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04)|持久后发布事务持续冲突|T1 T2|M5|见步骤|
|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05)|发布事务结果未知并跨节点查询|T1 T2|M6|见步骤|
|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06)|FDB 恢复后并发唤醒多任务|T2 T3|M7|见步骤|
|[FT-TASK-03](../cases/16-task-recovery.md#ft-task-03)|管理任务列表分页与跨域游标|T1|无|100 条<br>请求 101<br>换库<br>换 namespace<br>换资源|
|[HA-SEQ-01](../cases/16-task-recovery.md#ha-seq-01)|旧执行者恢复与原响应迟到的顺序|T2|M7|见步骤|
|[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01)|命令发出后取消与迟到完成|T2|M3 M7|见步骤|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|T1 T2|连续观测|rescan→rescan<br>rescan→reclaim<br>rescan→unassign<br>rescan→set<br>reclaim→rescan<br>reclaim→reclaim<br>reclaim→unassign<br>reclaim→set<br>unassign→rescan<br>unassign→reclaim<br>unassign→unassign<br>unassign→set<br>set→rescan<br>set→reclaim<br>set→unassign<br>set→set|
|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01)|同库持锁执行端崩溃时竞争|T1 T2|M3|见步骤|
|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02)|旧释放回调与后继占用竞争|T1 T2|M7|见步骤|
|[FT-TASK-04](../cases/16-task-recovery.md#ft-task-04)|双驱回收在途取消与子任务结清|T2 T3 T4|无|源读在途<br>目标写在途<br>部分已迁移<br>子提交回执迟到<br>父任务已成功|
|[FT-EVT-05](../cases/17-observability.md#ft-evt-05)|注入幂等与业务通知原子提交|T1|无|8192 字节<br>8193 字节<br>原样重放<br>同 ID 异参<br>零 UUID<br>未知类型<br>非对象<br>真实事件写失败|
|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01)|消费者积压后断流|T1 T2|M6|见步骤|
|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03)|重连后旧批迟到 ACK|T1 T2|M7|见步骤|
|[HA-EVENT-01](../cases/17-observability.md#ha-event-01)|注入提交结果未知|T1 T2|M6|见步骤|
|[FT-EVENT-03](../cases/17-observability.md#ft-event-03)|多字节 JSON 与非法 UUID|T0 T1|无|8191<br>8192<br>8193<br>非法 UUID<br>UTF-8 截断|
|[PERF-CROSS-01](../cases/19-performance.md#perf-cross-01)|跨库双副本写吞吐与并行效率|T3 T4|无|单文件<br>多文件|
|[PERF-CROSS-02](../cases/19-performance.md#perf-cross-02)|跨库快慢成员互换与父发布等待|T3 T4|无|A 慢<br>B 慢<br>持续双库归档|
|[END-03](../cases/20-endurance.md#end-03)|切换恢复后的孤儿任务与迟到响应|T2|M3 M7|见步骤|
|[FT-SG-05](../cases/21-scsi-protocol.md#ft-sg-05)|身份与预留命令有符号残差|T0|无|负残差<br>零残差<br>正常短传<br>全残差<br>残差超长|
|[FT-BLOCK-02](../cases/21-scsi-protocol.md#ft-block-02)|固定块按块数计数|T0|无|零长度<br>整块<br>多块<br>非整块<br>块长为零|
|[FT-MAP-05](../cases/21-scsi-protocol.md#ft-map-05)|刷新失败使旧地址图失效|T0|无|页码<br>参数长度<br>描述符长度|
