# 受管写入离线报告

[分析器](../../tools/tape_write_report.py)仅复算已采集的 SCSI ftrace 和客户端记录。它不调用服务、FDB 或设备。每份清单只接受一种环境。即使某一项达到阈值，报告的 `hardware_acceptance` 也始终为 `null`。#105 和 #119 的长流、连续读取、版本无回退及[现行业务验收](../design/performance.md)独立执行。

## 复现软件样例

在仓库根目录用 Python 3.9 或更高版本运行。示例生成器只创建新目录。

```sh
out=$(mktemp -d)
python3 -B tools/test_tape_write_report.py --example "$out/data"
python3 -B tools/tape_write_report.py "$out/data/input.json" > "$out/report.json"
python3 -B -m unittest discover -s tools -v
```

本次软件回归共 46 项通过，含 21 项[写入报告测试](../../tools/test_tape_write_report.py)。合成样例中，单文件 256 MiB 的三轮受管窗口分别为 5、10、15 秒，前置隔离对照每轮 9 秒。有效正文 805306368 字节，正文速率 26.8435456 MB/s，比值恰为 90%。增加 1 纳秒后不再达标。每个小文件档有 19 次一秒成功、1 次队满拒绝，P95 为 1 秒，P99 落在拒绝样本上，输出 `null`。

| 层次 | 本次证据 |
| --- | --- |
| 软件 | 上述合成记录及边界回归 |
| 隔离 FDB | 未运行 |
| 模拟带与 Holo/VTL | 未运行 |
| 实带 TD8 与独立 LTFS 互读 | 未运行，未访问设备 |

## 清单和跟踪

直接参考生成的 `input.json`。使用 UTF-8 JSON，计数、字节、纳秒均为非负整数。清单最多 8 MiB、256 轮对照和 512 个小文件档。提供 `pairs`、`small` 中至少一项。环境 `environment` 可填 `synthetic`、`software`、`isolated_fdb`、`simulator`、`vtl` 或 `td8`。清单无效时命令返回 2。返回 0 仅表示生成了报告，逐档检查 `invalid`、`meets_90pct` 和 `meets_5s`。

每个 `pairs` 元素包含 `workload`、前置隔离裸写 `before`、受管写 `managed` 和后置隔离裸写 `after`。三者各自需要以下字段。

- `trace` 是清单目录内的独立普通文件，每份最多 32 MiB，不能重复引用。用完整的 scsi_dispatch_cmd_start/done 和 entries-in-buffer/entries-written 计数头。每份仅截取一轮独占驱动器的完整跟踪，目标 LUN 用 `address` 指明，格式为 `host:channel:id:lun`。同驱并发、事件缺失、状态异常和装卸不能计入。
- `record_bytes` 为实测固定块长。此工具支持整记录的固定块 WRITE(6)，需有起始 READ POSITION、末次同步屏障及受管屏障后的 READ POSITION。裸写收尾也允许非立即单文件标记。每道屏障须对应新增的正文 WRITE。受管写在每道屏障后验位，后续组须在验位后开始。拒绝立即返回的定位或倒带、首条 WRITE 后的带位移动及无法确认是否改变带位的命令。各轮块长和每条 WRITE 的块数序列要一致。仅取独占写入阶段，混有变长索引 WRITE、短尾、填充、重试或副本数据的跟踪不适用。组间屏障和其他窗口内等待均保留在计时中。
- `conditions` 是事先固定的实验条件记录标识，同档所有轮次须一致。另存条件原件，包括驱动器、介质、不可压缩输入、物理布局、定位、CPU、测量设置及受管端 100GbE 路由和计数。按采集顺序登记所有轮次。独立核实隔离性、执行权、实际位置和残差、校验、发布与可靠性后才填 `verified=true`。工具无法从 CDB 事件推断这些事实。

`workload` 取 `single256`（256 MiB）、`single2g`（2 GiB）、`multi`（8 个 256 MiB）、`range`（单文件 8 段，每段 256 MiB）或 `mixed`（4 个 256 MiB 和一个 4 段的 1 GiB 文件）。受管轮次的 `clients` 每个逻辑文件一行，分段只记一次。整份清单以 `key` 和 `version` 共同标识一个成功文件。不同轮次和档位不能重复计入同一版本，使用重复成功凭据的后续轮次无效。保留所有未确认和拒绝尝试。多文件档至少两个文件的请求窗口须重叠。分段文件另填 `part_windows` 数组，每段给出 `offset`、`bytes` 和同一客户端时钟的 `start_ns`、`end_ns`。按文件字节偏移从 0 开始连续排列，每段恰为 268435456 字节，总长须覆盖全文件。旧样例未记录偏移和长度，需重新采集分段证据。各段须在所属文件的请求窗口内，至少两段有重叠。混合档还须观察到分段和普通 PUT 的请求窗口重叠。缺失并发证据的轮次无效。

- 以首条正文 WRITE 开始至末条完成计正文，延伸到屏障后验位计持久化，首个客户端发起到最后确认计端到端。各档分别用总有效字节除以总时长，报告十进制 MB/s。逐轮另报最长 WRITE、命令间隙、组间间隙、屏障耗时和命令计数。组间间隙已含在全部间隙中。
- 每个组从末条 WRITE 下发至屏障后首次验位完成的时长取最小值，记为 `min_commit_ns`。每个成功文件的请求窗口至少达到此下限。全轮客户端窗口须覆盖持久化时长。只有一道屏障时，从第一个请求发起到最早成功也须覆盖持久化时长。这些必要条件只比较各自时钟测得的时长，不能证明逐文件的实际发布时间。
- 逐一检查每个客户端的状态、版本回读和耗时，以及三份命令跟踪。已知错误和缺失字段一起列入该轮的 `invalid` 原因。
- `drift_ppm` 是预先登记的容差，样例的 10000 表示 1%。`drift` 为后置速率除以前置速率再减一，按绝对值检查。仅用前置速率判定，逐档至少三轮有效配对，按未舍入整数时长比较。已知数据或可靠性错误判失败，即使同轮的对照缺失、条件不符或漂移超限。缺少证据、条件不符或漂移超限时列出轮号和原因，需复测，不得挑选最快轮次。

## 业务与资源记录

`small` 每档按 `bytes`（至多 1 MiB）、`concurrency`、`mix`（组合说明）和 `hot` 分开。仅当所有请求发起时均已装载、定位且可写才标为热会话。预先登记 `expected`，保留每次尝试的 `clients` 记录。所有小文件档中同一 `key` 和 `version` 的成功记录只能计一次。`concurrency` 须与全部尝试的实测并发峰值相同。按左闭右开区间统计，上次结束与下次开始同刻不算重叠。验收至少覆盖 4 KiB、64 KiB、512 KiB 与 1 MiB。

- 客户端使用同一单调时钟的 `start_ns` 和 `end_ns`，从发起计至最终确认或本次观察截止，含入口排队、网络、屏障与发布。填 `bytes` 和 `status`。成功 `ok` 要有 `key`、`version`、输入 `sha256`（小写十六进制）及按该版本完整 GET 后实测的 `get` 对象，核对其中同名字段和长度。对照轮次另填 `parts`，普通文件为 1。
- `failed`、`unknown`、`timeout` 和 `rejected` 全部排在成功之后。仅确定未派发的过载拒绝记为 `rejected` 并提供 `reason`，例如 `queue_full` 或 `queue_timeout`。不能仅凭 HTTP 503 推断。P50、P95、P99 各取向上取整的排名，落在未成功样本时为 `null`，热会话 P95 落在该区间或超过 5 秒即失败。每秒完成数用成功数除以整档墙钟时长。
- 每次可记录 `admitted`、`queue_ns`、`yields`，汇总接纳数、等待总量和最大值、让行次数。每轮 `managed` 或小文件档可报告 `buffer_peak_bytes`、`inflight_peak_bytes`、`rss_peak_bytes`、`checkpoint_ns`、`unload_ns`。观测不全时相应指标为 `null`。
- 同级 `copies` 按接收合并 `receive`、分段重组 `reorder`、摘要 `digest`、提交 `submit` 分别记录必要 `necessary` 和多余 `extra` 的 `bytes` 与 `calls`。每档按成功有效正文归一至每 GiB。只有实测为零才填两个 0。工具不产生运行时计数，也不能证明内核或 DMA 零复制。
