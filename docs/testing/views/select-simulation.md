# 模拟注入或虚拟库可完成

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

共 206 个主场景。各行均为设计要求，不能直接计为已通过。 [分层说明](../operations/evidence.md) · [排期](../operations/environment.md)

T2 用隔离故障桩，T3 使用 HOLO/VTL 和集群。可在此完成本组断言，不能据此证明其他场景的机械、介质或性能指标。

## 集群与管理客户端 · 1 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01) 停机排空与撤址确认身份|G1 P0<br>R1 通用|连续观测|T2 · 连续观测 · 在退出屏障采集停机顺序、未决句柄和接任状态，验证安全排空<br>T3 · 连续观测 · 多进程停止与重新加入，核入口撤销、原回执和可服务时间线|

## 带库纳管与交还 · 11 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-HOF-07](../cases/02-library-lifecycle.md#ft-hof-07) 交还后保留目录及历史|G1 P0<br>R3 通用|无|T1 · 比对释放前后池、卷引用和历史 ID<br>T3 · 虚拟库交还后跨节点回查，原版本和目录未重建|
|[FT-HOF-08](../cases/02-library-lifecycle.md#ft-hof-08) 相同交还操作幂等重放|G2 P1<br>R3 通用|无|T1 · 相同释放身份只对应一份回执<br>T2 · 重放已完成交还，PR 和同步调用不重复|
|[FT-HOF-09](../cases/02-library-lifecycle.md#ft-hof-09) 拒绝无效交还引用|G2 P1<br>R3 通用|无|T1 · 无效 RELEASE UUID 查不到授权链<br>T2 · 拦截 acquire，错误引用不得触发重新取得|
|[FT-ONB-04](../cases/02-library-lifecycle.md#ft-onb-04) 重复纳管保持目录身份，变更选项被拒绝|G1 P0<br>R3 通用|无|T1 · 比较登记身份及原策略，异参不修改原记录<br>T3 · 虚拟候选重复上线后异名请求被拒，跨节点核原库存|
|[FT-ONB-06](../cases/02-library-lifecycle.md#ft-onb-06) 未纳管候选不能直接使用|G1 P0<br>R3 通用|无|T1 · 未登记候选无受管路由及业务资源<br>T3 · 虚拟候选可发现但不可用，区分查询结果与纳管成功|
|[FT-ONB-08](../cases/02-library-lifecycle.md#ft-onb-08) 跨节点重复提交相同纳管参数|G2 P1<br>R3 通用|无|T1 · 原纳管参数、资源身份和任务只登记一次<br>T3 · 两个入口提交同一虚拟库，核对设备未重复占用|
|[FT-ONB-15](../cases/02-library-lifecycle.md#ft-onb-15) 旧 Active 路由缺少纳管记录时停止接入|G2 P1<br>R3 通用|无|T1 · 旧 Active 与空登记记录不能放行业务<br>T2 · 注入缺记录和网络错误，核启动诊断及零写调用|
|[FT-ONB-17](../cases/02-library-lifecycle.md#ft-onb-17) 默认阻塞期间只读查询不触发恢复|G2 P1<br>R3 通用|无|T1 · 查询不改阻塞状态及恢复选项<br>T2 · 两节点跨调度周期查状态，模拟设备无恢复动作|
|[FT-ONB-18](../cases/02-library-lifecycle.md#ft-onb-18) 默认阻塞期间拒绝改变原纳管选项|G2 P1<br>R3 通用|无|T1 · 逐项异参重放，原登记及检查点未变<br>T2 · 阻塞时换选项，核拒绝结果和零隐式续跑|
|[HA-ONB-03](../cases/02-library-lifecycle.md#ha-onb-03) 意图已落盘时执行服务中断|G1 P0<br>R3 通用|M1|T2 · M1 · 在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|
|[HA-SCAN-01](../cases/02-library-lifecycle.md#ha-scan-01) 不完整盘点与旧库存保护|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 在原任务屏障换序回调，对照调用桩、登记与设备保护，杜绝错误放权|

## 逻辑带库与隔离 · 4 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01) 资源修订竞争与应答丢失|G2 P1<br>R1 通用|M6|T2 · M6 · 在修订读取与提交间冻结，放行迟到回调，核正反映射不回退|
|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02) 受理后划拨者退出|G1 P1<br>R1 通用|M1|T1 · M1 · 读变更表与反向索引，资源只有一个所有者<br>T2 · M1 · 阻断 A 响应后放行 B，保存原请求和冲突方终态|
|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03) 解绑准入与新预约竞争|G1 P1<br>R1 通用|M2|T1 · M2 · 在同一修订竞争解绑与占用，查事务序列和槽位反向映射<br>T2 · M2 · 仅存在可观察的预约时冻结 M2，核冲突请求不能越权，否则按事务竞争单列|
|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04) 旧修订回调晚于二次分配|G1 P1<br>R1 通用|M7|T1 · M7 · 对照重分配前后修订与 B 的所有权<br>T2 · M7 · 延迟 A 成功回调，复查 B 的占用及旧 ID 回执|

## 存储池与磁带 · 3 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02) 初始化确认门槛|G1 P0<br>R4 通用|无|T1 · 核缺确认时无成员或初始化任务<br>T2 · 捕获拒绝路径，模拟 FORMAT 零次|
|[FT-TAPE-11](../cases/05-pool-media.md#ft-tape-11) 校验损坏链与标签诊断|G2 P1<br>R2 通用|无|T1 · 对照池成员、卷引用、策略修订与原回执，失败无部分变更<br>T3 · 虚拟驱动复现候选过滤与介质选择，核协议轨迹、任务及虚拟库存|
|[FT-FMT-07](../cases/05-pool-media.md#ft-fmt-07) 已分池介质保护|G1 P0<br>R4 通用|无|T1 · P2 提交后复查 P1 原成员与修订<br>T2 · 模拟已分池标签及装载，FORMAT 调用必须为零|

## 出入库与介质移动 · 10 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01) 在线已分池卷出库保护|G1 P0<br>R3 独占槽|无|T1 · 在线卷的池归属与预约保持<br>T2 · 采集拒绝状态及零 MOVE 命令|
|[FT-EXP-08](../cases/06-media-movement.md#ft-exp-08) 目标槽不足|G1 P0<br>R3 独占槽|无|T1 · 目标已满时检查批次未错误到位<br>T2 · 模拟无可用槽，核邻槽无覆盖、无改投|
|[FT-IEFLOW-02](../cases/06-media-movement.md#ft-ieflow-02) 纯机械共享槽禁止越权操作|G1 P0<br>R3 共享槽|无|T1 · 核共享槽模式、权限及返程预约<br>T2 · 模拟纯机械布局，拒绝驱动直出及受控动作，合法暂存走原槽|
|[FT-INB-06](../cases/06-media-movement.md#ft-inb-06) 存储槽不足|G1 P0<br>R3 独占槽|无|T1 · 无合法目的时归属和库存不变<br>T2 · 模拟满槽与恢复，核等待原因和实际选择目标|
|[FT-INB-07](../cases/06-media-movement.md#ft-inb-07) 重复条码|G1 P0<br>R3 独占槽|无|T1 · 条码冲突不改变原归属<br>T2 · 盘点桩返回重复条码，核身份诊断及零歧义 MOVE|
|[FT-INB-08](../cases/06-media-movement.md#ft-inb-08) 条码不可读|G2 P1<br>R3 独占槽|无|T1 · 保留地址与缺失标志，不生成虚假卷身份<br>T2 · 注入不可读标签，依赖身份的动作被阻断|
|[FT-INB-13](../cases/06-media-movement.md#ft-inb-13) 入库后的资源隔离|G1 P0<br>R3 独占槽|无|T1 · 核两域反向资源与池修订，无跨域成员<br>T3 · 虚拟库入库后从两域查询权限与实际位置|
|[FT-IE-03](../cases/06-media-movement.md#ft-ie-03) 共享 I/E · 冲突|G2 P0<br>R3 共享槽|无|T1 · 单槽只能绑定一个有效预约<br>T2 · 两批并发排队，新请求不抢占，在途时不发第二条 MOVE|
|[FT-IE-09](../cases/06-media-movement.md#ft-ie-09) 共享 I/E · 取消与过期|G2 P0<br>R3 受控共享槽|无|T1 · 核取消和过期各自的原终态与期限<br>T2 · 可控时钟跨越期限，旧请求不得补发 MOVE|
|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03) 布局提交前盘点代次已变|G2 P1<br>R1 共享槽|M5|T1 · M5 · 对照旧表、站锁与已提交的新代次<br>T2 · M5 · 暂停旧盘点发布再放行，核对无过期站锁复活|

## 归档读取与版本 · 36 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-FILE-03](../cases/07-archive-read.md#ft-file-03) 覆盖后查询原始回执|G1 P0<br>R2 通用|无|T1 · 核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布<br>T3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[FT-FILE-06](../cases/07-archive-read.md#ft-file-06) 原生改名与版本约束|G1 P1<br>R2 通用|无|T1 · 核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布<br>T3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[FT-FILE-07](../cases/07-archive-read.md#ft-file-07) 空文件发布和读回|G2 P1<br>R2 通用|无|T1 · 比较零长度对象与不存在对象的目录版本<br>T3 · 原生与 S3 读回同一空对象，确认长度为零且不返回 404|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01) 预约已提交但尚未发令|G0 P0<br>R2 通用|M2|T2 · M2 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M2 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02) 部分正文落带后失权|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04) 持久已证而发布提交结果未知|G1 P0<br>R2 通用|M5|T2 · M5 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M5 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05) 发布成功后客户端断开|G1 P0<br>R2 通用|M6|T2 · M6 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M6 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-06](../cases/07-archive-read.md#ha-put-06) 直写开始后断流与摘要不符|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07) 重启时保护延迟正文及索引欠账|G1 P0<br>R2 通用|M7|T2 · M7 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M7 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08) 滚动写组封存与共享屏障恢复|G1 P0<br>R2 通用|M4|T2 · M4 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M4 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-03](../cases/07-archive-read.md#ha-read-03) 已装载磁带 Owner 切换|G2 P1<br>R2 通用|连续观测|T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · 连续观测 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-05](../cases/07-archive-read.md#ha-read-05) Drive 1 读取故障|G2 P1<br>R2 双驱及以上|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-07](../cases/07-archive-read.md#ha-read-07) 同版本续读|G1 P0<br>R2 通用|连续观测|T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · 连续观测 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-09](../cases/07-archive-read.md#ha-read-09) 续读前换版|G1 P0<br>R2 通用|连续观测|T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · 连续观测 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-12](../cases/07-archive-read.md#ha-read-12) 只断 FDB 读许可|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-15](../cases/07-archive-read.md#ha-read-15) 下载客户端主动断开|G2 P1<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-16](../cases/07-archive-read.md#ha-read-16) 读取中同名对象换版|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-17](../cases/07-archive-read.md#ha-read-17) 活动队列唤醒丢失|G1 P0<br>R2 通用|连续观测|T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · 连续观测 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-READ-18](../cases/07-archive-read.md#ha-read-18) 换主后连续读取锚点失效|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-REN-01](../cases/07-archive-read.md#ha-ren-01) 跨卷子树改名与接管|G1 P0<br>R1 通用|连续观测|T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|
|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02) 子树改名的分阶段恢复|G2 P0<br>R1 通用|M1、M2、M5、M6、M7|T2 · M1、M2、M5、M6、M7 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|
|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01) 接收请求时崩溃|G1 P0<br>R2 通用|M1|T2 · M1 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M1 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06) LTFS Index 提交后 FDB 未发布|G1 P0<br>R2 通用|M5|T2 · M5 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M5 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07) 发布后丢失应答的原操作核验|G1 P0<br>R2 通用|M6|T2 · M6 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M6 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10) Drive 1 写入中断|G1 P0<br>R2 双驱及以上|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11) 接管后恢复写入|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14) Owner 切换期间 FDB 不可用|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15) 共享批次回执未知|G1 P0<br>R2 通用|M4|T2 · M4 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M4 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16) 写入期间仅 FDB 中断|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17) 覆盖发布前写执行者失效|G1 P0<br>R2 通用|M5|T2 · M5 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M5 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18) 删除提交期间执行者切换|G1 P0<br>R2 通用|M6|T2 · M6 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M6 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19) 覆盖后查询首次上传回执|G1 P0<br>R2 通用|M6|T2 · M6 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M6 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20) 并发上传期间写执行者切换|G1 P0<br>R2 通用|M3|T2 · M3 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点<br>T3 · M3 · 多进程经虚拟驱动读写，对照流量、回执顺序、原版本与独立摘要|
|[FT-FILE-08](../cases/07-archive-read.md#ft-file-08) 同一读版本内解析目录、历史与布局|G1 P0<br>R1 通用|无|T1 · 核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布<br>T2 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|
|[FT-FILE-09](../cases/07-archive-read.md#ft-file-09) 普通批次目录归并的并发上限与失败排空|G1 P0<br>R1 通用|连续观测|T1 · 连续观测 · 核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布<br>T2 · 连续观测 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|
|[FT-FILE-10](../cases/07-archive-read.md#ft-file-10) 同一改名任务的并发清单捕获与旧游标恢复|G1 P0<br>R1 通用|M7|T1 · M7 · 核对固定读版本、路径、布局、摘要与原回执，冲突不产生第二次发布<br>T2 · M7 · 按原版本回放超时和响应顺序，核命令轨迹、摘要与发布时点|

## S3对象接口 · 33 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-S3-08](../cases/08-s3.md#ft-s3-08) 覆盖与过期 ETag 写保护|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-09](../cases/08-s3.md#ft-s3-09) 条件 GET 与 HEAD|G2 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-11](../cases/08-s3.md#ft-s3-11) 单次 Range GET 的 256 MiB 边界|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-12](../cases/08-s3.md#ft-s3-12) 后缀、开放区间与非法范围|G2 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-14](../cases/08-s3.md#ft-s3-14) 元数据持久化与替换|G2 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-15](../cases/08-s3.md#ft-s3-15) 中文、空格和加号的路径语义|G2 P2<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-16](../cases/08-s3.md#ft-s3-16) 非法键与文件目录冲突|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-17](../cases/08-s3.md#ft-s3-17) 同桶改名及 token 约束|G1 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-18](../cases/08-s3.md#ft-s3-18) 条件删除及重复删除|G1 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-19](../cases/08-s3.md#ft-s3-19) 时间条件与标签优先级|G2 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-20](../cases/08-s3.md#ft-s3-20) 默认额度和占满保护|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-22](../cases/08-s3.md#ft-s3-22) 热调低与调高|G1 P1<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-24](../cases/08-s3.md#ft-s3-24) 分节点及转发额度隔离|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-25](../cases/08-s3.md#ft-s3-25) 摘要分页边界与错误页|G0 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[FT-S3-26](../cases/08-s3.md#ft-s3-26) 路径改名与候选放置竞争|G1 P1<br>R2 通用|无|T1 · 在同一读版本核路径、候选成员和布局<br>T2 · 冻结候选选择再重建旧路径，不拼接两个对象的字节|
|[FT-S3-28](../cases/08-s3.md#ft-s3-28) 上传校验头与未支持操作拒绝|G1 P0<br>R2 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T3 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[HA-READ-13](../cases/08-s3.md#ha-read-13) 跨 2 MiB 摘要块的单区间读取|G1 P0<br>R2 通用|连续观测|T2 · 连续观测 · 控制入口断流与事务回调，比较 HTTP 完成语义、版本和额度回收<br>T3 · 连续观测 · 经真实 HTTP 入口接虚拟卷，对照路由、状态、字节、摘要及重放副作用|
|[HA-S3-01](../cases/08-s3.md#ha-s3-01) 入口切换后的节点额度与在途请求|G2 P1<br>R1 通用|连续观测|T2 · 连续观测 · 控制入口断流与事务回调，比较 HTTP 完成语义、版本和额度回收|
|[FT-S3-30](../cases/08-s3.md#ft-s3-30) 同一对象在文件属性物化前后的响应一致性|G1 P0<br>R1 通用|无|T1 · 以隔离桶及 HTTP 夹具比对路由、条件、ETag 与请求表，记录状态和结果集<br>T2 · 控制入口断流与事务回调，比较 HTTP 完成语义、版本和额度回收|
|[FT-S3-31](../cases/08-s3.md#ft-s3-31) 双后继提前发送前缀与末帧保护|G1 P0<br>R2 通用|M3|T2 · M3 · 控制入口断流与事务回调，比较 HTTP 完成语义、版本和额度回收|
|[FT-ROUTE-01](../cases/08-s3.md#ft-route-01) 池改名与定向读写并行|G2 P1<br>R1 通用|无|T1 · 改名前后桶映射只指同一池 UUID<br>T3 · VTL 并发读 A 写 B，核验 HTTP 结果与两个对象来源|
|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02) 退役空池与首次写竞争|G2 P1<br>R1 通用|M1|T1 · M1 · 核对空池退役与首次准入的提交顺序、预约和池身份<br>T2 · M1 · 交错放行退役与 PUT，已退役池不得产生模拟写命令|
|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03) 同名新池不继承退役桶|G2 P1<br>R1 通用|M7|T1 · M7 · 同名新池 UUID 与原桶绑定分离，查退役标记<br>T2 · M7 · 投递旧解析结果，确认无请求落入新池|
|[HA-UP-02](../cases/08-s3.md#ha-up-02) 声明长度未收齐时保护旧版本|G1 P1<br>R1 通用|M1|T1 · M1 · 暂存路径比对 V1、未决身份和提交记录<br>T2 · M1 · 末字节前断流，记录实收长度、临时文件和错误响应|
|[HA-UP-03](../cases/08-s3.md#ha-up-03) 失败上传退出与同键重试隔离|G1 P1<br>R1 通用|M7|T1 · M7 · 核对 V2 已失败、V3 独立提交，版本只推进一次<br>T2 · M7 · 延迟清理 V2 后核对 V3 暂存及独立 GET 摘要|
|[HA-HTTP-01](../cases/08-s3.md#ha-http-01) 条件 PUT 受理后入口退出|G2 P0<br>R2 通用|M1|T1 · M1 · 比较 If-Match 与最终胜方修订，旧条件不可二次发布<br>T2 · M1 · 入口退出后重放回调，按原 ID 查结论并读回胜方|
|[HA-HTTP-02](../cases/08-s3.md#ha-http-02) PUT 正文已执行未确认|G2 P0<br>R2 通用|M4|T2 · M4 · 屏蔽写完成，数桩调用和受保护范围<br>T3 · M4 · VTL 直写中断后核验旧版、原尝试及虚拟尾部，无盲目追加|
|[HA-HTTP-03](../cases/08-s3.md#ha-http-03) 发布前条件覆盖与改名竞争|G2 P0<br>R2 通用|M5|T1 · M5 · 对照 inode、改名前后路径和发布修订<br>T2 · M5 · 冻结持久后屏障，交换改名与覆盖顺序，复查无错误目标|
|[HA-HTTP-04](../cases/08-s3.md#ha-http-04) 条件覆盖已发布但 HTTP 断开|G2 P0<br>R2 通用|M6|T1 · M6 · 以旧 ETag 再提交，查提交数及 V2 回执<br>T3 · M6 · 代理丢 2xx，跨节点 HEAD 后条件重试，独立 GET 校验|
|[HA-HTTP-05](../cases/08-s3.md#ha-http-05) 删除结果未知后同名重建|G2 P0<br>R2 通用|M6|T1 · M6 · 核对删除事务与新键的两代身份<br>T2 · M6 · 延迟原响应至重建之后，验证新键仍可读|
|[HA-HTTP-06](../cases/08-s3.md#ha-http-06) RenameObject 成功响应丢失|G2 P0<br>R2 通用|M6|T1 · M6 · 核对原 inode 唯一位置与新源身份<br>T2 · M6 · 阻断改名回执，旧条件不能移动重建的源键|
|[HA-STREAM-01](../cases/08-s3.md#ha-stream-01) 末帧交付前客户端断开|G2 P0<br>R2 通用|M3|T2 · M3 · 最后 READ 在途断开，保存实收长度、退出状态和命令结清记录<br>T3 · M3 · VTL 核入口额度回收及独立重读，前缀不算完整交付|
|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02) 末块已读但结果丢失|G2 P0<br>R2 通用|M4|T2 · M4 · 设备已完成时丢失末块结果，核旧版不拼新尾<br>T3 · M4 · VTL 跨节点换版，对照 ETag、末帧字节和独立摘要|

## FUSE文件系统 · 20 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-FUSE-01](../cases/09-fuse.md#ft-fuse-01) 默认只读挂载|G2 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-03](../cases/09-fuse.md#ft-fuse-03) 链接与扩展属性|G2 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-04](../cases/09-fuse.md#ft-fuse-04) 打开句柄跨改名|G1 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-08](../cases/09-fuse.md#ft-fuse-08) 排他创建与禁止覆盖改名|G2 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-09](../cases/09-fuse.md#ft-fuse-09) 旧句柄与同名重建|G2 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-10](../cases/09-fuse.md#ft-fuse-10) 跨卷改名部分完成|G2 P1<br>R2 通用|无|T1 · 对照日志、inode、路径及发布版本，重放不更改后继身份<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[FT-FUSE-11](../cases/09-fuse.md#ft-fuse-11) 跨池缓存身份与残片隔离|G1 P0<br>R2 通用|无|T2 · 用独立缓存目录及可控 I/O 失败点，核 errno、原日志、残片与重挂读回<br>T3 · 挂载端接虚拟驱动，核跨进程 fsync、重挂、缓存隔离和独立入口读回|
|[HA-FUSE-01](../cases/09-fuse.md#ha-fuse-01) 挂载端未决写与改名恢复|G1 P0<br>R1 通用|连续观测|T2 · 连续观测 · 用独立缓存目录及可控 I/O 失败点，核 errno、原日志、残片与重挂读回|
|[FT-CACHE-01](../cases/09-fuse.md#ft-cache-01) 缓存目录空间不足|G1 P1<br>R1 通用|无|T2 · 记录 ENOSPC、残片、恢复后完整读回和健康挂载对照|
|[FT-CACHE-02](../cases/09-fuse.md#ft-cache-02) 缓存落盘 I/O 错误|G1 P1<br>R1 通用|无|T2 · 记录错误偏移、EIO 与完成标志，拒绝将残片当完整文件|
|[FT-CACHE-03](../cases/09-fuse.md#ft-cache-03) 只读挂载与不可写缓存根|G1 P1<br>R1 通用|无|T2 · 只读挂载、缓存根不可写 · 对照挂载权限与缓存根权限，各自记录挂载返回、写拒绝和退出目录|
|[FT-CACHE-04](../cases/09-fuse.md#ft-cache-04) 跨池相同内容并发重挂|G1 P1<br>R1 通用|无|T2 · 两缓存目录核对 inode、版本及旧残片隔离<br>T3 · 双挂载读相同字节后 B 换版，核对两组版本属性与虚拟卷来源|
|[FT-MOUNT-01](../cases/09-fuse.md#ft-mount-01) write 后未触发 flush 即崩溃|G2 P0<br>R2 通用|无|T2 · 在归档受理前退出，以日志和新挂载确认远端版本未提前改变|
|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02) flush 受理时断网|G2 P0<br>R2 通用|M1|T2 · M1 · 拦截 flush 应答，查原上传日志及 close 结果<br>T3 · M1 · VTL 重挂核同一上传身份及外部最终内容，无第二版|
|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04) 设备已写但同步证明未返回|G2 P0<br>R2 通用|M4|T2 · M4 · 保存桩末写次数和未决预约，无确认不清日志<br>T3 · M4 · 重挂虚拟卷后按日志核尾位置及原版本，无重复追加|
|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05) fsync 成功回执丢失|G2 P0<br>R2 通用|M6|T2 · M6 · 提交后丢回执，核日志找回唯一已发布版本<br>T3 · M6 · 重挂后核虚拟设备实际写次数及外部原版摘要|
|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01) 旧挂载恢复晚于新版本提交|G2 P0<br>R1 通用|M7|T1 · M7 · 比对原回执和新修订，旧版不得复活<br>T2 · M7 · 延迟旧挂载结果，核两份日志和新版本读回|
|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02) rename 受理后挂载端退出|G2 P0<br>R1 通用|M1|T1 · M1 · 核对同 inode 在两目录间的原子变化<br>T2 · M1 · 中断 rename 入口，重挂查日志与双目录，无额外对象|
|[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03) rename 成功未送达后重挂|G2 P0<br>R1 通用|M6|T1 · M6 · 已提交历史与新建 inode 分离，核目标身份<br>T2 · M6 · 重挂后放行旧改名结果，复核新源不被再次移动|
|[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04) 多写句柄之一延迟关闭|G2 P0<br>R1 通用|M7|T2 · M7 · 交换句柄同步和关闭顺序，保存共享偏移与日志<br>T3 · M7 · VTL 核外部读回及两个句柄的最终版本，无旧快照回写|

## 多副本保护 · 12 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-REP-01](../cases/11-replication.md#ft-rep-01) 从已有卷创建多副本池|G1 P0<br>R2 通用|无|T3 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[FT-REP-04](../cases/11-replication.md#ft-rep-04) 多副本桶和原生视图一致|G2 P1<br>R2 通用|无|T3 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[FT-REP-05](../cases/11-replication.md#ft-rep-05) 驱动数少于必要副本数|G1 P0<br>R2 仅单驱|无|T1 · 核必要成员集合与父发布门槛不变<br>T3 · 限制虚拟驱动数，核等待或拒绝原因及必要成员齐备前无成功|
|[HA-READ-08](../cases/11-replication.md#ha-read-08) 同一物理库内的双副本读回|G2 P1<br>R2 通用|连续观测|T2 · 连续观测 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · 连续观测 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-WRITE-13](../cases/11-replication.md#ha-write-13) 多副本发布门槛|G1 P0<br>R2 通用|M3|T2 · M3 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · M3 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-REP-01](../cases/11-replication.md#ha-rep-01) 快成员已持久而慢成员失权|G1 P0<br>R2 双驱及以上|M3|T2 · M3 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · M3 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-REP-02](../cases/11-replication.md#ha-rep-02) 成员回执未知与取消竞争|G1 P0<br>R2 双驱及以上|M4|T2 · M4 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · M4 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-REP-04](../cases/11-replication.md#ha-rep-04) 跨节点转发与慢成员恢复|G1 P0<br>R2 双驱及以上|M3|T2 · M3 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · M3 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05) 多副本改名删除的可见性|G1 P0<br>R2 双驱及以上|连续观测|T2 · 连续观测 · 按成员暂停并回放旧回执，核写入次数、成员绑定及父版本可见性<br>T3 · 连续观测 · 在独立虚拟成员上记录推进、转发、故障隔离及逐成员内容和父版本|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01) 单库失联时多路写准入|G2 P0<br>R2 跨物理库|M2|T2 · M2 · 对照每个准入、父请求和固定成员，无缺成员成功<br>T3 · M2 · 隔离虚拟库 B，核 A 已发布版本和拒绝请求零迟到写|
|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02) 补提交途中再次失去 B 库|G2 P0<br>R2 跨物理库|M7|T2 · M7 · 两次断开慢端并放行旧回执，核快端不重写<br>T3 · M7 · 双虚拟库复核成员写次数、父发布唯一性与读回|
|[FT-CROSS-03](../cases/11-replication.md#ft-cross-03) 双库当前版本均不可用|G2 P0<br>R2 跨物理库|无|T2 · 屏蔽两条同版路径，检查不读取旧版本<br>T3 · 恢复一个健康虚拟成员，按版本和摘要核实读取来源|

## 容量与回收 · 4 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01) 长链断点时接管保留源卷|G2 P0<br>R4 双驱及以上|M7|T1 · M7 · 63 代、64 代、65 代 · 对照 63、64、65 代及跨域引用集合<br>T2 · M7 · 63 代、64 代、65 代 · 接管后放行断链回调，保留旧引用且 FORMAT 零次|
|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02) 退休源引用前跨域增加引用|G2 P0<br>R4 双驱及以上|M5|T1 · M5 · 核对最终退休校验的引用修订与事务冲突<br>T2 · M5 · 在销毁前引入新引用，确认无 FORMAT 或重做已证写|
|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01) 子上传已提交未收到响应|G2 P0<br>R1 双驱及以上|M6|T1 · M6 · 目的已提交时对照原回执与空后继集合<br>T2 · M6 · 仅丢应答并并发取消，不得将已提交结果转为取消|
|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02) 两个执行者竞争第三个后继|G2 P0<br>R1 双驱及以上|M7|T1 · M7 · 核双向谱系仅有一个第三后继，禁止第四次<br>T2 · M7 · 换序放行两执行者，检查独立准入和源保护|

## 调度与资源控制 · 5 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11) 冷读订阅原搬运记录、通知丢失与截止时间|G1 P0<br>R1 通用|连续观测|T1 · 连续观测 · 用同一决策读版本查队列、候选和占用，记录冲突事务及准入次序<br>T2 · 连续观测 · 用模拟时钟与队列屏障，核实际候选顺序、许可代次、唤醒与释放互斥|
|[HA-QUEUE-01](../cases/13-scheduling.md#ha-queue-01) 预约后超时与队列唤醒竞争|G2 P1<br>R2 通用|M2|T2 · M2 · 期限前、截止点、期限后 · 模拟截止时刻两侧的唤醒，核取消终态与发令次数|
|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02) 卸载已完成但位置回执丢失|G2 P1<br>R3 仅单驱|M4|T2 · M4 · 丢失卸载完成通知后统计 UNLOAD 桩次数<br>T3 · M4 · 虚拟单驱核 A 位置与 B 装载顺序，无重复卸载|
|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03) 队列准入提交后通知丢失|G2 P1<br>R2 通用|M6|T1 · M6 · 比对忙状态提交版本、候选和原准入次数<br>T2 · M6 · 丢通知后记录调度循环与首次合法发令，核实无长期停滞|
|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04) 重启后迟到唤醒与新一轮释放|G2 P1<br>R2 通用|M7|T2 · M7 · 同时放行旧唤醒与新释放检查，核对候选代次<br>T3 · M7 · 重启虚拟调度节点，核新占用和最终队列|

## 集群高可用与围栏 · 40 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01) Leader 正常退出|G0 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-02](../cases/14-ha-fencing.md#ha-raft-02) Leader 进程崩溃|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-03](../cases/14-ha-fencing.md#ha-raft-03) Leader 主机断电|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-04](../cases/14-ha-fencing.md#ha-raft-04) Leader 网络隔离|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-05](../cases/14-ha-fencing.md#ha-raft-05) 单 Follower 故障|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06) 多数派丢失|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-07](../cases/14-ha-fencing.md#ha-raft-07) 多数派恢复|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-08](../cases/14-ha-fencing.md#ha-raft-08) 旧 Leader 恢复|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-13](../cases/14-ha-fencing.md#ha-raft-13) 连续 Leader 切换|G2 P1<br>R1 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-14](../cases/14-ha-fencing.md#ha-raft-14) 区分再均衡与误迁移|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17) 三节点应用全停再启动|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01) 正常 VIP 接管|G0 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-02](../cases/14-ha-fencing.md#ha-vip-02) VIP 正常迁移|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-03](../cases/14-ha-fencing.md#ha-vip-03) Holder 进程崩溃|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-04](../cases/14-ha-fencing.md#ha-vip-04) 旧端失联期间的 VIP 互斥|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-05](../cases/14-ha-fencing.md#ha-vip-05) VIP 网卡断开|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-06](../cases/14-ha-fencing.md#ha-vip-06) VIP 网卡恢复|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-07](../cases/14-ha-fencing.md#ha-vip-07) VIP 进程暂停|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-08](../cases/14-ha-fencing.md#ha-vip-08) 暂停进程恢复|G1 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-11](../cases/14-ha-fencing.md#ha-vip-11) ARP 缓存未刷新|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-12](../cases/14-ha-fencing.md#ha-vip-12) 单 Drive 故障|G2 P1<br>R0 双驱及以上|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-13](../cases/14-ha-fencing.md#ha-vip-13) 全部 Drive 故障|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14) 旧 Holder 恢复|G1 P0<br>R0 通用|M7|T2 · M7 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · M7 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-01](../cases/14-ha-fencing.md#ha-com-01) 所有角色集中节点断电|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-02](../cases/14-ha-fencing.md#ha-com-02) VIP 与 Leader 同节点断电|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-03](../cases/14-ha-fencing.md#ha-com-03) Leader 与 D1 Owner 同节点断电|G3 P0<br>R0 双驱及以上|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-04](../cases/14-ha-fencing.md#ha-com-04) VIP 与 D1 Owner 同节点断电|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-05](../cases/14-ha-fencing.md#ha-com-05) 双 Drive 同一非 Leader 节点断电|G3 P0<br>R0 双驱及以上|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-12](../cases/14-ha-fencing.md#ha-com-12) 仅剩一个节点可访问全部设备|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-13](../cases/14-ha-fencing.md#ha-com-13) 少数派持有 VIP、Drive、Changer|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-14](../cases/14-ha-fencing.md#ha-com-14) 多数派无 FC 路径|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-16](../cases/14-ha-fencing.md#ha-com-16) FDB 不可用且 Owner 故障|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-18](../cases/14-ha-fencing.md#ha-com-18) 连续两次节点故障|G3 P0<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-COM-21](../cases/14-ha-fencing.md#ha-com-21) 切换后的连续业务验证|G3 P1<br>R1 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者<br>T3 · 连续观测 · 多节点演练切换，核 VIP、Serving、模拟 PR 及独立业务请求时间线|
|[HA-SLO-01](../cases/14-ha-fencing.md#ha-slo-01) 按故障域度量业务恢复|G2 P1<br>R0 通用|连续观测|T2 · 连续观测 · 按故障域收集许可、入口、PR 模型和命令轨迹，对比失权前后执行者|
|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01) 第二次接管期间第一任恢复|G3 P0<br>R2 通用|M7|T2 · M7 · 乱序放行三代许可回调，核原绑定与发令轨迹<br>T3 · M7 · 两次切换后核虚拟驱动只接受当前执行者|
|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02) 设备完成未确认再失去 FDB|G3 P0<br>R3 通用|M4|T2 · M4 · 先恢复设备响应、先恢复共享目录 · 交换目录和设备恢复顺序，核原 MOVE 数量<br>T3 · M4 · 先恢复设备响应、先恢复共享目录 · VTL 按前后库存、元素地址和原回执复核单次搬移|
|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04) 原发布暂停后目标空间告急|G3 P0<br>R2 通用|M5|T2 · M5 · 对照已证正文、容量和新请求准入，原成员保持<br>T3 · M5 · 虚拟卷容量告警期间核对无改投及重复写|
|[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05) 重连重试与旧结果乱序|G3 P0<br>R2 通用|M7|T2 · M7 · 乱序交付成功和旧失败，原终态不变<br>T3 · M7 · 两节点查询相同结果，原命令无重复执行|
|[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06) 预约后节点失联叠加多数派丢失|G3 P0<br>R2 通用|M2|T2 · M2 · 预约后切断多数派，采集零新命令证据<br>T3 · M2 · 恢复多数派后核首个新命令与旧端迟到结果|

## FDB与灾备 · 14 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01) 隔离恢复 FDB 备份|G3 P0<br>R1 通用|连续观测|T2 · 连续观测 · 隔离副本注入备份或身份差异，记录恢复点、隔离状态与设备桩零调用|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02) 旧备份与较新物理卷冲突|G3 P0<br>R1 通用|连续观测|T1 · 连续观测 · 在隔离 FDB 比较恢复点、原意图与目录真值，保存事务版本和差异清单<br>T2 · 连续观测 · 隔离副本注入备份或身份差异，记录恢复点、隔离状态与设备桩零调用|
|[HA-DR-03](../cases/15-fdb-recovery.md#ha-dr-03) 从在线备份到隔离空库恢复|G3 P0<br>R1 通用|连续观测|T2 · 连续观测 · 隔离副本注入备份或身份差异，记录恢复点、隔离状态与设备桩零调用|
|[FT-LAG-01](../cases/15-fdb-recovery.md#ft-lag-01) 旧备份跨越追加、删除与重新格式化|G3 P0<br>R1 通用|无|T1 · 对照恢复点与追加、删除、换 UUID 三类真值<br>T2 · 以离线映像制造三种差异，保存冻结范围与零发令证据|
|[FT-LAG-02](../cases/15-fdb-recovery.md#ft-lag-02) 恢复隔离下误解除保护|G3 P0<br>R1 通用|无|T1 · 核隔离标志和目录修订，误解锁不能改变保护<br>T2 · 用拒绝桩拦截写入、初始化，确认无设备调用|
|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03) 旧恢复轮次迟到核验|G3 P0<br>R1 通用|M7|T1 · M7 · 比较两个 namespace 和核验身份，不混用旧证明<br>T2 · M7 · 延迟首轮核验，记录第二轮隔离状态和未决清单|
|[FT-BACK-02](../cases/15-fdb-recovery.md#ft-back-02) 增量备份缺段或顺序错误|G2 P1<br>R1 通用|无|T1 · 增量缺段、标识错序、完整链 · 完整链恢复后逐项核对目标版本与清单<br>T2 · 增量缺段、标识错序、完整链 · 缺段和乱序各测一次，记录受阻阶段及可证范围|
|[FT-BACK-03](../cases/15-fdb-recovery.md#ft-back-03) 恢复目标含异域哨兵|G2 P1<br>R1 通用|无|T1 · 比对哨兵前后摘要及实际写入前缀<br>T2 · 模拟目标范围冲突，恢复对照必须限定在新空间|
|[FT-FDB-01](../cases/15-fdb-recovery.md#ft-fdb-01) GET 首次目录点查超时|G2 P0<br>R1 通用|无|T1 · 比较目录点查错误及后续同版布局<br>T2 · 点查超时核零扫描、零正文命令，恢复后直达原位置|
|[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02) 读许可续验时服务失联|G2 P0<br>R1 通用|M3|T2 · M3 · 模拟许可到期，按逐 CDB 轨迹核边界<br>T3 · M3 · 中断 FDB 后核跨窗口 READ 与客户端实收内容|
|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03) 归档意图已落盘后准入超时|G2 P0<br>R1 通用|M1|T1 · M1 · 核准入事务状态与原意图，无重复预约<br>T2 · M1 · 在准入读超时后收集桩调用，未准入零写|
|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04) 持久后发布事务持续冲突|G2 P0<br>R1 通用|M5|T1 · M5 · 固定冲突键，核提交重试次数和父回执<br>T2 · M5 · 模拟持久后冲突风暴，验证每次重试无外部副作用|
|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05) 发布事务结果未知并跨节点查询|G2 P0<br>R1 通用|M6|T1 · M6 · 已提交回查原结果，容量与版本只增加一次<br>T2 · M6 · 阻断提交应答，跨节点核原 ID 及零重复发令|
|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06) FDB 恢复后并发唤醒多任务|G2 P0<br>R1 通用|M7|T2 · M7 · 按已完成、取消、未决分别比对唤醒和占用<br>T3 · M7 · 多节点恢复后核旧端退场、原任务收敛及无关请求推进|

## 任务与取消 · 5 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-SEQ-01](../cases/16-task-recovery.md#ha-seq-01) 旧执行者恢复与原响应迟到的顺序|G1 P0<br>R0 通用|M7|T2 · M7 · 复现竞争与接管顺序，对照旧回调、原任务和后继占用，无幽灵执行|
|[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01) 命令发出后取消与迟到完成|G1 P0<br>R1 通用|M3、M7|T2 · M3、M7 · 复现竞争与接管顺序，对照旧回调、原任务和后继占用，无幽灵执行|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02) 同库管理任务双向互斥与跨库并行|G1 P0<br>R1 跨物理库|连续观测|T1 · 连续观测 · rescan→rescan、rescan→reclaim、rescan→unassign、rescan→set、reclaim→rescan、reclaim→reclaim、reclaim→unassign、reclaim→set、unassign→rescan、unassign→reclaim、unassign→unassign、unassign→set、set→rescan、set→reclaim、set→unassign、set→set · 按完整任务 ID 对照游标、互斥占用与状态修订，失败不误清原任务<br>T2 · 连续观测 · rescan→rescan、rescan→reclaim、rescan→unassign、rescan→set、reclaim→rescan、reclaim→reclaim、reclaim→unassign、reclaim→set、unassign→rescan、unassign→reclaim、unassign→unassign、unassign→set、set→rescan、set→reclaim、set→unassign、set→set · 复现竞争与接管顺序，对照旧回调、原任务和后继占用，无幽灵执行|
|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01) 同库持锁执行端崩溃时竞争|G2 P0<br>R1 跨物理库|M3|T1 · M3 · 查库级 handle、运行态及异库对照<br>T2 · M3 · 在途时切换持有者，冲突请求保持零设备调用|
|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02) 旧释放回调与后继占用竞争|G2 P0<br>R1 跨物理库|M7|T1 · M7 · 比对新旧 handle 及第三任务准入顺序<br>T2 · M7 · 放行旧释放回调，核后继占用未清|

## 监控与事件 · 4 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[HA-EVT-01](../cases/17-observability.md#ha-evt-01) 订阅断流、过滤空批与缺口保护|G1 P0<br>R1 通用|连续观测|T2 · 连续观测 · 阻断投递或提交响应，按事件 ID 核对重读、确认位置与消费者隔离|
|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01) 消费者积压后断流|G2 P1<br>R1 通用|M6|T1 · M6 · 保存确认位置和事件序号，未确认批次仍可重读<br>T2 · M6 · 暂停慢端再断开，重连后按 ID 核无漏项|
|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03) 重连后旧批迟到 ACK|G2 P1<br>R1 通用|M7|T1 · M7 · 旧批次凭证不能确认新一代，查询其游标<br>T2 · M7 · 重建后放行旧 ACK，新批次须独立确认|
|[HA-EVENT-01](../cases/17-observability.md#ha-event-01) 注入提交结果未知|G1 P1<br>R1 通用|M6|T1 · M6 · 同 UUID 只留一条记录且无业务副作用<br>T2 · M6 · 提交后截断应答再跨节点重放，核原序号|

## 性能与扩展 · 1 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[PERF-X-19](../cases/19-performance.md#perf-x-19) 节点并发额度阶梯加压与卸压|G2 P1<br>R1 通用|无|T2 · 受控慢消费者制造额度压力，核准入、错误率及卸压后的资源回落|

## 长稳耐久 · 3 个

|场景|排期条件|时点|无需实带的断言和证据|
|---|---|---|---|
|[END-01](../cases/20-endurance.md#end-01) 慢客户端与中断后的资源回落|G3 P1<br>R2 通用|无|T2 · 按周期注入退出或故障，比较排空后的净增量、未决证据和任务年龄|
|[END-02](../cases/20-endurance.md#end-02) 混合归档与后台索引排空|G3 P1<br>R2 通用|无|T3 · 混合虚拟卷负载，核后台准入和排空曲线，不推算真实磨损|
|[END-03](../cases/20-endurance.md#end-03) 切换恢复后的孤儿任务与迟到响应|G3 P1<br>R2 通用|M3、M7|T2 · M3、M7 · 按周期注入退出或故障，比较排空后的净增量、未决证据和任务年龄|
