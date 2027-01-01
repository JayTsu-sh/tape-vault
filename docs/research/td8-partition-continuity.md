# TD8 同代 IP 追平后的 DP 连续性

**仅凭下列公开 SCSI 接口，不能省去 IP → DP 复核。** 需要证明从最后一次确认 DP Full 和真实 EOD 起，经过 IP 覆盖、同步及两分区 MAM 更新，原 DP 记录、文件标记和末端始终未变。即使末端位置相同，也须排除等长覆盖。按[现行介质协议](../design/media-and-index.md#fdb-权威索引及负载感知下刷)保留 IP 后的 DP 实读与实际 EOD 核验。

范围为 [IBM LTO SCSI Reference GA32-0928-09](https://www.ibm.com/support/pages/node/6490249)（2026-05-11）。[§5.2.5.1 表 42](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=119) 列出 SSC-4、SPC-4，未指定修订版，[产品表](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=121)将 TD8 列为第八代。以下按 IBM 实现和 SNIA 格式解释，未验证实机、固件或未公开扩展。

## 为什么两分区 VCI 都匹配当前 VCR 仍有缺口

1. **旧基准跨不过 IP 覆盖。** MAM `0009h` 的 VCR 全卷共享。每次装载首次写逻辑对象、成功读取属性值（首属性指定 `0009h`）后的首次写逻辑对象、任一分区覆盖及格式化均触发变化。值不重复，但还可能因其他内容变化而改变，不能按差值推算写入次数或分区。全零为空白或未知，全一表示耗尽。见 [IBM §6.5.2.2.6](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=386) 和 [LTFS 2.5.1 §10.1](https://www.snia.org/sites/default/files/technical-work/ltfs/release/SNIA-LTFS-Format-2-5-1-Standard.pdf#page=57)。
2. **新基准只覆盖后续时段。** [LTFS §10.3](https://www.snia.org/sites/default/files/technical-work/ltfs/release/SNIA-LTFS-Format-2-5-1-Standard.pdf#page=59) 建议同步落带后立即读有效 VCR，给所有已完整分区更新 VCI。[IBM §4.22 注 7](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=102) 要求应用保证完成写入到更新 MAM 之间无其他应用改变逻辑对象。相符的 VCR 可以验证该分区的一致性集自写入 VCI 以来未变。若此前 DP 已改变，应用仍可能把旧 DP 位置和代次配上新 VCR 写入分区属性 [`080Ch`](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=393)。回读相符不能倒推该前提成立。[WRITE ATTRIBUTE §5.2.43](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=208) 的 WTC=1 保证 GOOD 前属性已同步到 MAM，WTC=0 允许缓存，均不核对 DP 实物。

## 其他候选及失效条件

| 观察或控制 | TD8 公开语义及边界 |
| --- | --- |
| [SSC LOG SENSE 17h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=287) | [§6.4.14 表 278–279](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=337) 的子页 00h 对应最近装载，01h、02h 对应先前装载。硬复位清零，须检查参数 `0000h` 的值为 `01h` 及所需参数是否存在。`0002h` 为卷累计写入数据集数，`000Eh/0010h` 为上次装载及寿命累计压缩后写入量，按十进制 MB 向上取整，无法归属 DP。 |
| [17h 分区参数](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=341) | `0200h/0201h` 是加密边界，`0202h–0204h` 分别为原生总容量、至 EOD 已用量及至预警点剩余量的 MB 估值，容量全 FF 为未知，达到预警后剩余量为零。`0100h` 明列不支持，`0205h–EFFFh`（含 `0300h`）保留。[37h 表 304](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=372) 的分区已用数据集数和距离也无法区分占用相同的改写。 |
| 历史写入末端 | [READ POSITION §5.2.22.2](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=159) 报当前分区和缓冲状态，短格式 LAST 在写后指下一待落带对象，缓冲为空时等于 FIRST。[38h:0100h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=374) 取最近成功读取的数据集，可能来自预读，写入不更新。[表 315](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=386) 明列不支持 MAM 介质及分区使用历史 `0340h/0341h`。 |
| 分区末端 | [LTO-7 起](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=510)的 [READ END OF WRAP POSITION](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=152) 可报含 EOD 的 wrap 上的 EOD 位置，装载时有效，任何写入即过时。[MAM 0C00h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=393) 自 `LTO8_R5AF` 起报告分区 EOD 未知、有效、未完成最终刷新或永久写错（0–3），有效也没有位置或代次。[READ BUFFER 21h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=466) 取 EOD 数据集内的介质内存副本，限调试恢复且需先定位目标 EOD。 |
| 写保护 | [17h:0080h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=341) 报卷持久写保护状态，FF 表示未知。[MP 10h](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=413) 的 SWP、ASOCWP、PERSWP、PRMWP 固定为零。[仅追加模式](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=55) 仍允许在 EOD 追加及指定位置放行覆盖，不能冻结 DP。[WORM 卷不支持分区](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=418)。 |
| 预留 | [§5.2.12–13](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=133) 的 PR 范围是整个逻辑单元，PRGENERATION 关联预留命令。[OIR](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=414) 开启时按 I_T nexus 限制访问。[表 31 注 d](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-09.pdf#page=110) 中，已有 PR 时部分传统 RESERVE/RELEASE 可返回 GOOD 且不改变 PR。持有者不变仍无法排除[同一发起方的其他进程](../adr/0005-drive-level-ha.md)写入 DP。 |

若要复用原 DP 证明，仍需独立覆盖整个窗口的分区变更证据，或证明所有可能改变介质和带位的通道均受控、逐命令结果确定。复位、失权、命令未决或证据缺失时，按[原计划恢复](../adr/0009-managed-put-deferred-ltfs-index.md)，不能据新 VCI 直接结清。

## TD8 本机独占对照（#358）

2026-12-31 UTC，真实 TD8 空驱，三节点测试服务保持运行。在未持有设备 PR 的备用节点上，根据 sysfs 的 H:C:T:L、型号和序列号确认同一台设备的 sg、bsg 和 st 入口。独占打开 sg 后第二次非阻塞打开该 sg 返回 EBUSY。在同一独占区间，经 bsg 发出唯一一条只读 INQUIRY，CDB 为 `12 01 80 00 fc 00`，返回 GOOD，响应的设备类型、页号、长度和序列号均与目标匹配。未通过 st 发令，未试验带位变化或写入。

| 观察项 | 实测 |
| --- | ---: |
| 本机内核计数窗口 | 12.004 秒 |
| 请求增量 / 完成增量 | 73 / 73 |
| 服务探测 / 独立查询 | 72 / 1 |
| 独占打开后至关闭前 | 1.586 毫秒 |
| 其中 bsg 查询 | 0.583 毫秒 |

[回放工具](../reference/tape-unload-audit.md#受控的-sg-独占对照)按发起线程和完成事件把该查询计为预期外的命令。采样前后库存一致，三节点各自读到的 PR FULL STATUS 字节相同。更早的首次查询中，两个备用节点均收到 UNIT ATTENTION，只有一个明确报告注册被抢占。重新核实持有者、注册代次和库存后才采样，无法据此推断之前的事件发生时刻或证明整段 PR 连续。

本次反例只排除了“独占 sg 能拦下同设备的所有命令”。INQUIRY 可达不证明备用节点可绕过设备 PR 写入，也不证明持有者上的其他入口一定能改变 DP。Linux 上游的 [sg 打开路径](https://github.com/torvalds/linux/blob/v5.14/drivers/scsi/sg.c#L262-L327)与 [bsg 打开路径](https://github.com/torvalds/linux/blob/v5.14/block/bsg.c#L294-L311)可供对照，现场内核为发行版 5.14。维持真实 SG 的双分区实读要求。
