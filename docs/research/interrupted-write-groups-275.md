# 原组中断恢复与提交核验

2026-12-26，基线 `769d7d51`，对应 [#275](https://github.com/JayTsu-sh/tape-vault/issues/275) 和 [ADR 0009](../adr/0009-managed-put-deferred-ltfs-index.md)。本轮仅涉及实验 v3 原组。沿用原预约和回执的身份，没有新增文件操作标识。

## 未登记持久证明

测试采用本机回环地址和新建临时目录的单进程 FoundationDB 7.3.78 内存集群，以及模拟带库。每个用例预约三个文件，每个文件两条 512 KiB 记录。以模拟带实际 DP 末索引后的起点 B 表示记录号。B+3 对应规格算例的 EOD 1003。复位前让指定记录保留在模拟介质上，复位后重新建立 PR 和 FDB 写入轮次。测试丢弃原本地卷，旧轮次接管时设备命令数为零，新轮次连续接管两次均未发送 WRITE、WRITE FILEMARKS 或 WRITE ATTRIBUTE。所有原成员查询仍为 Pending，旧执行者和普通恢复均无法撤销原预约。

| 用例后缀 | 中断范围 | 观察结果 |
|---|---|---|
| `empty_eod_does_not_authorize_cancellation` | 首条 WRITE 前 | EOD=B，不能排除迟到命令 |
| `rechecks_real_prefix_and_keeps_every_member_pending` | 第四次 WRITE 主机超时 | EOD=B+3，核对第一份文件和第二份文件前一条的实测 SHA-256，再破坏第一条记录，拒绝核验 |
| `before_barrier_freezes_full_tail` | 末条 WRITE 后、屏障前 | EOD=B+6，三份摘要匹配，持久性未确认 |
| `unknown_barrier_never_reissues_it` | 屏障主机超时 | EOD=B+6，拒绝补发屏障 |
| `unknown_end_never_infers_durability` | 屏障成功后 READ POSITION 主机超时 | EOD=B+6，不推断原组已持久 |

在独立进程中逐项运行。只设置指向新建隔离数据库的 `FDB_TEST_CLUSTER`。其余 FDB 及真实设备不在测试范围内。

```sh
for suffix in empty_eod_does_not_authorize_cancellation \
    rechecks_real_prefix_and_keeps_every_member_pending \
    before_barrier_freezes_full_tail unknown_barrier_never_reissues_it \
    unknown_end_never_infers_durability
do
    cargo test --locked -p tape-rs --features fdb --lib "interrupted_group_$suffix" \
        -- --ignored --test-threads=1 || exit 1
done
```

## 已登记证明、未收到回执

在 16 成员原组发布成功、检查点尚未结清时，分别移除第二个成员的真实布局绑定、必需标记、布局进度、唯一布局分片、文件占用、inode、卷倒排或 head。此前删除布局进度仍能查到首成员成功，删除文件占用仍能重放成功。修改后，首成员的结果、进度、原回执、整组发布重放及检查点都拒绝这些缺失，设备命令数不变。另删除第二个成员终态、把该终态改成普通成功或删除其原上传回执，三种查询、重放和检查点也都拒绝，恢复证据后原组正常结清。结清后保留窗口允许前进，核对历史时不再要求其他成员的终态仍可查询。另插入多余布局分片，首成员结果和发布重放均拒绝。破坏第二个成员第一张摘要页，三种查询均拒绝确认。原预约存在时及结清后分别将首成员的延迟终态类别改成普通成功，三种查询均拒绝确认。恢复证据后查得原文件版本 1，再次发布返回整组 AlreadyApplied，设备命令序列不变。恢复检查点后逐份回读内容并查询原结果。测试模拟调用方丢弃事务返回值，不模拟 FDB 客户端与集群之间的丢包。

下列隔离用例逐项通过，命令形式与上文相同，过滤名使用表中全名。

| 用例 | 覆盖 |
|---|---|
| `deferred_body_execution_publishes_before_full_and_settles_original` | 持久化前 FDB 不可达、未完成发布、发布冲突、回执丢失、摘要页损坏、重入和结清 |
| `direct_replica_members_publish_parent_only_after_both_and_recover_deferred_indexes` | 两成员齐全后发布父对象，原布局回读和索引恢复 |
| `ordinary_stream_publishes_unaligned_body_after_s4` | 原普通流式非对齐写入 |
| `segments_remount_and_resume_without_rewriting_confirmed_prefix` | 原实验顺序分段恢复回归 |
| `immutable_proof_replay_rejects_other_receipt` | 相同证明重放、冲突回执拒绝 |
| `concurrent_body_admissions_conflict_and_only_original_can_replay` | 并发原正文范围冲突 |
| `ordered_admission_group_conflicts_with_other_batches_and_sealed_members` | 顺序原组冲突与封存后拒绝扩组 |

另执行 `cargo check --locked -p tape-rs --features hardware-fault-tests --lib`，以及 `cargo test --locked -p tape-rs --features fdb --lib` 加过滤名 `managed_catalog::reservation` 和 `upload_receipts`，分别通过 16 项和 1 项软件测试。三个需隔离 FDB 的忽略项已按表中名称逐个运行。

## 验收边界

- 软件测试验证已有完整持久证明的顺序恢复。隔离 FDB 验证真实事务与预约。模拟带验证上述复位、EOD、记录读回以及命令轨迹。
- Holo、VTL、物理带库和独立 LTFS 互读未执行。模拟设备不证明固件对掉电、延迟错误或迟到命令的实际行为。
- v3 缺少独立的未派发证明，临时分段证明也可能不完整。无法安全自动撤销、补写或补发结果未明的屏障。并发 Range、共享记录和跨副本故障注入仍需按各自协议验证。

## 补充分段证明 v1

基线 `8e67c83d`。沿用上述新建隔离 FDB 及模拟驱动器。新用例仍有三份原预约，第一份两条记录，第二份各记录内容不同。测试按不超过 70,003 字节的碎片提供输入，实际物理记录固定为 512 KiB。除另列的正常发布测试外，过滤名均带前缀 `interrupted_group_`，在独立进程按上文命令逐项运行。

| 用例后缀 | 验证 |
|---|---|
| `checks_original_chunk_and_record_prefix_after_takeover` | 写 3 MiB 文件时，先暂停供应第二块，独立 FDB 读确认首块页已提交。第六条 WRITE 超时，首个 2 MiB 块和末尾 1 MiB 短块的摘要与输入一致。物理 EOD 仅含前五条，接管两次均只确认 2.5 MiB |
| `checks_first_chunk_after_record_1`、`_2`、`_3` | 首块内每种 EOD 分别确认 512 KiB、1 MiB 和 1.5 MiB。篡改最后一条已观察记录均拒绝 |
| `checks_prefix_across_segment_pages` | 第 130 条 WRITE 超时，跨越 2 MiB、64 MiB 和出错尾批，验证连续的 129 条记录 |
| `fails_on_conflicting_segment_write` | 预约后插入冲突页。异步落页失败，原值未覆盖，拒绝屏障和发布 |
| `requires_original_segments_before_barrier` | 临时页成功提交后移除。在屏障前核对上传时的页链指纹，拒绝屏障和发布 |
| `deferred_body_execution_publishes_before_full_and_settles_original`（无前缀） | 16 成员组在第二个文件产生证明，后续滚动扩组。登记前可见临时页，登记后已回收，长期证明仍支持发布、读回及结清 |

第一项修改前只返回部分文件的实测 SHA-256。修改后，相同页在原轮次重放幂等，冲突页和重新申请已有进度的原组均被拒绝。接管后旧执行者即使重放相同页也失败。移除尾页只确认前 2 MiB，已观察但无证明的 512 KiB 单列。移除全部证明时回到旧 v3 只读限制。仅移除首张页、错版、截短、内容损坏、错偏移和错成员均在设备命令前拒绝。所有未登记场景保留原预约。模拟主机错误和删页用于覆盖中断及证据缺失，没有对真实设备执行操作。

### 附加开销

以下按编码和边界计算，未在硬件上测吞吐。每个 2 MiB 整块沿用已有一次终结结果，另终结三个 SHA 状态副本。每页至多 128 份摘要和 41 字节头部，即 4,137 字节。单文件正好 1 GiB 时，正常上传在 2、64、128、…、960 MiB 形成 16 页，增加 16 个异步写事务，合计 62,096 字节值，不含键与事务协议。末页正常结束时省略，出错最多另尝试一个写事务。成功且不超过 2 MiB 的文件没有额外写事务。跨文件计数按每个文件分别计算。

原预约事务内增加一次有界范围检查。屏障前和持久证明登记事务各读取一次完整临时页链，均复用现有事务。单次读取的摘要总量受整组 64 GiB 限额约束，最多 4 MiB，另计页头及键。每请求最多返回 32 页并探测下一页。写线程与队列仅处理摘要，额外在途数据为采集中、排队中、写入中各一页及编码开销。每页事务超时 2 秒，未自动重试。未提交页、缺失输入、未确认屏障和实际卷尾之外的范围一律不能放行。

### 分段证明实测

在上述隔离 FDB 和模拟带用例中设置 `RUST_LOG=tape_rs::managed_catalog::reservation::body_admission::durable::segment_proof=info` 并加 `--nocapture`。仅在有分段页计划时按成员汇总一次。入队耗时是全部页发送至有界队列的总耗时，收束耗时是调用方等待线程退出的耗时。二者均在 FDB 事务外计时，不按记录或 WRITE 采样。下表记录单次运行，含调度波动，不作为生产吞吐或延迟基线。

| 第二个成员 | 证明覆盖字节 | 计划事务 / 页值字节 | 已建事务 | 已确认新增事务 / 页值字节 | 入队 ns | 收束 ns |
|---|---:|---:|---:|---:|---:|---:|
| 3 MiB 输入，正常登记持久证明 | 2097152 | 1 / 169 | 1 | 1 / 169 | 3941 | 256745 |
| 3 MiB 输入，第六条 WRITE 超时 | 3145728 | 2 / 274 | 2 | 2 / 274 | 13416 | 35460452 |
| 66 MiB 输入，第 130 条 WRITE 超时 | 68157440 | 3 / 4283 | 3 | 3 / 4283 | 52448 | 33114986 |
| 首张页冲突，写入线程停止 | 0 | 2 / 242 | 1 | 0 / 0 | 13937 | 8451 |

计划事务按实际尝试入队的页计数，含中断后尝试保留的尾页。冲突时线程可能在尾页入队前停止，计划数会随调度变化。覆盖字节按从偏移 0 开始、经 FDB 确认的连续证明统计。已有同值页可计入覆盖，未确认的提交不计入新增。证明仅对应原输入，不能据此推算卷尾。例如第六条 WRITE 超时时，实际回读只核实 2.5 MiB。
