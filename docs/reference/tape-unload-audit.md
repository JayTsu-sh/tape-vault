# 受管归槽的跨句柄命令核对

`tools/tape_unload_audit.py` 只读取本地证据。它用实际发令线程和完整 CDB 区分服务探测与其他命令，分别检查装带至退带、归槽首次读取 DP Full 至退带两个区间。结果用于定位额外走带和排除错误的连续性假设。输出的 `authorization` 恒为 `false`。禁止将结果用于授予执行权、结清欠账或省去物理核验。

## 采集范围

采集前后分别用已核实的设备序列号、FC 路径和 H:C:T:L 确认同一驱动器。一个节点只允许一个已确认的访问地址。存在未覆盖路径、其他主机、设备重接或进程重启时不得将本轮用作完整对照。原始 ftrace 没有磁带 UUID、文件描述符、实际数据、残差或完整 sense，线程号也可能复用。另存原任务、卷、归槽计划、PR 状态、FDB 回执和介质检查结果。跟踪中的 READ(6) CHECK CONDITION 只计数，需另查原始 sense 和传输长度。

仅使用 mono 时钟、只含 SCSI dispatch start 和 done 的完整跟踪。保留 `entries-in-buffer/entries-written`，包括所有 CPU 的记录。不能先截取所需时间段再配对。使用原进程独立的 TID 和线程名表，不能从发出的命令倒推角色。采样期间核对进程和线程的存活期。

## 三节点装卸

```sh
python3 tools/tape_unload_audit.py home \
    --path A 15:0:0:0 run.a a.tids \
    --path B 15:0:1:0 run.b b.tids \
    --path C 15:0:1:0 run.c c.tids \
    --owner C --tid 5741 --dp-full 120011
```

- 每个前缀指向同一节点的 `.trace`、`.start`、`.end`。起止文件首行用 `(间隔纳秒, mono开始纳秒, 实时纳秒, mono结束纳秒)` 记录一次时钟校准，随后是英文 chronyc tracking 输出。单次采样间隔最多 10 微秒，两端同步误差估算和偏移变化分别小于 1 毫秒。其他节点窗口向两侧各扩 2 毫秒。该余量只用于本实验，不能证明中途时钟始终可靠。
- `.tids` 每行是数字 TID、空格和原现场 comm。只统计指定节点和线程的执行器路径。探测限定为该节点 `ltfsd-drive-pro` 发出的标准、80h、83h 三种既有成功 INQUIRY。其他线程即使发出相同字节也会单列。相同 CDB 同时在途且无法配对时停止。
- `--dp-full` 指向 DP 本代 Full 前导文件标记，由原计划和卷尾记录确认。前导标记块号至少为 4，标记加 3 后的 EOD 不得超过 u32 上限。仅支持一次装卸、固定分页、单记录 Full、双 VCI 更新的同代 IP 追平。核对原 DP Full、零计数屏障、旧 IP、IP 覆盖及屏障、两次 MAM、最终读回、PR IN 和位置查询。双分区 VCI 都应在各自更新前后读取，屏障后的 IP 核验及退带前都要有 VCR 读取。Full 两端的文件标记读取要求出现 CHECK CONDITION。命令顺序与状态不能代替对返回内容的核验。
- 固定分页归槽从首次带位预查开始计时，未命中也计入预查和重新定位。旧序列没有预查时从首次归槽 LOCATE 起算。重复检查、检查中断或预查未命中后缺少定位复核时拒绝样本。已识别预查的样本必须包含首次 DP EOD 后的带位复核。
- 允许归槽前有一次独立的按版本 GET。既支持直接定位正文，也支持此前有一次同代 DP Full 实读。固定块 READ 每批 4、8 或 16 块，须返回 GOOD，累计范围不得跨过该代 DP Full。原位读取要求 GET 恰好结束在起始标记，随后有新的 VCR、两个 VCI 及带位查询。工具只识别命令特征，无法读取带位响应或证明介质身份。恢复、分段索引以及其他归槽命令序列超出本工具范围。
- 无 GET 且周期 DP 刚完成回读的 A2 样本，按 DP EOD 定位及两次带位查询、单记录 DP 写入及屏障、两次属性写及回读、周期 Full 定位与逐记录验位、可选的一次完整空闲巡检和新一轮 VCR、VCI、带位检查区分两次同址定位。`periodic_readback_ms` 仅在识别出这段完整序列时报告周期 Full 的 LOCATE 开始至尾文件标记后验位完成的用时，不算入归槽首次 DP 核验。其他样本该字段为空，不能据此推断周期工作没有发生。需另核对客户端是否发过 GET 和原始 sense、实读长度及摘要。
- `dp_opened_in_place` 标记归槽是否从起始文件标记直接读取。`first_dp_ms` 从上述起点至首次定位 DP EOD 后的带位复核完成。缺少此复核的旧样本该字段为空。
- `layout.final_dp_eod_recheck` 表示在回到 DP 后观察到退带前的同区 SPACE 复核。要求两次末段 VCR 之间有 PR IN READ FULL STATUS 和原带位查询。早期样本可缺少 DP EOD 的 LOCATE 后首次查位，含 SPACE 的新序列必须保留这次查位。
- `prior_label_locates` 是归槽前分别定位两个卷标的次数，无法证明卷标已经完整读回。比较 `dp_label_locate_ms`、`ip_label_locate_ms`、`dp_return_locate_ms`、`unload_ms` 和 `full_to_unload_ms`。最后一项截至 UNLOAD 完成。机械手 MOVE 和业务端总耗时另计。

## 对照内核计数

```sh
python3 tools/tape_unload_audit.py sample sample.json
```

样本 JSON 包含 `serial`、`hctl`、原始 `trace` 文本、独立确认的探测线程号数组 `probe_ids`，以及 `first` 和 `last` 两组整数快照。每组依次记录 mono 纳秒、iorequest_cnt、iodone_cnt、ioerr_cnt、iotmo_cnt。快照应在同一 HCTL 无在途请求时读取，前后复读请求计数确认稳定。同一地址在首个快照之前及最后一个快照之后都须有配对事件。不得有命令跨过快照。其中正常服务的 INQUIRY 也会增加请求计数。每一条预期外命令都要按实际发起线程回查。

两种命令均在统计完成且未发现额外命令时返回 0，发现额外命令时返回 1，证据缺失或不支持的输入返回 2。装带至退带的原线程命令都核对状态。若 LOAD 返回 CHECK CONDITION，仍输出供排查的计时、原始装带状态、前段和归槽段的 READ 异常状态计数，但返回 2。缺少独立的 sense 和装带证据时，不能判定 LOAD 成败。内核计数仅覆盖该主机的 SCSI 设备，无法提供与 SG_IO 发令原子绑定的保护。归槽仍须满足[正式卸载与出库](../design/media-and-index.md#正式卸载与出库)的结清与执行权要求。

### 受控的 sg 独占对照

仅当样本带有 `exclusive` 时，`sample` 额外核对一次本机 `bsg` 序列号查询。以下是补充字段示例，时间与原样本使用同一台主机的 mono 时钟。

```json
{
  "pid": 7,
  "exclusive": {"sg": "sg2", "start_ns": 3000000000, "stop_ns": 5000000000, "second_errno": 16},
  "samples": [["/dev/bsg/5:0:0:0", 21, 0, "", "01800003414243"]]
}
```

- 采集端记录服务进程号、独占打开成功后和关闭前的纳秒时间、再次非阻塞打开同一 sg 的错误号。要求 `EBUSY`。从 sysfs 独立核对两入口的设备映射和序列号，确认进程存活及发令线程身份。跟踪本身无法证明这些前提。
- `samples` 只含一个五元组，依次为 bsg 设备路径、查询子进程号、退出码、诊断文本、原始 VPD 80h 响应的十六进制。只接受本次 TD8 采集格式，长度与实际序列号精确相符。诊断文本允许为空字符串，非空时须为原始 sg_raw 成功诊断且报告的传输字节数与响应一致。按节点内 SCSI 地址、独立线程号、完整 CDB 和完成状态匹配，查询首尾必须在独占区间内，距两端各超过一微秒。
- `sg_exclusive` 输出独占区间、第二次打开被拒及查询耗时。独立查询仍计入 `unexpected`，有效对照退出码为 1。缺证或相互矛盾时返回 2。没有 `exclusive` 的旧样本不判断独占。

## 归槽阶段时间报告（#355）

在项目根目录运行 `python3 tools/tape_return_report.py A2 <批次>.move.events <批次>.csv`。只接受完整的本地采集文件。事件为从客户端前置查询、原 media-move 请求、轮询至最后一次库存确认的 JSON Lines。命令表同目录下的同名 JSON 提供 arm、return（秒）、三节点 clock 漂移（微秒）及各阶段的命令数 total、时长 s（秒）。使用已校准到共同时间轴、排除丢失事件的原始导出；工具不做跨机校时。表名必须与批次匹配。

CSV 使用 offset_s、duration_ms、node、device（前台为 TD8 或 robot，后台探测还可包含 HH8）、source（fg 或 bg）、cdb_hex、status、phase。区分独立周期 dp、归槽时联合写 DP 的 forced_dp、强制 ip 和 unload（含 MOVE）。同卷场景须由原任务的 FDB 证据指定，A1 为增量结尾，A2 为仅欠 IP，A3 有尚未覆盖的发布，B-read 和 B-write 分别表示已结清的读卷与写卷。命令表无法独立区分 A1 与 A3 或签发设备证明。索引写入样本限定完整的双分区 VCI 写入及回读，差异修复、未知结果与多次尝试须另行复核。

`return_commands` 按采集到的设备分列归槽窗口内发起的前台命令数（`fg`，含 PR 查询）和后台探测数（`bg`）。只计 `forced_dp`、`ip` 和 `unload`，排除更早的周期工作。`forced.observed_partition_changes` 只计这段时间内 TD8 前台相邻两次 LOCATE 的目标分区变化。首次 LOCATE 之前的带位未知，同区 SPACE 不算跨区。采集文件没有独立的 CPU 和 FDB 计时，`cpu_s` 和 `fdb_s` 均为 `null`。

先按所有命令的发起时间和客户端归槽起点核对阶段，再过滤探测和归槽前的工作。所有场景的归槽窗口都不允许混入早期阶段的命令。前一阶段跨入归槽的 TD8 命令只允许成功的已知后台 INQUIRY。归槽准备标为 `ip`，A1、A3 在此前还有 `forced_dp`。退带阶段须从原 UNLOAD 开始。原任务的首次成功响应必须覆盖 MOVE 完成时刻，之后的轮询须保持成功且回执一致。机械手的 MOVE 地址还须匹配该回执及首尾库存。

仅采集归槽时，双精度秒时间戳相减可能使采集时长略短于客户端纳秒记录。只有差值不超过末次时间戳的一个双精度间隔、从首尾客户端事件能重算出相同的 `begin` 和 `end`、两者之差同时等于 `return` 和 `stages.all.s` 时，才从零计归槽起点。此时阶段表除 `all` 外只允许该场景的归槽阶段，所有记录（含后台探测）须满足 `0 <= offset_s < stages.all.s`。若记录了 `ip` 阶段，各归槽阶段时长之和也须等于采集时长。报告仍使用客户端纳秒记录计算全程。

原请求的 `library`、`namespace` 须与各次响应的 `library_serial`、`namespace` 一致。首尾库存中的 `tape.assignment` 如有带库、命名空间、卷或条码，须与原任务一致。

原任务记录带有 `execution.plan` 时，原驱动器、目标存储槽、归位地址和条码须与回执一致，计划不能改变。按原地址表将目标元素换算成从 1 起算的槽号，与末次库存的 `location.home_slot` 核对。首尾库存带有位置明细时，分别核对驱动器和归位槽的元素类型、地址和条码。回执保留的 `move_command` 和 `unload_command` 须与轮询中观察到的命令一致。

`scenario_source` 恒为 `operator`。逐次检查原任务中的 `execution.unload`，卷、命令与写入代次不能变化。能绑定原卷和退带命令时，`writer_epoch` 显式为空对应 `unload_role=reader`，有效驱动器写入代次对应 `writer`。读者仅能报告 B-read。角色与所选场景冲突、已确认结清后回退或仍未结清即开始搬带的样本会被拒绝。`unload_settled=true` 表示曾观察到原退带结清，首次结清响应不能早于 UNLOAD 完成。缺少对应证据的字段为 `null`，不得按已核实的角色或结清证明统计。终态可能不再携带退带明细，须保留轮询历史。

在共同时间轴上，强制 WRITE、文件标记、零计数屏障和属性写入须在原归槽 POST 发起之后。独立查询可早于 POST。若 MOVE 开始后才发起的轮询仍返回原退带未结清，则拒绝样本。轮询可能跨越 MOVE，无需在 MOVE 前观察到结清响应。

A2 只支持一次 IP 单记录提交。紧凑序列依次定位 IP 块 4、写前导标记、写索引、写尾标记、零计数屏障、读 VCR、按 IP 和 DP 顺序分别写入并回读 VCI，随后退带。这仅能核对提交动作。历史固定分页轨迹还要核验原 DP、DP 屏障与复读、旧 IP 实读、再次定位 IP 块 4 后覆盖、屏障后实读、双分区 VCI 更新前后的读取及退带前复核。原 DP 的命令目标由轨迹提取，须另与原 FDB 计划核对。B 场景仅接受已识别的只读准备和退带，禁止写入或补发屏障。

A2 的 SG 轨迹也可以在准入后立即定位 DP 块 2 读取卷标，再定位本代 DP Full 前导文件标记。此时须在 DP 屏障前后两次定位同一起点，随后直接定位 IP 卷标。实读旧 IP 后重新定位 IP 块 4，核对模式及带位，再写入前导标记、索引与尾标记。零计数屏障前后各查位一次，随后回读 IP、核对 VCR、逐区读取、写入并回读 VCI，最后依次复读 IP 与同址 DP。各次 Full 实读都须在起点定位后、每条记录读取后及 EOD 定位后查位。退带前仍须核对 PR 和同区 SPACE 复核。卷标定位计入命令和耗时，缺失、重复或错序的查位均不接受。

A2 和 A3 完成 DP EOD 定位、查位和 VCR 读取后，旧轨迹按 READ POSITION → VCR → UNLOAD 收尾。新增的 SG 复核按 READ POSITION → SPACE(6) 到 EOD → READ POSITION → VCR → UNLOAD 收尾。SPACE 只允许在 `ip` 末段出现一次。核对动作顺序时略过穿插的 PR 查询，保留其状态、计数和经过时间。缺少任一次查位、VCR 或出现多余动作时不能认定该复核。`forced.final_dp_eod_recheck` 表示退带前观察到完整的同区 SPACE 复核，A1 仍按下述独立顺序识别。该字段为 `false` 只表示未观察到这项动作，不证明可以省略卷尾核验。

`client_s` 是客户端全程。起点至首条驱动器归槽命令的 `client_to_drive_s`、随后至退带开始的 `before_unload_s`、`unload_s`、`wait_move_s`、`move_s` 和搬带完成至库存确认的 `move_to_client_s` 互不重叠。`client_edges_s` 是首尾两项之和。离线函数缺少共同时间轴时，仅能比较相对时长，首尾单项为 `null`，不接受夹带其他请求阶段的轨迹。命令行始终要求配套采集 JSON。`periodic` 在归槽窗口之外。`forced` 内的定位、VCR 命令、属性写命令和两写区间用于细分观察，不能再次加到全程。缺少周期记录时 `periodic` 为 `null`。命令次数为零表示观测区间未发生，无法形成区间时秒数为 `null`。依据该报告不得省略独立的执行资格、实物或命令完整性核验。

冷、热请求之间的 `firstdp` 单独报告为 `first_periodic`，末次 `dp` 仍报告为 `periodic`。两段分别核对前导文件标记、单条变长索引 WRITE、尾标记、零计数屏障、直接 VCR 基准及双分区 VCI 先写后读的完整命令。缺失或乱序时拒绝样本。对于可识别的连续单记录 DP 收尾，`dp_end.vcr_after_position` 标记末次直接 VCR 查询在实际卷尾定位和查位之后还是之前，`locate_s` 只计该次定位，`from_vci_readback_s` 从第二份 VCI 回读结束计至该段最后一次 PR IN 完成。两者均已包含在本次下刷内。缺少末次预留检查或无法确认收尾顺序时 `dp_end` 为 `null`。跟踪只核对命令与时间，属性值、实际位置和 PR 内容仍由服务核验。

### A1、A3 联合提交计时

归槽先于周期计划封存，且能从原计划和 FDB 结清历史确认同次提交了 DP Full 与 IP Full 时，从归槽开始到定位 IP 并准备写入前导文件标记之前的命令标为 `forced_dp`，从该次 LOCATE 起标为 `ip`，从 UNLOAD 起标为 `unload`。原写驱在 DP 屏障后两次定位 IP 块 4 时，第一次用于实读旧 IP，仍归 `forced_dp`。第二次才是 `ip` 起点。独立周期的 `dp` 仍只计归槽之前，不能把强制 DP 算作周期。命令审计只核对计时所需的动作和顺序，实际代次、两份索引内容及回指仍须核对原计划、服务和介质证据。

联合提交的 CSV 须按命令发起时间排列，所有前后台命令一起分段。工具按客户端归槽起点、IP 写入定位和 UNLOAD 核对各段边界，采集时间允许 10 微秒的舍入误差。最后一次定位 DP EOD 前允许只读准备，包括 A1 核对旧 DP/IP 时的定位和读取、非分页计划再次验位。准备时间计入归槽全程。若窗口起点恰逢一次驱动器空闲轮询，去掉穿插的 PR IN READ FULL STATUS 后，须以 TEST UNIT READY、TapeAlert、写保护及两区容量的完整查询序列开头。只在 DP 准备阶段接受这一轮询前缀，截断、乱序、重复或夹有其他动作的样本另行核验。

本报告的联合提交仅支持无需 ALLOW OVERWRITE 的 TD8 样本，每分区一条变长索引 WRITE，DP 写前定位 DP EOD，IP 写前定位 IP 块 4，各区按前导标记、索引 WRITE、尾标记、独立零计数屏障的顺序提交。多记录、缺失定位或重复提交的样本须另行分析。`forced.joint` 下 `dp_write_to_barrier_s` 与 `ip_write_to_barrier_s` 各从 WRITE 开始计到该分区零计数屏障结束，包含尾文件标记。`between_s` 从 DP 屏障结束计到 IP WRITE 开始，含跨区定位和 IP 前导标记。

A1 在 DP 封存前及退带前可在已确认的 DP 上用 SPACE(6) 到 EOD，随后仍须查位。报告只在对应的完整复核序列中接受该命令。维护段的 `eod_spaces` 和 `eod_space_s` 分列这类复核的次数和总耗时，`positioning_s` 合计 LOCATE 和这类 SPACE，未包含反向跨文件标记的 SPACE。

`forced.joint.after_vci` 从第二条 WRITE ATTRIBUTE 返回计到 UNLOAD 开始（`until_unload_s`）。`path` 以 IP（0）为起点，随后只记录目标分区改变的 LOCATE，DP 为 1。`crossing_s` 是这些跨区命令的累计时长，`same_partition_s` 单列同一分区内的 LOCATE 耗时，`eod_space_s` 单列此区间内复核 EOD 的 SPACE 耗时。`barrier_partitions` 按发令顺序记录这一阶段零计数屏障所在的目标分区。它们不计入首次 DP/IP 提交。`path` 只反映命令的目标，不能证明实际带位或允许跳过核验。

为了看清等待是否转移，`forced.joint` 还给出以下观察区间。各项均已计入全程，不能与其他阶段相加。穿插的 PR IN 保留在经过时间内。命令序列不匹配时对应字段为 `null`，不能按零耗时处理。

- `writer_crossings` 对 A1 原写驱以 DP 为起点，累计归槽准备至退带的实际目标分区变化。必须先留在 DP 完成其屏障，再进入 IP，最后回 DP。多一次往返、未回 DP 或顺序不符均拒绝该样本。装带和冷 PUT 另行核算。
- `vcr_recheck_s` 分列封存前、覆盖旧 IP 前、双区实读后三次查询的命令耗时。若原写驱在归槽准入已使用列表复核，另报 `admission`，要求最近一次周期 DP 记录包含屏障、直接基准、两区 VCI 写回和实读、定位前直接复核、卷尾定位及查位和末次 PR。准入还须按序读两区 VCI，并在准入后和封存前实读同一原 DP 增量及末端。若最近的周期 DP 与归槽之间还夹有标成其他阶段的前台命令，拒绝借用该基准。缺少该次周期记录时不能把归槽列表当作直接基准。对照原先直接读取的完整轨迹和从属性 0x0007 开始的列表复核，分别检查直接基准、两区屏障、VCI 写入和回读、SPACE 与实读顺序。`forced.listed_vcr_reads` 仅统计列表次数，`forced.vcr_s` 包括直接查询与列表复核。列表轨迹缺失完整核验时拒绝，旧轨迹证据不全时复核耗时为 `null`。时间报告只核对命令顺序及状态，实际返回的属性值由服务严格核验。
- `old_ip_check_s` 仅记录 A1 原写驱从首次定位旧 IP 块 4 到核验实际 EOD、查位及复核 VCR 完成的时间。此时本项及 `to_ip_label` 都已计入 `between_s`。
- `to_ip_label` 用于 A1 先读 DP 的核验，包括原写驱在 DP 屏障后经 DP 卷标去往 IP 的区间。控制器先读 IP 时此项为 `null`。在单记录 DP 基线的定位、读取和尾标记后，从去卷标的第一个 LOCATE 发令，计到 IP 卷标 READ 完成（`elapsed_s`）。要求后续定位 IP 块 4。若途经 DP 块 2，必须有对应 READ。`via_dp_label` 表示本段是否经过 DP 卷标，`dp_locate_s` 与 `ip_locate_s` 分别记录两次定位时长。直达时前者为 `null`。仅识别发令顺序，不能根据此字段证明同一装载内曾获得或仍持有卷标证明，亦不能推断替换路线的净收益。
- `dp_readback` 要求属性更新后先从 IP 块 4 实读到 IP 卷尾并查位，随后直接去 DP 索引起始标记，或先去 DP 块 2 实读卷标。两区均须看到前导标记、单条索引、尾标记、各次查位和 EOD 定位，DP 结束后还须有 VCR 读取。仅当窗口唯一时报告。`via_label` 指该窗口是否读了 DP 卷标，`opening_block` 是前导标记的命令目标。从首次去 DP 的 LOCATE 开始，至 DP EOD 定位后的 READ POSITION 结束为 `to_position_s`，其中定位命令累计为 `locate_s`。
- `dp_exit` 从退带前最后一次定位 DP EOD 后的 READ POSITION 结束计至 UNLOAD 返回，输出 `until_unloaded_s`。识别留在 DP 复核 VCR 和位置，以及转至 IP 卷尾、回退文件标记并实读 IP 后退带两种完整结尾。`unload_partition` 是由发令顺序判断的预期分区。若退带前再次用 SPACE 复核 DP EOD，计时从该次 SPACE 后的查位结束开始。包含这次复核的完整耗时另看 `after_vci` 与 UNLOAD，不能只比较 `dp_exit`。

这些区间只描述时间和命令形态。原始 sense、实传长度、物理位置、同次装载身份和索引一致性须另行核验。

### v1.4 历史回放范围

本次逐轮回放 38 份完整 TD8 历史记录，覆盖 A1 11 轮、A2 5 轮、A3 2 轮、B-read 20 轮。把 20 轮 B-read 逐一改标为 B-write 均被拒绝。B-write 仅有软件构造用例，缺少实带样本。上述回放跨版本、负载和带位，未形成同条件配对，不据此推算收益或证明主线具备相应优化能力。

38 轮归槽窗口的各设备前后台计数逐一与采集 JSON 相符，其中 TD8 共 5793 条前台命令和 25682 条后台探测。7 轮 A1 在退带前使用 SPACE 到 EOD，历史 A2、A3 未观察到新增的退带前 SPACE。另对 5 轮 A2 和从 DP 退带的 1 轮 A3 在内存中插入 SPACE 及后续查位，报告均识别出新增复核，TD8 前台多两条命令，观测到的分区变化次数不变。这只验证离线解析。新路径的实际命令、执行权和耗时仍需实带验证。

`post_barrier_vcr_s` 只计最后一次索引屏障后、属性写前的 VCR 读取。`vcr_s` 为该阶段所有 VCR 读取的累计时长。`observed_span_s` 是首尾前台命令之间的观察区间，不能推算全部驱动器占用。本回放格式对应约两秒轮询的历史采集器，拒绝超过三秒的未解释客户端空档。其他采样频率和缺失时间证据的轨迹需独立核查。

## 两次只读装载的计数对照

```sh
python3 tools/tape_reader_load.py 15:0:0:0 first.jsonl first.trace second.jsonl second.trace
```

只读本地采集文件。适用范围限于同一主机、同一次系统启动、同一地址的 TD8 固定 8 MiB 冷读对照。事先独立核对主机、驱动器、卷和执行权。每轮都应有完整 mono 跟踪，驱动器原线程先装带、实读 IP 卷标、定位 DP、分四批读正文、恢复模式，采集后实读 IP 卷标并退带。工具仅核对执行节点上指定地址的命令。装卸窗口外，原线程只允许就绪检查和成功的 PR IN FULL STATUS。整个跟踪中，其他线程除本次采集只能出现已知的成功 INQUIRY。需另行确认探测线程、其他节点、驱动器与机械手身份、实际带位、原版本摘要、FDB 回执和到槽结果。

每份 JSON Lines 有两组各七行的独立采样。每组依次为 PR IN FULL STATUS、LOG SENSE 页 14h、从 0003h、0400h、0009h 开始的三条 IP READ ATTRIBUTE、同页 LOG SENSE 和同型 PR。每条命令独立发起。每行包含十六进制 `cdb`、发令线程 `tid`、调用前后的 mono 纳秒 `start` 与 `end`、退出码 `rc`、原始成功诊断 `status` 和十六进制响应 `data`。PR 行只记录原 56 字节响应的 SHA256，摘要仅比较字节相等，持有者须独立核实。其余命令分配长度均为 4096。限定该设备的计数格式、8 字节 VCI 内 VCR、IP 块 5，不兼容的采样拒绝比较。

输出两次装载的计数差值、IP 代次与 LOAD 状态。按轮列出召回及归槽前两次 IP 卷标读取的状态（`label_read_status`）和 CHECK CONDITION 次数（`label_read_checks`）。差值为零、负数或跳变仍按观测值报告，任何差值均不提供连续性证明。`authorization` 恒为 false。退出码 0 仅表示完成对照。LOAD 或任一卷标 READ 返回 CHECK CONDITION 时仍输出对照，退出 2，必须独立核对原始 sense 和实传长度。证据缺失或冲突（包括 JSON 行中的重名字段）时退出 2，不输出对照。
