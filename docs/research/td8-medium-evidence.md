# IBM TD8 同代 IP 追平后的 DP 证据（#323）

基线 `1905a9b5`。核对文档、源码、历史实机命令日志及模拟测试，本轮未接触设备。下文 IBM 页码为 [IBM LTO SCSI Reference GA32-0928-06，第 88 页的 TD8 型号表][td8] 所在版本的印刷页码。T10 工作组提案仅用于核对语义背景，设备行为以 IBM 实现说明为依据。

**真实 SG 继续在 MAM 更新后回到 DP 核验。** DP 屏障后实读的 Full、文件标记和 EOD 证明当时的状态。要一直沿用到 IP 末端发出 UNLOAD，必须排除所有未授权修改及带位干扰，包括同一 I_T nexus 的另一句柄。以下公开接口未提供足以满足[传输层逐次变更合同](../../src/scsi/transport.rs#L219)的证据。现有 [ScsiDevice](../../src/scsi/transport.rs#L530) 提供本句柄代次，保留全局令牌缺省值 `None` 和单次证明缺省值 `false`。

## 各项证据的边界

- **VCR 与 VCI。** [IBM §6.5.2.2.6，第 353–354 页][vcr]规定各分区共用一个不重复的 VCR。每次装载首写、成功的 READ ATTRIBUTE（服务动作 00h，首属性 0009h）后首次写逻辑对象、任意分区覆盖逻辑对象及格式化都须改变它。内容变化时也可有其他变化，无每条命令递增 1 的保证。写入完成且同步后读取，零和全 1 排除。不能将从更早属性开始的列表读取视为触发了上述首写条件。[IBM §4.21，第 69–70 页][vci]中的分区 VCI 由应用写入。两份 VCI 与同步后 VCR 相符可校验所存引用，无法反推更新引用前每次写入所涉及的分区。对 WFM0 或单独写 MAM 也不能假定固定的 VCR 增量。
- **WFM。** [IBM §5.2.46，第 184 页][wfm]明确 `IMMED=0`、计数为零用于将缓存数据及文件标记同步到介质。缓存空时也可成功。非零计数在当前带位写标记，该 CDB 无分区选择字段。零计数不改变逻辑位置的语义另见 [T10 SSC-3 提案 05-334r0，第 2 页](https://www.t10.org/ftp/t10/document.05/05-334r0.pdf#page=2)。屏障成功不能证明缓存内容的来源或执行期间没有其他写者。
- **LOG SENSE。** [IBM §6.4.14，表 273–274，第 301–306 页][stats]中，17h 页的 0002h 为全卷累计数据集数，000Eh 为装载期间按 MB 向上取整的压缩后写量，0200h–0201h 是分区加密边界，0202h–0204h 是分区近似容量。硬复位会清零该页，应先核对 0000h 有效位。[37h 表 299，第 337 页][lp37]的分区数据集占用和距离也属静态容量。[38h，第 339 页][lp38]的 0000h 计主机写块，不记录每条命令的分区、文件标记或 MAM 修改。即使这些统计符合预期，也缺少分区内容变更历史。
- **PR 与冲突记录。** 预留按发起端口与目标端口组成的 I_T nexus 判定，见 [T10 SPC-3 提案 04-060r0，第 1–2 页](https://www.t10.org/ftp/t10/document.04/04-060r0.pdf) 和 [IBM 第 77 页][pr]。[PRGENERATION，第 99–100 页][prgen]跟踪预留操作，无法计数普通写入。两个进程若共用持有者的 nexus，设备无法靠 PR 区分它们。[IBM §4.23，第 72–73 页][pcl]的可选潜在冲突列表关注不同 nexus 之间的冲突，存在排除项。[11h 页 OVERWRITE 位，第 275 页][overwrite]在非追加模式覆盖时置位，合法 IP 覆盖已足以置位，不能区分第二次覆盖或其分区。
- **UA 与追加模式。** [IBM §4.19.4，第 66 页][ua]列出复位、装带、其他发起端更改模式及固件升级等通知，每个发起端对同类只保留一份。没有逐写通知或逐文件描述符送达保证。无 UA 不能排除其他写入。[追加模式及 ALLOW OVERWRITE，第 27 页][append]可限制非追加点覆盖，但仍允许追加，且有显式允许覆盖的命令，无法冻结 DP 的 EOD。

例如，合法 IP 覆盖与“另一个共用同一 nexus 的句柄先覆盖 DP 尾部、按相同记录数重建尾部，随后正常完成 IP 覆盖”都要求 VCR 变化。规范未给出从变化量还原事件数的规则。两者可有相同的 DP EOD、近似容量、最终 IP 位置和 PR 持有者。即使额外数据块碰巧可被统计发现，另一个句柄也能只移动带位，无需改变 VCR。最后一次 READ POSITION 与 UNLOAD 之间仍需排他保护。参见[现行介质与索引合同](../design/media-and-index.md)。

## 只读复核期间能用 VCR 发现什么

[IBM GA32-0928-08 §6.5.2.2.6](https://www.ibm.com/support/pages/system/files/inline-files/LTO%20SCSI%20Reference%20GA32-0928-08%20%28EXTERNAL%29.pdf#page=384) 延续了上面的规则。区分两个时间段很重要。计划内的 IP 覆盖本来就会改变 VCR，不能借此证明 DP 未变。IP 屏障和首次实读完成后，余下流程只修复 VCI 属性并读回索引，不允许再改写逻辑对象。此时可以比较前后两次直接查询的有效 VCR，变化、缺失或读取失败均须停止。

#330、#331 的两份 TD8 历史追踪里，末次 VCR 命令完成到强制 IP 结清日志分别相隔 89.448 和 89.554 秒。这是两次观测的时间间隔，包含 IP、DP 回读和结清开销，不能作为可节省的时间。模拟 SG 用例 `paged_home_return_sg_rejects_late_ip_overwrite` 在最终 IP 回读后、回到 DP 之前，由同一发起端另一个句柄定位、写入 IP 并同步写文件标记。原有 PR、句柄代次和 DP 核验都没有阻止卸载。

对有有效基准的新同代 SG 追平，保持两分区实读和 PR 检查，把原有末次 VCR 查询放在两分区末端核验完成后、物理回执生成前。该调整不会增加 MAM 查询或定位。若 VCR 在修复 VCI 期间就变化，最迟会在回读后才发现，故障路径可能多等一次回程。末次读取后的 FDB 结清及卸载窗口仍靠原有执行权和任务规则保护。VCR 不能替代持续的物理排他，也不能检测只改变带位的命令。

## 可行路径与待证范围

1. 当前沿用双分区实读与末端核验，按原计划和 FDB 边界判断当前状态。实读能恢复所核验构造的证据，无法追溯整卷从未被改写。失权、结果未知或介质冲突时按原尝试停止，保留占用，不凭新读数直接卸带。见 [ADR 0009](../adr/0009-managed-put-deferred-ltfs-index.md)。
2. 若要省去返回 DP 的走带，可另行论证强制独占执行。须在基线前排空在途命令，覆盖其他发起端、共用同一 nexus 的 sg、st、bsg、多路径、已打开或复制的句柄及机械手和人工介质变更，持续至 UNLOAD 提交。只放行原计划的精确命令，逐条核验实际分区、位置、返回、屏障、VCI 和 IP 回读。Linux [sg_open 的排他检查](https://github.com/torvalds/linux/blob/master/drivers/scsi/sg.c)使用 sg 设备自身打开状态，单独 O_EXCL 不足以覆盖全部入口。保留[逐设备执行权和接管规则](../adr/0005-drive-level-ha.md)。
3. 另一候选是厂商明确保证的分区修改代次加装载会话证据，另需逐条认证许可修改及带位排他。未在上述 IBM 资料中找到这一保证。实际固件有无扩展、复位及掉电时的可辨识性、共用同一 nexus 的句柄干扰和末次检查到发令之间的隔离仍待授权实测。模拟器结果和个别计数样本不能建立该保证。

[td8]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=118
[vcr]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=383
[vci]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=99
[wfm]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=214
[stats]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=331
[lp37]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=367
[lp38]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=369
[pr]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=107
[prgen]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=129
[pcl]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=102
[overwrite]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=305
[ua]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=96
[append]: https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=57
