# 核心不变量与证据

<a id="invariants"></a>

## 逐项取证

按每条用例关联的编号核查对应证据。仅取得接口状态时，不宣称已验证物理结果。

|编号|规则|核查方法|示例|
|---|---|---|---|
|<a id="inv-01"></a>INV-01|数据完整性|逐文件核对版本、长度及独立摘要，不接受截断的成功响应|[FT-HOF-11](../cases/02-library-lifecycle.md#ft-hof-11)|
|<a id="inv-02"></a>INV-02|物理持久性|查正文实际完成与必要屏障证明，不能只看 HTTP 状态|[FT-IDX-01](../cases/10-ltfs.md#ft-idx-01)|
|<a id="inv-03"></a>INV-03|原子发布|按原 ID 对照新旧版本、成员、发布记录及回执，不出现半成品|[FT-FILE-01](../cases/07-archive-read.md#ft-file-01)|
|<a id="inv-04"></a>INV-04|设备执行权唯一|按设备对齐代次、许可、PR 和 CDB 时间，失权后无新发令|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|
|<a id="inv-05"></a>INV-05|介质身份一致|比较预期条码、原卷 UUID 和实际装载标签，冲突不继续|[FT-HOF-11](../cases/02-library-lifecycle.md#ft-hof-11)|
|<a id="inv-06"></a>INV-06|排他资源归属|查两侧归属及预约，无双重占用或越界分配|[FT-ONB-01](../cases/02-library-lifecycle.md#ft-onb-01)|
|<a id="inv-07"></a>INV-07|物理位置一致|面板、库存和原移动一致，未知位置隔离|[FT-LIB-02](../cases/02-library-lifecycle.md#ft-lib-02)|
|<a id="inv-08"></a>INV-08|操作幂等|按原身份数实际副作用，重放不产生第二次变更|[FT-ONB-04](../cases/02-library-lifecycle.md#ft-onb-04)|
|<a id="inv-09"></a>INV-09|故障隔离|故障前后核对独立资源的对照请求和错误范围|[FT-LOG-01](../cases/03-logical-library.md#ft-log-01)|
|<a id="inv-10"></a>INV-10|原任务恢复|检查原任务、预约和检查点，迟到响应不覆盖后继|[FT-HOF-01](../cases/02-library-lifecycle.md#ft-hof-01)|
|<a id="inv-11"></a>INV-11|LTFS 介质一致性|对照分区、代次、完整证明和同步顺序，不能提前交还|[FT-LTFS-01](../cases/10-ltfs.md#ft-ltfs-01)|
|<a id="inv-12"></a>INV-12|输入安全与资源上限|对照作用域、资源预算、输入限制和拒绝后的状态，禁止无界增长|[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01)|

## 跨领域验收约束

- **INV-01、03、05**　普通 GET 固定 FDB 已发布的版本、布局、摘要和许可。用命令轨迹排除扫描 LTFS 索引定位正文。目录失联不绕过共享事实源。
- **INV-02、03、06**　新归档固定原成员，必要成员全部取得持久证明，且不存在结果未知的正文尝试后才原子发布。历史导入另按 ADR 0004。禁止在可重试事务内执行外部副作用。
- **INV-06、10、11**　按 ADR 0009 保护正文发布后的索引欠账，原预约持续到独立结清。增量只写 DP，IP 只写完整索引。
- **INV-04、07、11**　逐条对齐多数派许可、设备 PR、FDB、Serving 与 CDB。区分逻辑释放、磁带释放和整库交还，排空后不召回槽位及 I/E 卷，所需完整索引和持久证明封存后才主动放行设备。
