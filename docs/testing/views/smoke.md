# 冒烟分层清单

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

去重主场景 21 个 / 分层执行项 31 行

G0-CI 11 行 · G0-集群 11 行 · G0-实带 9 行

同一场景按必要层分别计行，时点和数据轮次另行展开。每层只执行对应断言。实带先完成隔离、路径、库存、许可核对，写带前核对授权。

## G0-CI · T0

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|功能、异常|P1 / G0|T0 T1|通用|R1|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|功能、异常|P1 / G0|T0 T1|通用|R0|
|[FT-SEC-03](../cases/18-security.md#ft-sec-03)|文件名及路径长度边界|功能、边界、输入安全|P1 / G0|T0|通用|R0|

## G0-CI · T1

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-BOOT-01](../cases/01-cluster.md#ft-boot-01)|启动配置冲突与命名空间隔离|功能、异常|P1 / G0|T0 T1|通用|R1|
|[FT-CLI-01](../cases/01-cluster.md#ft-cli-01)|参数、作用域与失效身份|功能、异常|P1 / G0|T0 T1|通用|R0|
|[FT-LOG-01](../cases/03-logical-library.md#ft-log-01)|逻辑库资源可见性|功能|P1 / G0|T1|通用|R1|
|[FT-LOG-02](../cases/03-logical-library.md#ft-log-02)|拒绝重复划分独占资源|功能、异常|P0 / G0|T1|通用|R1|
|[FT-ASG-07](../cases/05-pool-media.md#ft-asg-07)|跨池并发认领|功能、并发|P0 / G0|T1|通用|R1|
|[FT-POOL-01](../cases/05-pool-media.md#ft-pool-01)|新建普通池并发现桶|功能、并发|P1 / G0|T1|通用|R1|
|[FT-S3-01](../cases/08-s3.md#ft-s3-01)|桶映射及区域查询|功能|P1 / G0|T1|通用|R0|
|[FT-S3-25](../cases/08-s3.md#ft-s3-25)|摘要分页边界与错误页|功能、异常、边界|P0 / G0|T1 T3|通用|R2|

## G0-集群 · T2

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|可靠性、业务恢复|P0 / G0|T2 T3|通用|R2|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|

## G0-集群 · T3

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|预约已提交但尚未发令|可靠性、业务恢复|P0 / G0|T2 T3|通用|R2|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[FT-S3-25](../cases/08-s3.md#ft-s3-25)|摘要分页边界与错误页|功能、异常、边界|P0 / G0|T1 T3|通用|R2|
|[FT-IO-04](../cases/13-scheduling.md#ft-io-04)|单驱写入结束后空闲驻留与同卷连续追加|功能|P1 / G0|T3 T4|仅单驱|R3|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|

## G0-实带 · T4

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)|读取中许可过期|可靠性、业务恢复|P0 / G0|T2 T3 T4|通用|R2|
|[FT-IO-04](../cases/13-scheduling.md#ft-io-04)|单驱写入结束后空闲驻留与同卷连续追加|功能|P1 / G0|T3 T4|仅单驱|R3|
|[HA-PHY-01](../cases/14-ha-fencing.md#ha-phy-01)|机房与业务隔离|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-02](../cases/14-ha-fencing.md#ha-phy-02)|逐路径对应实物|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-03](../cases/14-ha-fencing.md#ha-phy-03)|库存与介质清单|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-04](../cases/14-ha-fencing.md#ha-phy-04)|逐设备执行权|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-05](../cases/14-ha-fencing.md#ha-phy-05)|实带基准读|可靠性、围栏与接管|P0 / G0|T4|通用|R2|
|[HA-PHY-06](../cases/14-ha-fencing.md#ha-phy-06)|受管写入与冷读|可靠性、围栏与接管|P0 / G0|T4|通用|R2|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|
