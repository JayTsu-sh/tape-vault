# TD8 独立 SG 裸写及命令证据采集

由此前独立 Rust 裸写基线扩展。独立 Cargo workspace，仅使用 Linux SG ABI，无 FDB、LTFS 或 ltfsd 依赖。采用 512 KiB 固定记录、8 MiB 每条 WRITE、间接 SG I/O、非压缩随机正文。正文在打开设备前全部驻留内存。256 MiB 和 2 GiB 分别发送 32 和 256 条 WRITE。

## 离线验证

```sh
cargo test --manifest-path tools/scsi-write-probe-rs/Cargo.toml --locked
cargo build --manifest-path tools/scsi-write-probe-rs/Cargo.toml --locked --release
```

`scsi-write-probe-rs --plan 256` 和 `--plan 2048` 只输出命令几何，不访问设备。自动测试覆盖这类无设备入口、SG ABI、身份字段、原始完成证据、首次介质变化通知和 ioctl 失败后请求表无法核验的场景。

## 现场资格采集

须取得专用测试带及整库交还的授权，在确认其他主机访问、机械手和操作员隔离后使用。命令中的介质身份是 MAM 厂商序列号（0x0401），由外部库存验证对应到授权测试带。禁止在受管卷上使用。`--inspect` 也会取得临时独占访问 PR、定位至 P1 EOD 并释放自己的 PR，须在已交还的设备上使用。

```text
scsi-write-probe-rs /dev/sgN DRIVE_SERIAL MAM_SERIAL 1 --inspect
scsi-write-probe-rs /dev/sgN DRIVE_SERIAL MAM_SERIAL 1 EXPECTED_EOD 8 --qualify-scratch 256 new-trace.jsonl
scsi-write-probe-rs /dev/sgN DRIVE_SERIAL MAM_SERIAL 1 EXPECTED_EOD 8 --qualify-scratch 2048 new-trace.jsonl
```

每次调用最多追加一个指定大小的文件和一个同步文件标记。写前核验型号、序列号、P1 EOD、原块模式和独占访问 PR，设置并回读固定块模式。连续正文后发非立即的零计数 WFM、核验实际块位、发非立即的一个文件标记、重新定位 EOD。随后定位原文件起始位置，固定块 READ 全量逐字节核对原始正文，再回到 EOD，核验介质、VCR、PR 及代次，恢复原块模式并释放本次 PR。不格式化、不擦除、不主动抢占其他注册。首次 READ KEYS 在取得预留前收到当前介质变化 Unit Attention（06/28/00）、无数据传输且传输状态可确认时，仅允许重查一次注册键，并保留原响应。所有后续命令失败均须保留原预留并人工核实物理结果，禁止盲目重发命令。

证据文件必须尚不存在，权限为 0600。JSONL 中 `qualification_start` 保存设备、介质、H:C:T:L、预期 EOD 和几何。每个 `sg_completion` 保存原 CDB、方向、请求长度、相对于本次进程的单调时钟起止纳秒数、系统调用错误或原始完成头（包括有符号残差、status、host/driver、Sense 及 info）和非正文读取响应。系统调用失败时先记录 errno 和原命令，完成头与数据响应置空，再核验在途请求，以便请求表读取失败时仍保留原命令结果未知的证据。`body_completed` 保存首条 WRITE 到末条 WRITE 的窗口及 WRITE 命令时间总和。`readback_completed` 和 `qualification_completed` 仅在对应验证完成后出现。原始证据包含测试设备及 PR 信息，应存放在现场授权范围内。程序正常运行结束后同步证据文件。

证据采集每条命令后做一次本机 JSONL 写入，其耗时计入 WRITE 间隙和总窗口，不计入 ioctl 命令本身。正式基线应使用无采集的同条件测试或单独量化此开销。资格模式中的 WFM0、确认卷尾、MAM、PR 和回读在 WRITE 窗口以外。该模式验证隔离环境的实际命令响应及持久化后读回，不依赖模拟器全局介质令牌，也不能单凭一次成功证明跨节点介质连续性、故障接管能力或允许真实 SG 多组连续提交。
