# 受管写入软件采样（#284）

环境：仅真实隔离 FDB 和内存模拟带。采用现有 `run_body_execution` 装载、LTFS 初始化、目录导入、PR、写入者绑定和卷尾核验夹具；再经过普通 HTTP 正文接收、Range Session 乱序窗口、滚动提交组、正文预约、实际模拟 WRITE、屏障、FDB 发布及原结果查询。通过已发布 FDB 布局从模拟带完整读回并校验 SHA-256。

本夹具的入口在 HTTP 正文接收层。没有启动 HTTP 服务、真实 TCP 客户端或完整驱动器执行 actor；请求准备在计时前完成，测试先让各成员在有界接收窗口达到可取数状态。因此 `fixture_release_to_receipts_ns` 仅是夹具释放至 FDB 原结果确认的墙钟时间。实际 HTTP 准入、业务端到端 P95、原生设备吞吐及 #105 长流必须独立测量。模拟带保存每个数据记录，输入也驻留内存；进程 RSS 包含模拟介质、输入、测试栈及 FDB 客户端，不能代表生产正文内存预算。

## 运行

在已启动的独立测试 FDB 上，每档使用独立测试进程和私有 namespace。确认 `FDB_TEST_CLUSTER` 指向本地临时测试 FDB。需要当前项目支持的 FDB SDK 和构建环境。

```sh
export TAPE_RS_SOFTWARE_PART_MIB=8
for workload in single256 single2g multi range mixed; do
    TAPE_RS_SOFTWARE_WORKLOAD=$workload \
        cargo test --lib --features hardware-fault-tests managed_write_software_acceptance \
        -- --ignored --nocapture --test-threads=1
done
```

每轮输出一行 `SOFTWARE_ACCEPTANCE {…}` JSON。档位结构和 [#283 离线工具](tape-write-report.md) 相同；默认每段缩小到 8 MiB。将 `TAPE_RS_SOFTWARE_PART_MIB` 改为 256 才对应完整规模（256 MiB 单文件，2 GiB 单文件，8×256 MiB 普通文件，8×256 MiB Range，4×256 MiB 普通文件及 4×256 MiB Range）。需保留失败样本及未完成档位。

## 观测口径

- `body_write_ns` 从实际模拟器首条正文 WRITE 进入至末条正文 WRITE 返回。全部 WRITE 的 GOOD、返回字节和正文总量逐项断言，原命令 CDB、传输方向、请求缓冲长度（读/写）、完成状态、时钟及已传输字节保留在 `commands` 中。
- `after_last_write_to_receipts_ns` 包含屏障、末端核验、目录发布及原结果查询。该路径尚未执行 DP/IP 收尾。命令时序可独立核对，不将屏障或额外等待计入 WRITE ioctl 时间。
- `receive_overflow_copy` 仅计接收碎片溢出至对齐缓冲的显式 payload 拷贝；`direct_reader_copy` 计 DirectRecord 向读者缓冲的显式拷贝。按 `bytes / 有效正文总字节 × 1 GiB` 归一。Range 重组、摘要内部和提交阶段的其他复制量仍为 null。不能据这两处计数证明完整应用零额外复制。
- 两个 channel elapsed sum 分别累计 DirectSender 正文记录发送（不含最终 EOF 发送）和 DirectReader 接收（含 EOF 接收）channel 调用的墙钟时间，包含立即返回成本及背压等待；不同请求可以重叠，不等同于 HTTP 准入或业务排队时间。
- `range_original_bytes` 统计 Range 按文件偏移顺序交付到正文接收层的原始切片字节数。夹具保留不可变输入，对每个交付页核对原分配地址、偏移及范围，并核对累计量覆盖所有分段文件。替换成内容相同的新页也会失败。未观测时为 null。此项不推断中间临时复制、摘要或内核行为。
- `transfer_start_bytes`、`transfer_peak_bytes`、`transfer_end_bytes` 分别为进程内对齐传输缓冲在采样开始时、窗口内最高点和结束时持有的底层 Vec 容量总和，包含对齐余量。已有缓冲计入起点，交换所有权不重复记账。采样从释放写入夹具前开始，到各生产者退出且核实原回执后结束，不计随后版本回读。每个测试进程只跑一个样本，避免混入其他并发操作。
- `process_lifetime_rss_peak_bytes` 记录 Linux 进程 VmHWM。传输缓冲统计未覆盖网络页、模拟介质和全部在途内存，`resource_peak_bytes` 仍为 null。
- #283 的真实 ftrace 对照判定继续采用原工具。这里不构造虚假的核验对照或生产延迟；`raw_drive_baseline`、`meets_90pct`、`small_p95` 与 `hardware_acceptance` 保持 null。

TD8 现场：需要单独授权、固定驱动器/介质、100GbE 业务路由及计数、同条件隔离写前后各三轮、完整原始追踪及版本回读、四档 90%、四种热小文件尺寸按并发分档的 5 秒 P95，以及应用复制/资源高水位的完整计量。最后执行安全 DP/IP 收尾及独立 LTFS 互读；保持 #105 长流、连续读取和版本无回退验收。

## 2026-12-26 本地结果

基线 `38a3f097`，含传输方向和请求长度修正的夹具 `3264b2e4`。Rust 1.100.1，FoundationDB 7.3.78，未优化测试构建，最终测试二进制 SHA-256 `e0baf35007f0f7be9272b31af4d35534a33a5fae9688850384e5f25d8e821020`。每次启动独立本地单机内存 FDB 并在结束后停止。修正后的两轮缩小规模样本顺序执行，共十次成功；秒数仅用于诊断。实际模拟传输方向及请求长度的独立回归通过。完整命令原始记录、各轮字节、复制量和核验结果见[采样 JSON](../research/write-software-acceptance-20261226.json)。

下表取第二轮。每档均取得原结果、完整读回验证、一次非立即零计数 WRITE FILEMARKS、其后一次或多次成功 READ POSITION。

| 档 | 有效正文 MiB | WRITE 次数 | 正文窗口 s | 末条 WRITE 至原回执确认 s | 进程 VmHWM MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| 单文件（8 MiB） | 8 | 4 | 0.629 | 0.311 | 105.1 |
| 单文件（64 MiB） | 64 | 8 | 5.866 | 0.745 | 229.3 |
| 普通并发文件（8×8 MiB） | 64 | 32 | 8.245 | 2.147 | 221.9 |
| 单文件并发 Range（8×8 MiB） | 64 | 8 | 5.940 | 0.726 | 230.2 |
| 混合（4×8 MiB，另一个 4 段 Range） | 64 | 20 | 7.969 | 1.110 | 222.7 |

所有缩小规模样本 `direct_reader_copy` 为每有效 GiB 复制 1 GiB，`receive_overflow_copy` 为零次、零字节。在当前测试碎片分布下，两处计数的结果一致。其余复制、生产预算、热小文件端到端 P95 和 TD8 90% 暂缺证据。已有混合及 17 成员分页组的隔离 FDB/Sim 回归各通过一项。

完整 256 MiB 单文件独立重测通过，32 条 WRITE，正文窗口 26.032 秒，末条 WRITE 至原结果确认 0.740 秒，进程 VmHWM 613.3 MiB。直接读者复制每 GiB 仍为 1 GiB，接收溢出复制仍为零。全尺寸 2 GiB 单文件及其他三档未执行，当前未优化配置的 256 MiB 正文窗口已接近夹具原有 30 秒接收超时；没有修改超时来取得结果。

合并 Worker 候选 `d72dcd7f` 后，在集成源码 `5b3e82bf` 上重新编译并通过传输方向回归、64 MiB 混合采样及实际 Worker 两原组和预算检查点回归。集成二进制 SHA-256 `d4b31b580536243e6dd0f1016e65736f7706f926fb3702ed08033a51d4037444`。混合档 20 条 WRITE、正文窗口 8.294 秒，原始记录见同一 JSON 的 `integrated_validation`。上述十一轮主体样本仍归属原独立采样源码，未替换成集成结果。
