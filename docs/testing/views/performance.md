# 性能 · 30 个场景（视图可重叠）

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

去重主场景 30 个 / 分层执行项 41 行 · P0 4 · P1 26 · 含长稳 7 个

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[PERF-W-01](../cases/19-performance.md#perf-w-01)|单文件 2 GiB 顺序写入|性能|P0 / G1|T4|单驱基线|R2|
|[PERF-W-02](../cases/19-performance.md#perf-w-02)|16 个文件并发写入|性能、并发|P0 / G1|T4|单驱基线|R2|
|[PERF-R-01](../cases/19-performance.md#perf-r-01)|单文件 2 GiB 真实读取|性能|P0 / G1|T4|单驱基线|R2|
|[PERF-R-02](../cases/19-performance.md#perf-r-02)|16 个文件并发读取|性能、并发|P0 / G1|T4|单驱基线|R2|
|[PERF-R-03](../cases/19-performance.md#perf-r-03)|同一文件 16 段并发 Range 读取|性能、并发|P1 / G2|T4|单驱基线|R2|
|[PERF-X-12](../cases/19-performance.md#perf-x-12)|大规模目录访问|性能|P1 / G2|T1|通用|R0|
|[PERF-X-16](../cases/19-performance.md#perf-x-16)|目录规模下的变更和恢复成本|性能|P1 / G3|T1|通用|R1|
|[PERF-X-17](../cases/19-performance.md#perf-x-17)|独立 FDB 元数据读写基线|性能|P1 / G2|T1|通用|R1|
|[PERF-X-18](../cases/19-performance.md#perf-x-18)|FUSE 端到端归档与冷读|性能|P1 / G2|T4|通用|R2|
|[PERF-X-06](../cases/19-performance.md#perf-x-06)|稳定传输窗口|性能|P1 / G2|T4|通用|R2|
|[PERF-X-07](../cases/19-performance.md#perf-x-07)|小文件聚合|性能|P1 / G2|T4|通用|R2|
|[PERF-X-13](../cases/19-performance.md#perf-x-13)|单文件连续窗口充分性|性能|P1 / G2|T4|通用|R2|
|[PERF-X-08](../cases/19-performance.md#perf-x-08)|冷读与连续实带读取|性能|P1 / G2|T4|通用|R3|
|[PERF-X-09](../cases/19-performance.md#perf-x-09)|慢客户端与资源背压|性能|P1 / G2|T4|通用|R2|
|[PERF-X-10](../cases/19-performance.md#perf-x-10)|两驱独立并行|性能、并发|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-11](../cases/19-performance.md#perf-x-11)|多副本慢成员代价|性能|P1 / G2|T3 T4|双驱及以上|R2|
|[PERF-X-14](../cases/19-performance.md#perf-x-14)|多副本独立成员效率|性能|P1 / G2|T3 T4|双驱及以上|R3|
|[PERF-X-19](../cases/19-performance.md#perf-x-19)|节点并发额度阶梯加压与卸压|性能、边界、并发|P1 / G2|T2|通用|R1|
|[PERF-CROSS-01](../cases/19-performance.md#perf-cross-01)|跨库双副本写吞吐与并行效率|性能|P1 / G3|T3 T4|跨物理库|R3|
|[PERF-CROSS-02](../cases/19-performance.md#perf-cross-02)|跨库快慢成员互换与父发布等待|性能|P1 / G3|T3 T4|跨物理库|R3|
|[PERF-X-20](../cases/19-performance.md#perf-x-20)|受管写与原生隔离对照的四档正文速率|性能|P1 / G3|T4|通用|R3|
|[PERF-X-21](../cases/19-performance.md#perf-x-21)|热小文件 P95 与过载拒绝|性能|P1 / G3|T3 T4|通用|R3|
|[PERF-X-22](../cases/19-performance.md#perf-x-22)|普通写与 Range 混合组的资源和复制开销|性能|P1 / G3|T3 T4|通用|R3|
|[PERF-X-15](../cases/20-endurance.md#perf-x-15)|大索引反复挂载与资源回落|性能、长稳|P1 / G3|T4|通用|R3|
|[END-01](../cases/20-endurance.md#end-01)|慢客户端与中断后的资源回落|长稳、性能|P1 / G3|T2|通用|R2|
|[END-02](../cases/20-endurance.md#end-02)|混合归档与后台索引排空|长稳、性能|P1 / G3|T3|通用|R3|
|[END-03](../cases/20-endurance.md#end-03)|切换恢复后的孤儿任务与迟到响应|长稳、性能、可靠性|P1 / G3|T2|通用|R2|
|[END-04](../cases/20-endurance.md#end-04)|持续多池归档与自动换带|性能、长稳|P1 / G3|T3 T4|通用|R3|
|[END-05](../cases/20-endurance.md#end-05)|频繁断连重连后冷召回等待记录回收|性能、长稳|P1 / G3|T1 T2 T3|仅单驱|R3|
|[END-06](../cases/20-endurance.md#end-06)|单驱双副本持续轮换归档|性能、长稳|P1 / G3|T3 T4|仅单驱|R3|
