# 原生 FDB 磁带分配

`assign` 对未分配数据带执行 LTFS 格式化，再原子登记 library -> pool -> tape。依照提供的 EE 1.4.0 命令文档 section1，有文件的磁带须显式强制格式化，I/E 中的磁带先回 home，保留数据则使用 import。

```sh
ltfsctl -e HOST:7431 --library SERIAL --pool POOL tape assign BARCODE --yes --request /secure/assign.json
# 有文件或原格式不可读且确实要清除：再加 --force-format
ltfsctl -e HOST:7431 --library SERIAL task show --request /secure/assign.json
```

新建分配任务须指定 `--yes`，`--pool` 接受名称或 UUID。建议用 `--request` 显式指定请求文件；省略时客户端自动保存并输出位置。首次提交前保存原任务 UUID、新卷 UUID、namespace 与 pool UUID；恢复使用 `tape assign --request /secure/assign.json`，不重新指定条码、池或格式化选项，不重新解析归属或生成卷身份。请求文件是客户端恢复凭证，任务状态由 FDB 保存。HTTP `POST /libraries/SERIAL/admin/pools/POOL_UUID/tapes/BARCODE/assign` 要求 namespace header 与原 media-assign envelope（其中 `confirm_format=true`），返回202仅代表已受理；task show/cancel 沿用管理任务协议。

执行计划固定完整地址 map、原源/home、目标驱动器序列号和池策略修订号；原机械线程与搬带、rescan、文件读挂载共享库级互锁。每条 MOVE、FORMAT 后续写入及探测命令前，再确认 FDB 原任务/owner/池策略、PR和本地许可。格式化超时不缩短。空白介质须检查全部已定义分区；分区0空白不代表其他分区可覆盖。分区数依据 IBM GA32-0928-08 Table348，ready后读 MODE SENSE11h byte3+1。

阶段为 prepared、moving、threading、inspecting、formatting、confirmed。FORMAT 可能已执行或仍执行时保留原请求、新卷 UUID、阶段、错误和互锁；恢复只读取并验证原卷，不再次调用格式化。完整初代空卷须重读两分区 VOL1/LTFS 标签及其闭合文件标记，核对原 UUID、格式参数和标签公共字段，再经恢复协议及原驱动器库存确认后登记成功。新epoch自身不证明旧硬件命令已经被中止。阶段已持久但进程在发命令前退出，与命令仍在执行可能不可区分；若 LOAD 一直未完成或格式化只完成分区未写完标签，任务会保留为 running+诊断，需核对实际设备与原任务，不能靠清锁/新ID解决。当前尚无自动修复部分初始化的入口。

成功事务同时登记磁带归属、卷放置及反向索引，发布实际捕获并验证的空卷索引基线，保存不可变任务终态、产生通知并释放原队列/库互锁。新的卷 UUID 在格式化前跨库互斥保留，成功后保留该身份，避免复用历史卷身份。当前分配成功返回 `index_imported=true`，卷已具备 ready/scan/source 基线，可直接进入 FDB S3/FUSE 读写链路，无需再执行 import；基线来自真实空卷，不凭成功的 FORMAT 应答伪造。queued 可取消，running 拒绝取消；非强制检查拒绝后可能已装入驱动器，结果明确标记 loaded_not_formatted。

非强制检查中，已完成读取后确认的标签/XML/恢复限制会结束为 failed.loaded_not_formatted；保留原错误，释放本操作的库互锁和未使用新卷 UUID。FDB、许可、PR 或传输结果未知则保留 running/原检查点；传输错误即使被索引恢复的回退路径捕获，也不会被误当作“确认坏卷”，同次探测停止后续命令。

非强制检查不再构造完整写入挂载及其目录树副本。当前 Full 构造发现首个文件或非根目录即可拒绝；这不宣称整份索引有效。空卷须完整核对当前 DP 构造边界和身份、同代 DP/IP、未锁定及两分区标签；空 delta 需先在私有临时 SQLite 中重放为最终对象集合，再判断为空。临时 SQLite 是可丢弃证明数据，不保存权威任务状态。

此操作限制每构造16MiB、增量前驱最多8份，XML解析已有512层深度限制；单事件/属性也受构造字节上限约束。临时盘沿用本库 spool 和原有物理预留限额。内存/深度/链预算、本地容量、磁盘IO不足会保留 running、原请求与库互锁，不作为坏介质清理；原传输或失权证明仍优先。当前 Full 已发现内容时可提前拒绝，无需读完巨型历史索引。真实大索引修复已在原4GiB限制内验证，未提高上限。

## 历史验收

分配后直接读写与早期未导入索引的测试属于不同版本。[B 库分配与回收记录](research/assign-reclaim-20261106.md)保留原测试条件、提交、故障与库存快照。现行回收流程见[原生回收](native-reclaim.md)。
