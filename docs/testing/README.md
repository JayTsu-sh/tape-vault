# Tape Vault 测试中心

从[产品规格](specs/functional-specification.md)（[HTML](specs/functional-specification.html)）选择需求，查[验收条件与对应场景](views/coverage.md)，再从[业务目录](views/catalog.md)进入唯一正文。设计覆盖最终交付目标。版本是否具备执行条件、缺陷和实测结论只进入计划及报告。

从[六维评审索引](views/design-dimensions.md)按客户业务、数据校验、设备安全、未知结果、接口边界和运维需要查用例。各维度按软件、模拟、实带分列，跨层场景点同一编号查看分层判据。评审时可先看[发布可见性](cases/07-archive-read.md#ft-vis-01)、[在读解绑](cases/05-pool-media.md#ft-safe-01)、[超时重提](cases/16-task-recovery.md#ft-retry-01)及[元数据查询](cases/19-performance.md#ft-meta-02)。

## 主线增量入口

以下既有增量的代码基线为 [06c3477](https://github.com/JayTsu-sh/tape-vault/tree/06c3477d13eefbbcf81c53338b34d0ad64e45202)。[Range 写入](cases/07-archive-read.md#ft-range-01) 先用隔离 FDB 和模拟设备验证，冷续传按能力范围取证。[S3 原操作](cases/08-s3.md#ft-s3-32)、[发现与纳管](cases/02-library-lifecycle.md#ft-onb-19)、[交还](cases/02-library-lifecycle.md#ft-hof-19)、[设备故障](cases/06-media-movement.md#ha-chg-20)和[写入专项](cases/19-performance.md#perf-x-20)按各层分别选测。已有软件采样和现场记录均须核版本及证据适用性。

## 先选测试范围

按角色可直接查[客户业务验收](views/business-acceptance.md)和[底层协议回归](views/protocol-regression.md)。两表合并即全量目录。协议检查仍参与需求追溯，自动化是否落地见[自动化映射](views/automation.md)。

首次使用、扩容、单驱双副本、出入库及维护恢复见[客户连续业务验收](operations/hardware.md#customer-journeys)。[同卷读者退出](cases/13-scheduling.md#ft-seq-05)按 [#182](https://github.com/JayTsu-sh/tape-vault/pull/182) 合入后的等待记录核验。

跨模块验收可从 [CLI 连续业务矩阵](operations/hardware.md#workflow-matrix)进入，沿同一批资源完成 EE 双向交接、跨入口修改、历史副本和介质回收，按各阶段关联原始用例与证据。

|目的|入口|选测方式|
|---|---|---|
|提测冒烟|[G0](views/smoke.md)|默认按 G0 检查基础链路，G1～G3 仍可独立筛选|
|快速检查业务能力|[功能快速全覆盖 Functional Quick](views/functional-quick.md)|按[需求映射](specs/functional-quick.md)跨门级抽取核心、拒绝及必要恢复路径，保留全部必要层。表内标明裁剪的参数|
|功能完整回归|[功能清单](views/functional.md)|全部功能属性场景加快速集合引用的保护与恢复场景，展开全部分支|
|专项验收|[可靠性与 HA](views/reliability.md) · [性能与长稳](views/performance.md)|按故障矩阵或负载模型单独计划。快速集合不证明长稳和性能达标|

先查[全量风险分布](views/execution.md)和[实带动作与取证](views/select-hardware.md)，按[实带风险审查](test-design.md#实带风险审查)核对完整流程。软件或模拟预验不授予设备操作权限。

从项目根目录逐层预览。每行命令独立生成候选，合并时按编号、层和时点去重，保留不同参数轮次。脚本仅打印计划。默认风险上限 R0，调整预算不授予设备操作权限。

```powershell
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T0
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T1
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T2 --drives 2
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T3 --drives 1
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T4 --drives 1 --cap 独占槽
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --tier T4 --drives 2
python -B docs/testing/scripts/generate_plan.py --suite functional-full --tier T1
```

只看可在软件闭环的场景可加 `--scope software`。要提前验证实带场景可在 T0～T3 加 `--scope hardware`。按需求聚焦可加 `--req F07-002`。计划末尾列出本次筛选缺少的层和路径，其他层已有证据须按版本与环境单独核销。耗时未标定时不承诺窗口。

### 两座独立物理库的双副本池

按[双库共用流程](cases/11-replication.md#dual-library)核对两座库的 SN、两套驱动和两份介质身份。快速集合先建池、双写双读，再核单侧无可写卷和单库失联。完整功能回归另查连续追加、并发、覆盖、改名删除及单侧换带。[跨库性能](cases/19-performance.md#perf-cross-01)另排。下例仅预览资源需求，风险预算不代表操作授权。

```powershell
python -B docs/testing/scripts/generate_plan.py --suite functional-quick --req F13-004 --tier T4 --drives 2 --cap 跨物理库 --max-risk 3
python -B docs/testing/scripts/generate_plan.py --gate all --req F13-004 --tier T4 --drives 2 --cap 跨物理库 --cap 外部互通 --max-risk 3
```

第二条用于完整检查双库专项的现场候选，包括[连续失联](cases/11-replication.md#ha-cross-02)、[在途与发布切换](cases/11-replication.md#ha-cross-04)、[单库交还](cases/11-replication.md#ft-dual-09)及[历史召回](cases/11-replication.md#ft-dual-10)。没有 EE 互通条件时去掉第二个能力参数。按[双库故障规程](cases/11-replication.md#dual-fault)检查共享链路及双向故障隔离，计划行数不等于实际执行轮次。

## 先选环境，再排真机窗口

[选测总表与跨层证据](views/execution.md) 按最终需要的环境为每个主编号归类一次。按实际可用资源，从下表选择入口。

|资源|可以先完成什么|还要确认什么|
|---|---|---|
|[软件环境](views/select-software.md)|T0 协议向量、T1 隔离 FDB 事务、参数校验、目录与修订|确认测试只使用离线夹具或隔离命名空间|
|[模拟器或 HOLO/VTL](views/select-simulation.md)|T2 精确故障窗口、T3 多进程与虚拟设备集成|模型不支持目标能力时记录阻塞，禁止用模拟结果推断真机行为|
|[真实带库](views/select-hardware.md)|先做左栏离线、事务和模拟预验，现场只安排 T4 列|核对实际路径、PR、介质、命令轨迹、持久性或性能。现场只读检查可不装带|

若只想看当前环境所有可提前执行的分支，使用[按层清单](views/environments.md)。需要估算轮次时查[参数与时点](views/branch-coverage.md)。按层出现多次的场景，主编号只计一次。

底层专项可直接查看 [SCSI 与地址映射](cases/21-scsi-protocol.md) 和 [LTFS 输入与布局](cases/22-ltfs-validation.md)。自动化关联记录可复用的函数及证据缺口，未执行不计通过。

## 按目标进入

|需要做什么|入口|
|---|---|
|按功能查找与评审|[业务领域](views/catalog.md) · [功能](views/functional.md) · [可靠性与 HA](views/reliability.md) · [性能与长稳](views/performance.md)|
|检查设计缺口|[验收要求](specs/acceptance.md) · [不变量定义](specs/invariants.md) · [不变量映射](views/invariants.md) · [故障矩阵](views/fault-matrix.md)|
|确定本轮范围|[分层冒烟](views/smoke.md) · [环境视图](views/environments.md) · [自动化关联](views/automation.md) · [计划模板](templates/test-plan.md)|
|准备与实施|[环境与排期](operations/environment.md) · [数据集](specs/datasets.md) · [设备及昆腾操作](operations/hardware.md) · [故障注入](operations/fault-injection.md) · [协议边界](operations/scsi-ltfs-boundary.md)|
|取证和复核|[证据规则](operations/evidence.md) · [性能计时与离线自检](operations/performance.md) · [报告模板](templates/test-report.md)|
|维护体系|[设计规范](test-design.md)|

**执行红线**　文档和计划不授权真实操作。默认仅离线验证。设备、主机、介质、库存、许可及恢复路径确认后方可进行批准的操作。写入、装卸、移动、导入导出、故障注入等需先说明影响。格式化、擦除和回收初始化必须逐卷明确确认。原尝试未结清时保留原身份、绑定、预约、代次与检查点，不换卷、清预留或盲目重发。

## 快速选测

从仓库根目录执行。第一条列出隔离 FDB 冒烟候选，第二条演示单驱实带窗口。命令只输出 Markdown，不连接设备，不运行用例。

```sh
python -B docs/testing/scripts/generate_plan.py --tier T1 --gate G0
python -B docs/testing/scripts/generate_plan.py --tier T4 --drives 1 --max-risk 3 --minutes 240 --costs docs/testing/templates/execution-costs.csv
```

复制[成本模板](templates/execution-costs.csv)到本轮记录空间，按[成本输入](operations/environment.md#成本输入)填写后更换路径。示例值不计入预算。按场景与必要层去重查看[冒烟统计](views/smoke.md)，按函数查看[自动化关联](views/automation.md)。同层的多个函数可能仅覆盖部分断言，运行结果单独记录。

## 维护流程

性能采样与自测只维护在本目录的 [scripts/](scripts/)，无需在仓库根 tools/ 保留副本。自动化映射按[场景、层级与分支](specs/automation.md)维护。新增 G0-CI 项时，即使暂时找不到对应测试，也要登记待补断言。

1. 在规格及验收清单定义预期，核对现行 ADR、接口与硬件约束。在 `cases/` 修改对应领域正文，公共动作仅改 `operations/`，数据配方及自动化函数关联维护在 `specs/`。
2. 从仓库根目录使用 Python 3.10+ 执行下列命令。前两项重建派生文档，后两项只做离线校验。不要手改 `views/` 或规格 HTML。
3. 人工确认变更触发了目标路径、证据足够且未重复计数。按版本冻结计划，脱敏保存每层每轮报告。统计主编号按 ID 去重，视图、时点与验证层有交集，不可直接相加。

```sh
python -B docs/testing/scripts/render_spec_html.py
python -B docs/testing/scripts/generate_views.py
python -B docs/testing/scripts/validate_cases.py
python -B docs/testing/scripts/test_scripts.py
```

快速示例可查看 [FORMAT 在途](cases/05-pool-media.md#ha-fmt-02)、[完成未确认](cases/05-pool-media.md#ha-fmt-03)、[跨池认领](cases/05-pool-media.md#ft-asg-07)、[单驱等待者退出](cases/13-scheduling.md#ft-seq-04) 与 [长稳](cases/20-endurance.md)。
