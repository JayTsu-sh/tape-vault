# 文件客户端与 FUSE 挂载

命令语法、选项、异步任务与常用流程见[命令行参考手册](cli-reference.md)。

当前受管 SDK/HTTP 合同见 [FoundationDB](foundationdb.md)、[ADR 0006](adr/0006-managed-tape-read-layout-admission.md)；当前部署与接续以 [最新交接](../.scratch/ltfs-ha/handoff-to-codex.md) 为准。以下接口与工作流以现行规范为准；历史实验不覆盖现行 FDB 协议。

`ltfsctl`、Rust 文件 SDK 和 FDB 模式的 `tape-fuse` 通过 ltfsd 的 FDB HTTP 接口访问带库。节点地址可重复指定。Rust 使用 `tape_rs::client::fdb::FdbClient::new(endpoints)?`，请求显式选择真实带库序列号和池 UUID。FUSE 在挂载时固定 namespace 和池。HTTP 和 S3 的统一入口可使用 [ltfsd 内置 HTTP VIP](http-vip.md)。

命令行查询和校验下载使用 `ltfsctl stat/list/get`。上传使用 `ltfsctl fdb prepare/upload/status`，保留原请求目录以便重试和核对回执。节点修改及改名也使用持久原请求。完整用法见 [FDB 文件与对象操作](cli-reference.md#fdb-文件与对象操作)。

写入候选及自动装载遵循 FDB 池策略、介质/驱动兼容性、容量与文件数预算、原卷绑定和恢复屏障。现行执行边界见 [FoundationDB 上传](foundationdb.md#上传)，调度优化目标见 [介质与索引](design/media-and-index.md)。尚未绑定的请求可按协议规划目标；已绑定或结果未知的操作先恢复原尝试，不自动换带重发。不要将历史条码排序、LRU 或整库 owner 当作当前调度合同。

HTTP 接入使用 axum / Hyper。文件上传按块接收；下载遵循原版本与物理来源校验。S3 已批准的分块流式校验和整对象校验回退见 [ADR 0006](adr/0006-managed-tape-read-layout-admission.md)。请求断开或等待超时后，使用原请求身份查询持久状态。上传和转发限制见 [FoundationDB](foundationdb.md#上传) 与 [S3 接口](s3.md)。

设备接管时，驱动器内仍有盒带不代表介质已经上带。新 owner 在设备隔离完成后显式执行 LOAD 并等待就绪，再识别和恢复卷；这覆盖计划停机已执行 UNLOAD、但没有把盒带移回槽位的情况。磁带恢复时间还包含机械定位和索引链检查，HTTP 就绪不等于池里已有可写磁带。

普通接管时，两分区的新鲜 VCI 与实际完整末索引一致、DP 为最新视图时，允许 IP 仍为旧检查点。Full 自包含；增量必须完整读取、核验并重放到其 Full 基线，才能省去基线之前的历史 Full 链审计，IP 维护债务保留。仍读取并核验两分区索引、卷身份、EOD、尾部和追加位置；增量链不完整会拒绝开放，过期或不符的 VCI、异常尾部及显式历史审计沿用原路径。依据为 [LTFS 2.5.1 §9.2、§10.3](https://www.snia.org/sites/default/files/technical-work/ltfs/release/SNIA-LTFS-Format-2-5-1-Standard.pdf)，不改变卷提交屏障或设备隔离。


历史 IBM EE 对照及当时验收边界见 [EE GAP 现场审计（2026-10-21）](ee-gap-physical-audit-20261021.md)，不代表当前差距。

## 集群 HTTP 管理接口

当前集群管理以 FDB 为权威，资源归属见 [逻辑库](reference/logical-libraries.md)；机械手和每台驱动器分别取得执行权，库级状态不得代替逐设备许可。完整命令、HTTP 层级及介质安全边界见 [管理模型](management-model.md)，FDB 配置、持久请求与数据接口见 [FoundationDB](foundationdb.md)。不再提供节点分组、G0 或旧的非池作用域管理写入入口。

```sh
ltfsctl -e HOST:7401 library list --json
ltfsctl -e HOST:7401 library show -l SERIAL --json
ltfsctl -e HOST:7401 library rescan -l SERIAL --request rescan.json
ltfsctl -e HOST:7401 pool create archive -l SERIAL --request pool.json
ltfsctl -e HOST:7401 pool list -l SERIAL --json
ltfsctl -e HOST:7401 pool show archive -l SERIAL
ltfsctl -e HOST:7401 tape list -l SERIAL -p archive --json
ltfsctl -e HOST:7401 tape import BARCODE -l SERIAL -p archive --request import.json
ltfsctl -e HOST:7401 task show NAMESPACE:LIBRARY:EPOCH:OPERATION -l SERIAL
```

`library rescan` 和介质命令异步返回持久任务号；列表/详情读取缓存观测，不逐卷读取索引。所有设备任务先保存规范原请求，再提交到相应 Library/Pool/Tape 的 HTTP 路径；不能用空正文或临时 `{location:...}` 代替完整请求。重试保留原 namespace、epoch、operation 和操作参数。任务状态、进度及终态在 FDB，SQLite 只承担本地缓存；owner 切换接续原任务。

`tape assign` 可能初始化介质，必须 `--yes`，覆盖有文件的带还须 `--force-format`。`tape import` 保留介质内容、恢复 FDB 文件索引。`tape move -L homeslot|ieslot` 核验库存和持久 home 证明；已分配介质到 I/E 前须离线。`tape unassign` 要求无引用和在途依赖，不擦除介质。`tape validate` 核验标签/完整索引链，报告 `payload_verified=false`；不提供 `--full-read`，不隐式修复或导入。

查询的设备路径属于 `host_device_node`，不作为其他节点的设备路径。缺失或不可信的容量、可回收比例返回 null，不使用型号或文件字节数推算。历史物理容量验证见 [现场报告](../.scratch/ltfs-ha/reports/admin-capacity-physical-20261020.html)；该报告不代替当前 FDB 管理模型的现场验收。

## 文件客户端使用

```bash
cargo build -p tape-fuse
mkdir -p /tmp/tape-mount /tmp/tape-cache /var/lib/tape-client
tape-fuse -e NODE1:7401 -e NODE2:7401 -e NODE3:7401 \
  --library SERIAL --pool POOL_UUID --fdb-namespace NAMESPACE_UUID \
  --fdb-journal-dir /var/lib/tape-client/fdb-journals \
  --cache-dir /tmp/tape-cache /tmp/tape-mount
```

当前FDB集群使用上述显式namespace与池UUID；替换示例中的节点地址和标识。省略`--fdb-journal-dir`时为内核只读；日志根由程序创建为0700，父目录须存在。完整文件CLI及原操作恢复见[FoundationDB手册](foundationdb.md#fdb-挂载)。

挂载进程在前台运行，需要 Linux FUSE 与挂载权限。另一个终端执行 `fusermount3 -u /tmp/tape-mount` 卸载。默认只向挂载用户开放，属主权限由内核检查。

## 完成语义

- `ltfsctl fdb upload` 通过原回执确认物理提交和 FDB 发布。删除也等待相应提交，介质空间由独立回收任务处理。
- FDB 挂载的 `flush`、`close` 和 `fsync` 等待 S4 和原回执。结果未确认时保留原请求日志并报告错误。
- 删除响应丢失会返回结果未定，不自动按路径重发，避免删除随后创建的新版本。
- 写入支持 `O_RDWR`、非截断打开、任意偏移覆盖、`O_APPEND` 和任意长度截断；多个写句柄共享内容及上传状态。非截断写首次需要完整下载旧内容。`O_EXCL` 提供只创建保护。
- 服务端读取只选择已提交文件；只有服务端在途版本且没有本地文件时返回 `EBUSY`。首次读打开下载整个已提交文件，因此可能等待磁带读取。 受管正文的布局与摘要准入以 [ADR 0006](adr/0006-managed-tape-read-layout-admission.md) 为准；缺少满足当前合同的可信布局或摘要时不得用仅长度校验的历史路径冒充合法读取。错误或部分正文不发布为完整缓存。同一 inode 的本地句柄共享内容，本挂载写入在 fsync/close 前可读；覆盖和截断对旧句柄及映射可见。删除后已有句柄继续引用旧文件，同名重建使用新 inode。
- `mkdir`/`rmdir` 等待 LTFS 索引提交；空目录跨挂载和节点接管保留。`mkdir` 要求父目录存在，`rmdir` 拒绝非空目录及在途子路径。目录流在打开时取快照。
- `rename` 使用带版本条件的持久双路径请求。源和目标涉及多个卷时，所有参与卷完成各自的提交屏障后才发布改名。支持同类型目标替换及 `RENAME_NOREPLACE`，目录替换要求目标为空。详见 [FDB rename](foundationdb.md#fuse-rename-持久改名)。

`user.tape.state=local` 表示本地内容尚未上传，不能据此认为已归档。其他 user.tape 属性描述服务端已提交版本。

缓存使用每次挂载独占、权限为 0700 的子目录，正常退出清理本次目录，保留缓存根目录中的其他内容。缓存空间需要容纳打开的文件（同一 inode 的句柄共享一个文件）；异常终止后的旧子目录不会自动删除。

## 当前限制与验证范围

当前提供 `user.tape.state`、`user.tape.generation`、`user.tape.version`（FDB namespace、inode 和逻辑版本）、`user.tape.barcode`、`user.tape.sha256`，并透传已提交文件的索引修改时间与文件 xattr。索引 xattr 名称放在 `user.` 命名空间，已有该前缀则不重复添加；内置 `user.tape.*` 属性优先。文本按 UTF-8 返回，Base64 值解码为字节，损坏编码返回 EIO。原生目录的修改时间已透传；合成根目录、旧缓存推导的目录及缺失或非法时间回退为 Unix epoch。HTTP 下载已去掉 256 MiB 上限：设备线程分块写入服务端暂存目录下的匿名临时文件，完成后由 HTTP 异步任务流式发送。临时文件在最后一个句柄关闭时自动回收；服务端需要容纳并发下载的临时磁盘空间。S3 单范围读取按已发布 FDB 布局及必要物理证据执行，验证规则见 [S3 接口](s3.md) 与 [ADR 0006](adr/0006-managed-tape-read-layout-admission.md)。采用内核页缓存和默认 write-through，不启用异步 writeback-cache，也不再依赖 `FUSE_DIRECT_IO_ALLOW_MMAP`。每次 open 不设置 KEEP_CACHE，避免无条件复用旧页；支持读写混合打开；共享可写映射不属于当前承诺或 LE 官方只读 mmap 支持范围。

纯软件测试覆盖删除提交、接管、墓碑回收、删除响应丢失不重放，257 MiB 文件上传/下载逐字节校验、提交等待超时后的查询、提前文件标记拒绝短读，以及适配器的关闭/同步、随机写、多写句柄、追加、截断、目录和错误映射。可显式运行使用内存后端的内核挂载测试，不接触磁带：

```bash
cargo test -p tape-fuse -- --ignored
```

2026-10-20 已在物理节点显式运行四项默认忽略用例：内核 VIP 地址生命周期、VIP 进程暂停/恢复/退出/强杀、增量 XML 导出及官方 XSD 校验、百万文件索引解析，均通过。VIP 使用隔离网络中的真实内核、HTTP 和 ARP，控制日志提交按用例模拟；本轮不访问磁带。结果、资源测量、清理核验及复用步骤见[验收摘要](../.scratch/ltfs-ha/reports/ignored-four-physical-20261020-summary.html)。默认测试的环境门控保持不变。

2026-11-04 已在209的真实内核FUSE和A库AA0017L8上验证显式FDB模式的创建、读写、fsync、随机写/追加/截断、多句柄、目录与文件改名、二进制xattr、链接、删除/同名重建及全新缓存重挂；独立S3读回的长度和摘要一致。首轮发现并修复了删除历史head导致后续rename误判的问题，原任务接续与剩余检查通过。见[FUSE物理验收报告](../.scratch/ltfs-ha/reports/fuse-fdb-physical-20261104.md)。写入中故障迁移和断电未在本轮测试。此前Holo范围作为[历史记录](../.scratch/ltfs-ha/holo-file-client-20260924.md)保留。


## 元数据与文件身份

传输与缓存保留文件索引属性。FDB 的 `FileStat.version` 用 namespace、inode 和逻辑版本标识文件，显示为 `fdb:NAMESPACE/INODE@VERSION`。原生单机后端使用卷 UUID、fileuid 和索引代数，显示为 `ltfs:VOLUME/UID@GENERATION`。跨身份域的版本不可比较。查询的 `round` 和 `generation` 只在来源提供真实执行轮次和索引代数时填写。

FDB 文件缓存即使 SHA-256 相同，也核对 namespace、inode 和逻辑版本。已有读句柄及映射保留原内容、版本、哈希和扩展属性。同一 FDB inode 的版本变化时，新 open 返回 ESTALE，最后一个旧引用关闭后可重新下载；同名重建为不同 FDB inode 时分配独立的本地 inode，新文件可在旧句柄仍打开时读取。文件重建为目录或链接也按各自身份报告类型。首次下载期间身份变化返回 EAGAIN，并丢弃私有临时缓存。

`Backend::list_dir` 返回 `DirectoryListing`，携带本次捕获的目录版本和子项；`DirItem.version` 携带后端提供的子项版本。FDB 列举保留真实父子身份，目录项与 lookup 使用相同的本地 inode；原目录被同名重建后，旧 inode 的列举与子项查询返回 ESTALE；子项查询前后均核对 FDB 父目录身份，同一父 inode 仅版本变化仍可查询。原生 LTFS 当前列举没有提供这些版本，明确保留 None。所有调用方直接使用当前接口。

FDB 已提供[显式挂载入口](foundationdb.md#fdb-挂载)，固定 namespace 与池，保留原属性并按登记算法核验下载。默认内核只读；指定专用 `--fdb-journal-dir` 后持久保存原操作并支持普通文件创建、覆盖和原操作恢复。FDB 的 flush 同步确认原 S4 与完整回执，未知结果冻结原正文，根 `user.ltfs.sync` 继续原上传；不追加原生后端的完整检查点。FDB 已支持目录、链接、删除、属性和 xattr 修改。Rust SDK、[rename CLI](foundationdb.md#rename-cli) 和 FUSE 均使用双路径改名及持久原日志。FUSE 改名前提交源文件及子树的脏数据，成功后保留源 inode 并更新打开 writer 的完整版本条件；结果未定时冻结路径操作和写入，根 `user.ltfs.sync` 继续同一原请求。

## 历史验证证据

早期 SQLite 业务服务、LE/Holo 互操作、旧 `/files`/`/directories` 路由及跨库复制实验不再作为现役接口说明。历史实验及其证据链接保留在 [重构前版本](https://github.com/JayTsu-sh/tape-vault/blob/8e7c0a62a809afea44c10d3e3ca28ed5cef6016e/docs/file-client.md)；现行协议见 [FoundationDB](foundationdb.md)、[S3](s3.md) 与 [逐驱动器 HA](adr/0005-drive-level-ha.md)。
