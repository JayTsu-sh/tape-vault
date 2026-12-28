# 环境选择与时间预算

[测试入口](../README.md) · [执行计划](../templates/test-plan.md)

## 先确定最终验收范围

`--tier` 选本次能执行的层，`--scope` 限定主场景最终需要的环境。默认 all 保留跨层候选。software 的最高必要层为 T0 或 T1，simulation 为 T2 或 T3，hardware 需 T4。三组互斥。[总表](../views/execution.md)中每项列出证据分工。下列示例只打印候选计划，任何风险预算均不授予设备权限。

```sh
# 所有离线组件分支，含后续有其他层的场景
python -B docs/testing/scripts/generate_plan.py --tier T0 --gate all
# 隔离 FDB 可结清、不需要模拟器或物理库的分支
python -B docs/testing/scripts/generate_plan.py --tier T1 --scope software --gate all
# 需要真机的初始化场景，先在双驱模拟器做时序预验
python -B docs/testing/scripts/generate_plan.py --tier T2 --scope hardware --gate all --drives 2 --req F07-002
# 两个虚拟库各一驱，预验最终需要双库实带的故障场景（不连接实带）
python -B docs/testing/scripts/generate_plan.py --tier T3 --scope hardware --gate all --drives 2 --cap 跨物理库 --max-risk 3 --req F13-004
# 单驱物理窗口仅排已获准的读写和换带分支，示例预算两小时
python -B docs/testing/scripts/generate_plan.py --tier T4 --scope hardware --gate all --drives 1 --max-risk 3 --minutes 120 --req F15-001
```

先核对各层完成记录，再按本层证据列执行。例 [HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04) 的重试上限、错误谱系和取消未决在 T1/T2 完成，实驱只核准入后的合法后继确实重新实读。缺少销毁前拦截条件时保留阻塞。设备命令执行窗口无法观测时，不用客户端超时冒充命中。

## 计划只列候选

先固定构建与配置、集群节点、VIP、测试命名空间、网关、设备序列号和物理库数量。驱动数按实际可调度的独立设备计，多路径去重。双驱环境执行单驱基线须固定 D1、D2 不参与。HOLO/VTL 记录仿真差异，特别核查块模式、密度、PR 与真实机械动作。独占槽、共享槽、受控门、外部互通及跨物理库分别确认。T2 的驱动数量及能力指模拟拓扑，只使用隔离夹具，按原场景风险显示但不占用真实设备。

以下命令从仓库根运行，仅向终端输出 Markdown。输出中的 ../cases/ 相对 templates/ 解析。转存至外部记录空间时请保留用例 ID，并按本轮提交固定链接。默认按 G0 筛选，T3/T4 默认限 R0。风险上限只用于规划，不能代替许可。需要全部回归时选 all，再按变更与依赖评审。可重复指定 --req 和 --cap。没有明确拓扑与授权的候选仍需人工确认，不能直接执行。

```sh
python -B docs/testing/scripts/generate_plan.py --tier T1
python -B docs/testing/scripts/generate_plan.py --tier T2 --gate all --req F07-002
python -B docs/testing/scripts/generate_plan.py --tier T3 --drives 2 --max-risk 3 --gate all --req F15-002
python -B docs/testing/scripts/generate_plan.py --tier T4 --drives 1 --max-risk 3 --minutes 120
python -B docs/testing/scripts/generate_plan.py --tier T4 --drives 2 --cap 独占槽 --max-risk 3 --gate all --req F08-001
```

## 成本输入

可选参数 --costs 指向 UTF-8 CSV。复制[成本模板](../templates/execution-costs.csv)，保留表头和列顺序。每行按编号、必要层、时点唯一定位，时点须和正文一致（例如 M3、无、连续观测）。单元格合计该时点所有计划内参数轮次，共享准备仅计一次。运行时间须大于零，其余字段不得为负。

source 使用全角冒号标明来源。旧表中无类别的自由文本应先补齐前缀。示例行显示在预览中，不计入任何时间合计，仍归待标定。估算与实测分开计数，两者均参与预算。

- 示例：隔离检查
- 估算：首次单驱演练，按一次读回和人工复核计
- 实测：版本、拓扑、轮数和选用的 P50 或 P90

时间以整分钟计。前四个数为准备、运行、验证、恢复的串行墙钟时间，后三个数为人分、驱动器台分、机械手台分。source 写明估算依据或历史版本、环境、样本数、P50/P90。未填项保留待标定，不能将局部合计承诺为总工期。--buffer 默认 20%，--minutes 超限只提示，不自动删安全分支。

## 手工复核与依赖

1. 先做免硬件检查，现场按隔离 → 路径 → 库存 → 执行权 → 授权后的读写推进。首次纳管每轮准备独立未纳管候选，已接管库不能直接复用。
2. 单驱按原卷聚合相容动作。A 追加及复读 → 观察驻留 → B 等待或取消 → 安全释放与换带。冷读、空驱、切换和性能基线先恢复各自起点。未结任务所在资源停止后续排期。
3. 同一机械手串行，驱动位置操作有序，同卷冲突互斥。多驱排期以资源日历和前置依赖的最长路径复核，独占性能、断网和恢复窗口不得与对照组混用。脚本给出保守串行值，不自动优化并行关键路径。
4. 记录实际开始和结束、标定值与偏差原因。每次调整环境后重新核对必要层、样本、故障点、停止条件与授权。
