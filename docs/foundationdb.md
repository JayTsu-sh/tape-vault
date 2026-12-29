# FoundationDB 首版

部署与接口见[运行模式](#运行模式)、[在线纳管物理带库](#在线纳管物理带库)、[上传](#上传)、[查询与下载](#查询与下载)、[FDB 挂载](#fdb-挂载)和 [S3 对象接口](#s3-对象接口)。排查持久任务、物理尝试与发布回执时，按操作查阅[节点修改](fdb-node-mutations.md)或[多卷改名](fdb-rename.md)。

本项目按首个版本实现 FDB。数据库、协议、客户端与服务端按当前模型成套使用；不维护原型数据、旧入口或旧格式的读取回退，不提供迁移适配。开发验证使用新建隔离 FDB 和重建的测试数据。真实磁带与正式运行数据的清理必须有明确目标，不能用开发数据库清理代替介质授权。

## 数据与权威

逻辑归属为 **Library → Pool → Tape**：一个带库包含多个池，每个池只属于一个带库，每盘数据带同时最多属于一个池。库中尚未分池的介质作为 `unassigned` 库存显示，清洗带单独标识；它们不是可直接写入的池成员。`tape import` 固定带库、池 UUID 和条码，发布成功时原子建立介质归属与文件索引。跨库池或重复分配请求必须拒绝。

FDB 是活动命名空间中的文件、池、物理副本和管理任务的权威。机械手和每台驱动器各有独立的 Raft 多数派许可、设备 PR 和 FDB 执行轮次，可以由不同节点承接。机械手负责库存和搬带，驱动器负责装载、读写和核验。提供内容前校验 Active 路由、冻结水位、原驱动器的轮次、Serving 许可及介质证据。任一授权或证据不确定都返回失败。

节点主记录采用必需的 `N` 标记与版本1编码。目录持有非零的属性版本，普通文件的版本仍由 `FileHead.version` 唯一决定；目录 stat 返回 `version`，SDK 拒绝缺失、零值或非整数。目录属性版本不代替目录项范围读取、非空检查及路径/卷互斥。旧无版本节点不读取、不补1，开发库按本版重建。节点变更计划还强制绑定父目录属性版本，缺失字段的原型计划直接拒绝。

属性使用内联值或按摘要寻址的不可变 `M` 对象。大对象分短事务预上传；目录发布事务先核对对象完成标记，再切换节点引用。完成标记的并发变化会使发布事务冲突，旧对象保留至命名空间回收，供已经取得引用的读取使用。

物理副本使用带 `R1` 标记的当前编码，来源明确区分 `FileRequest`、`Imported` 和 `NodeLink`。文件收据保留真实请求窗口代次；整卷原生介质接入使用 `Imported`，不填造上传代次。`NodeLink` 保存管理请求代次和 operation，绑定真实原生链接创建的独立来源，不能作为上传收据。属性修改保留原来源及数据读取构造。上述三种来源的回收标记使用 `X1`，保留原来源。延迟正文使用 `R2`，回收标记使用 `X2`，保留原版本、请求代次、操作 ID 和持久化证明指纹。两种标记均拒绝与其格式不符的来源。收据窗口约束 `FileRequest` 和 `DeferredBody`，其他来源的回收标记保守保留至 namespace 清理。当前历史副本回收仍仅适用于 Ready 命名空间，Active 与任务历史 GC 尚未提供入口。缺失标记、未知类型、旧无标记或旧回收编码一律拒绝，开发库按本版重建。

每个池有独立虚拟目录根。对外路径为池内规范绝对路径 `/dir/file`，对象键为 `dir/file`；库序列号和池 UUID 必须显式指定。内部目录可以用池 UUID 分区，但它不出现在 S3 键中，也不写成 LTFS 目录。不同池可以拥有同名路径。命名空间根目录里的原型文件不属于此模型。

导入依据可信 LTFS 索引、卷身份和目录核验建立副本，所有已注册池均生成池根，包括没有分配磁带的空池。激活前核验完整命名空间和副本来源；未通过核验的目录不可见。新增上传只使用已归属、扫描就绪并有可信来源的卷；不自动认领、格式化或擦除介质。

SQLite 仍用于本地 `raft.db`、LTFS 索引缓存与作业暂存，以及独占设备的单机工具。集群文件、池、物理副本及管理任务的业务记录由 FDB 保存。

## 运行模式

服务端和客户端均不要求安装 GPFS 或 IBM EE。导入直接读取 LTFS 索引并将目录、范围和原始介质来源发布到 FDB；不生成或召回 GPFS stub。`tape import -P` 指定池内逻辑目录，FUSE 挂载的是本项目提供的目录视图，不是 GPFS。具体边界见[运行时依赖约束](adr/0002-gpfs-independent-runtime.md)。

`tape-rs-server` 包固定启用 FoundationDB。仓库根目录的 `cargo build` 会构建服务端、运维工具和 `tape-fuse`。只构建 `ltfsd` 可运行 `cargo build --release -p tape-rs-server`，构建和运行都需要匹配的 FDB C 客户端库。

在没有 FDB C 客户端库的机器上，运行 `cargo build --release -p tape-rs --bin ltfsctl` 构建 HTTP 客户端，或用 `cargo build --release -p tape-rs --lib` 构建 Rust SDK。下游 Rust 项目仍可直接依赖 `tape-rs` 包，使用 `tape_rs::client` 模块。

- `--fdb-metadata-readonly`：仅 FDB 元数据查询，不启动设备执行器。
- `--fdb-owner-readonly` 提供逐驱动器内容读取和池管理，按需装卸磁带。
- `--fdb-owner-writable` 提供逐驱动器读写和介质管理，接管时核对原未确认 S4。
- `--fdb-s3 --s3-listen 0.0.0.0:7402`：开放匿名 path-style S3；只读 owner 提供读取；可写 owner 支持 PutObject、DeleteObject 和 RenameObject。

owner 模式要求 FDB 集群文件、Raft 成员配置及客户端 HTTP 地址。S3 端口须与各节点 `--s3-port` 一致。FDB owner 模式可显式共用 `--http-vip` 与 `--http-vip-interface`。多库 VIP 沿用 Raft 入口 owner 的多数派许可和严格撤址确认，FDB 数据仍通过原 `/v1/fdb` 路由访问；共享 `/cluster` 控制发现及规范库、池、磁带管理入口，不开放旧 SQLite 文件或管理写入路由。owner-readonly 的文件内容只读，仍允许持久池管理以及显式 rescan、assign、move；import、unassign、validate、online 等介质生命周期任务和文件写入需要 owner-writable。metadata-readonly 不执行管理变更。S3 同时指定 `--fdb-s3`。这些开关不构成现场操作授权。

## 在线纳管物理带库

以显式 FDB owner 模式启动各节点，提供 `--id`、`--listen`、`--peer`、`--data-dir`、`--client-listen` 和 `--fdb-cluster-file`。节点从 FDB 加载受管带库及设备范围。受管清单为空时，控制面可直接启动。

部署 `ltfsd` 时无需配置 systemd `DeviceAllow` 或维护逐设备清单。服务使用宿主机的设备访问权限，按 sysfs 和设备序列号发现机械手与驱动器。发现阶段只发出只读探测命令。纳管与设备操作依据 FDB 中的受管范围、设备身份和 PR 状态执行现行校验。

```sh
ltfsctl -e NODE:7401 library discover
ltfsctl -e NODE:7401 library acquire SERIAL
ltfsctl -e NODE:7401 task show TASK_ID
```

`library acquire SERIAL` 由服务端在 FDB 中判定首次纳管、继续原任务或接回已交还的带库。已上线时返回 `already_online`。命令在提交前保存操作 UUID 和预期目录代次，接回请求还固定当前交还回执。可用 `--request PATH` 指定请求文件，省略时在当前目录生成 `acquire-<operation>.json`。响应丢失时通过 `library acquire --request PATH` 重放原请求。各 `-e` 端点应属于同一集群，重放也使用原集群。准备请求过期后需重新取得当前状态。

发现通过只读探测核验设备身份、完整库存和 PR。首次纳管允许磁带留在驱动器和槽位内，现有介质位置随库存登记。留在驱动器中的未分池磁带保持原位，该驱动器处于有带、未建立卷读会话的状态。使用发现返回的机械手序列号，存在多条可核验的 FC 控制路径时，服务按 WWPN 字典顺序选择可唯一绑定且具备完整证据的端口。自动选择时，一台节点的机械手 DVCID 请求或首次 PR 注册键读取因传输故障或设备忙而未返回结果，可以由另一节点在同一 WWPN 上的完整证据补足。发现结果保留故障明细。遇到其他本机进程持有的设备锁时，仅发送 INQUIRY 核验身份和 PR IN 查询占用，跳过库存读取。只读核验确认序列号后，该路径只影响对应设备，持锁设备上的空 PR 观测不足以通过纳管预检。身份或范围冲突、PR 占用以及无法核验的部分 PR 结果仍阻塞准入。

首次提交可通过 `--name NAME` 设置显示名。`--auto-resume` 将当前纳管记录的自动续跑选项设为 true，缺省为 false。重复提交时省略的选项沿用 FDB 中的原值，显式给出不同选项返回 `409 onboard_conflict`。统一取得请求在准备后固定新目录 UUID，旧 `library onboard` 请求由服务端生成目录 UUID，后续回执均沿用原值。

纳管受阻后，默认等待同一序列号的 PUT 再推进。启用自动续跑的带库通过 FDB 分别保存整库挂载及各设备隔离的下次可推进时间，故障持续时将等待从 500 毫秒逐步翻倍，最长 8 秒。显式 PUT 清除退避并使用 FDB 已登记的 FC 控制端口和设备范围。隔离命令结果未定时，先读取 PR 核对原轮次的注册和预留。能够确认原命令效果后才继续隔离，空注册表或缺少响应的观测不足以确认原命令结果。

首次上线前，纳管推进期间若持续缺少合格的机械手执行节点，服务暂停原绑定的发令，并重新核验当前 FC 控制端口的设备范围、库存和 PR。当前路径未通过完整核验时，服务尝试切换到可核验的替代路径。仍能唯一打开的磁带机按原策略等待隔离失败冷却结束，纳管无需再次提交。切换要求机械手身份及完整驱动器序列号与登记范围一致、全部驱动器为空、设备 PR 可核验，且原绑定下可能已发令的尝试均已结清。结果未知的机械手 PR 命令须由原 FC 路径正向回读确认，并与替代路径的 PR 证据吻合。仅看到替代路径上的空 PR 表无法结清原尝试。遇到外部 PR 占用、无法确认来源的注册或未结清的尝试，纳管报告 `blocked` 并保留现场。

仅当原端口通过完整核验，且报告的驱动器序列号与 FDB 登记集合一致时，服务才可取消切换。FC 探测在后台推进。探测等待期间，其他库仍可登记和确认挂载。

核验通过后，FDB 更新当前控制端口。Raft 应用同一绑定并记录回执后，才允许新轮次发令。从节点回放切换日志后会按已应用的绑定补挂本机执行器。补挂失败在本节点重试，已应用的绑定与 FDB 一致时才重试挂载。纳管回执的 `changer_target_port` 显示 FDB 当前绑定的 WWPN，即使仍在等待 Raft。切换沿用原目录 UUID 和初次提交的选项。重试仍按原请求校验，显式指定端口时应提交最初请求中的 WWPN。

`library onboard` 和 `library onboard-status` 使用位置参数指定机械手序列号。状态查询只读 FDB。遇到未挂载纳管接口的端点时，客户端会尝试其他已配置端点。提交结果未定时，可以换节点查询或按原序列号重试。只有 `onboard_not_found` 表示该序列号没有当前纳管记录。

`task list -l SERIAL` 按机械手序列号分页列出首次纳管、交还和接回的当前及历史回执，并查询当前活动目录的普通管理任务。用返回的 `task_id` 执行 `task show TASK_ID` 查询原操作。首次纳管任务号为 `onboard:SERIAL:NAMESPACE`，交还或接回任务号为 `handoff:SERIAL:NAMESPACE:OPERATION`。集群范围的 FDB 管理入口无需本地设备执行权，可在活动目录撤下或换代后查询旧回执。仅挂接本地带库的节点仍按原目录授权查询。生命周期任务暂不接受 `task cancel`。

新记录的生命周期回执保存在目录命名空间之外，从同一事务更新阶段和可查询回执。永久解管清理普通目录和数据索引时保留这些任务键。开发阶段沿用新写入格式，无需回填旧目录。

选定的控制路径须返回可核验的完整 DVCID 驱动器序列号和可持久化的库存。存储槽、I/E 槽和驱动器合计最多 4,096 项，完整库存记录编码后最多 90,000 字节。预检和正式采集均校验这些条件。

纳管以一个 FDB 事务登记整库设备、空根目录和逐驱动器路由。Raft Leader 分页对账尚未确认登记的带库，并按原设备范围幂等补提。纳管回执进入 `online` 前，须取得原设备范围的 Raft 提交回执、观察时间在有效期内的机械手完整库存及同一核验轮次内的全部设备就绪证明。初次上线和逻辑带库资源分配采用同一库存有效期，上限为 90 秒。Raft 尚未确认全部驱动器的执行者就绪时，机械手继续等待。全部驱动器的执行者就绪后，多轮未在许可内收齐证明才报告核验超时并进入 `blocked`。实际设备不可见和隔离失败会记录各自的阻塞原因。新库已启用逻辑带库能力，首次确认 `online` 后方可分配驱动器、存储槽和 I/E 槽。owner 模式的 `/readyz` 对请求范围内尚未首次上线的已挂载带库返回 503，附带带库序列号和纳管阶段。首次上线时留在未划分驱动器中的未分池磁带，可按机械手序列号和条码显式归槽。执行前须确认原装载、可信原槽和两端资源均未划分且可用。归槽完成后，可划分资源并显式接入既有 LTFS 介质或初始化空白介质。资源划分见[逻辑带库说明](reference/logical-libraries.md)。

发现表格会显示 sysfs 可见的机械手。没有序列号时，同一 FC 目标端口和 LUN 的观测可合并显示，仍需从设备读取真实序列号。设备路径、目标端口和 LUN 都不能作为 `onboard` 的序列号参数。只有主动探测得到的候选库能参加纳管校验。

使用 `library discover --json` 查看候选库和阻塞原因。CLI 纳管时，将候选库的 `changer_serial` 作为 `library onboard` 的位置参数，服务会重新校验硬件状态并自动选择控制端口。JSON 的 `onboard_targets` 仍提供 HTTP 和 SDK 可用的预检参数。已有外部预留等阻塞会保留在 `candidates[].blocking_reasons` 中。

装带驱动器的就绪状态采用新版 FDB 所有权记录。升级时先停止同一 FDB 集群上所有读取或写入驱动器所有权的旧服务，统一更新后再启动。新服务启动后可自动续办未完成的纳管，写入新版所有权记录后无法直接回退到旧二进制。

HTTP 发现入口为 `GET /admin/libraries/discover`。纳管提交和查询使用 `PUT /admin/libraries/{changer_serial}/onboarding` 与 `GET /admin/libraries/{changer_serial}/onboarding`。PUT 的 JSON 选项为 `name`、`changer_target_port` 和 `auto_resume`。PUT 对 `onboarding` 或 `blocked` 返回 202，对 `online` 返回 200。GET 对已登记记录返回 200。Rust SDK 对应 `FdbClient::onboard_library(serial, options)` 与 `FdbClient::onboard_library_status(serial)`。

发现响应在顶层 `unresolved_devices` 中按节点 ID 保存身份仍待核验的路径。候选库的 `nodes[].node_id` 对应此表。混合使用 owner 端点和未提供发现接口的元数据端点时，客户端会继续尝试其余端点。

受管 namespace 必须有布局版本 2 标记。磁带反向归属键包含 namespace、布局版本、池 UUID、带库和条码，使空池检查可按池进行有界查询。目录及设备执行权通过活动路由核验。开发环境验证使用隔离 FDB 和新建测试数据。

## Active 池

普通客户端和默认构建的 `ltfsctl` 可创建、查询和分页列举池：

```sh
ltfsctl -e NODE:7401 --library SERIAL pool create archive --request create-pool.json
ltfsctl -e NODE:7401 --library SERIAL pool show archive
ltfsctl -e NODE:7401 --library SERIAL pool list --json
```

CLI 只读捕获 namespace 并在原文件中固定池 UUID，重试使用同一 namespace、UUID、名称和上限。空池创建在任一设备服务模式的 HTTP 节点受理。FDB 事务核对当前逐驱路由和管理准入，原子登记池主记录、名称索引、虚拟根 inode 和目录项。默认策略为无介质限制及默认告警策略。已有相同属性返回原记录，UUID 或名称冲突返回 409。指定介质的建池请求进入持久任务，由机械手和选中的驱动器按各自许可执行。

HTTP 使用 `POST /libraries/SERIAL/admin/pools`，携带 `x-tapers-catalog-namespace: NAMESPACE_UUID`，正文包含 `version=1`、固定 `id`、`name`、`file_limit`、`created_at_millis` 和完整 `policy`，最多4 KiB；创建返回201，原请求重试返回200。SDK 不确定响应时保留原 UUID 和创建时间；切换 namespace 后拒绝原请求。提交后执行许可失效可能返回504，应按原 UUID 查询。详情为 `GET /libraries/SERIAL/admin/pools/POOL_UUID`；列表为 `GET /libraries/SERIAL/admin/pools?limit=100&after=TOKEN`，默认及最多100条，按池 UUID 排序。游标绑定库和 namespace，跨页不保证同一快照。

当前持久池记录编码统一为 v4，必须含有效的 UTC 毫秒创建时间。该时间表示 FDB 池登记事件，不推断磁带格式化时间；重试与属性更新均不改变它。无时间字段的原型格式不读取、不补写，开发数据按当前格式重建。查询核对虚拟根和控制索引，缺失或冲突返回失败，不以空池或隐式修复代替损坏记录。池重命名、空池删除、策略修改使用下述持久化管理任务。

池虚拟根的五个初始 LTFS 时间统一来自池记录的 UTC 毫秒创建事件，保存为九位小数的 UTC 文本；初始 readonly=false，file_uid=1 仅为逻辑根元数据，不证明任何物理卷的根 UID。原生创建将池记录、索引、根目录项、inode 及不可变查询元数据投影原子写入。离线导入使用 `create_pool_root(namespace, pool)`，从已登记池记录生成同一根；仅允许 Building/Ready，不改变来源声明修订号。通用目录接口拒绝代建已登记的池根。已存在的根必须完整且与原创建记录一致，缺目录项、属性或投影均报错，不回填旧原型数据。导入预期摘要也使用该创建事件；后续物理卷格式化或导入时间不覆盖它。

删除只允许目录为空、没有任何磁带归属、介质接入屏障或活动写入目标的池：

```sh
ltfsctl -e NODE:7401 --library SERIAL pool delete POOL_UUID --request delete-pool.json
```

请求固定池 UUID 与预期 revision，保存及重试规则与其他管理任务相同。执行事务核对全部约束后，原子清除池主记录、名称索引及虚拟根，保存最终修订号的退役记录和成功回执。已删除 UUID 永久拒绝再次创建；旧创建或删除请求不能使其复活，也不能影响后来复用旧名称的新 UUID。排队任务可由新 owner 接续，已取消任务不执行。空的已绑定卷、待接入归属、离线或黑名单磁带同样阻止删除；损坏索引报错，不假定没有磁带。不提供强制删除，不隐式卸带、解除归属或擦除介质，非空池清理和介质释放须使用对应显式命令。

## 管理策略与持久化任务

池策略、驱动策略与磁带在线/黑名单策略的权威在 FDB。设备执行器在完整介质请求之间处理管理队列，再从同一 FDB 读版本读取本次调度所需的池、驱动和磁带策略；不从冻结的 Raft 策略补值。磁带策略仅点查已挂载与本次目标条码，最多65个，不扫描历史介质。驱动默认启用、角色 mrg；模型不包含节点分组。

```sh
ltfsctl -e NODE:7401 --library SERIAL fdb drive set DRIVE_SERIAL --patch '{"role":"mr","enabled":true}' --namespace NAMESPACE_UUID --request drive.json
ltfsctl -e NODE:7401 --library SERIAL pool set POOL_UUID mount_limit 1 --request pool.json
ltfsctl -e NODE:7401 --library SERIAL pool set POOL_UUID name archive --request rename.json
ltfsctl -e NODE:7401 --library SERIAL tape show BARCODE
ltfsctl -e NODE:7401 --library SERIAL --pool POOL tape offline BARCODE --request offline.json
ltfsctl -e NODE:7401 --library SERIAL --pool POOL tape set BARCODE --patch '{"blacklisted":false}' --request allow.json
ltfsctl -e NODE:7401 --library SERIAL --pool POOL tape online BARCODE --request online.json
ltfsctl -e NODE:7401 fdb control status pool.json
ltfsctl -e NODE:7401 fdb control run pool.json
ltfsctl -e NODE:7401 fdb control cancel pool.json
ltfsctl -e NODE:7401 --library SERIAL fdb control list --limit 100
```

客户端先只读准备并核对 namespace，再用0600、不覆盖、文件与父目录 fsync 保存稳定请求，策略管理提交后等待终态，磁带导入则异步返回任务号。文件已存在时直接失败，避免把原请求覆盖成新身份。响应丢失或进程重启后保留文件，通过 control run/status 使用原 UUID 与请求代次；不得重新生成请求来猜测首次结果。保存文件损坏、符号链接或非规范 JSON 均拒绝。默认客户端构建无需 FDB SDK。

策略与原生生命周期任务写入需要 writer 模式，池管理及显式 rescan、assign、move 也可在 owner-readonly 受理；非 owner 最多转发一次，登记与执行分别核对 Active 路由和 owner epoch；设备 actor 还须持有 Serving 许可才执行。FDB 先原子登记 queued 请求和队列索引，执行时把策略变更、成功/失败终态及队列移除放进同一事务。策略任务的取消与执行原子竞争；支持运行中取消的介质任务按各自协议结清原操作及必要回滚后才进入 cancelled。终态不可更改。业务修订冲突保存为 failed；损坏或权威变化停止本轮服务。queued/running/failed/cancelled 均不表示介质写入成功。执行器接任后自动继续未结束队列。

每个请求是最多4 KiB的规范 JSON，字段严格为 version=1、library、namespace、epoch、operation、change。池、驱动及磁带变更带预期 revision；CLI 从当前资源读取后填入，提交前资源再次变化时失败而不覆盖。

持久管理任务账本：任务与队列按 namespace、真实物理库、请求代次及 operation 隔离；请求指纹绑定完整参数。每库排队/执行索引上限为 100（`MAX_QUEUED`），超额返回 `ManagementQueueFull`，调用方有界退避。已有相同原请求优先返回原记录，不因队列已满而新建任务；同身份不同指纹拒绝。登记/状态变更、队列索引与 `task.status.changed` 通知在同一 FDB 事务内完成；读取核对原任务、队列和通知投影，不自动补齐孤立记录或以测试注入冒充真实状态。通知写入失败中止业务事务，详见 [通知协议](fdb-notifications.md)。

queued 可以原子取消并移除自有索引；running 必须按任务类型的专用取消/恢复协议结清。现行通用入口对运行中的 reclaim、import、unassign、validate、online 分派相应处理，其余运行中的任务拒绝通用直接取消；不因客户端超时或取消就释放设备资源。原任务终态与回执保持可查，旧 owner 不得继续修改。实现及隔离测试见 [管理任务账本](../src/managed_catalog/control/management.rs)。

同池导入或维护屏障产生的 `PoolImporting` / `PoolBusy` 是等待条件。策略请求保留原 queued 身份，执行器轮转后继续处理其他池的可执行任务，保留 Library 的 Serving 和取消入口；屏障解除后再应用原策略。同步等待超时只表示结果未定，使用原请求查询或继续等待。设备错误、损坏状态及 owner 失效仍停止本轮服务。

池 patch 允许 name、file_limit、media_restriction、mount_limit、low_space_warning_enabled、low_space_warning_threshold、no_space_warning_enabled。名称沿用创建规则：非空、最多255字节，不含 NUL 或斜线，按原始文本区分，不自动改写。重命名在同一事务检查 revision、更新池主记录、释放旧名称并登记新名称；名称冲突不留下策略或名称索引的部分修改。损坏或孤立名称引用报错，不覆盖修补。UUID、虚拟根和创建时间保持原值，改名不影响按池 UUID 访问文件；原成功请求重试只返回原结果，不把后来改名的池恢复成旧名称。驱动 patch 允许 enabled、role；role 为 m/r/g 的无重复非空组合。文件数上限按卷物理索引中的文件条目计算，包含链接条目，不包含目录；已核验基线来源记录保存文件数，S4 索引观察与本代计数原子登记。来源记录强制保存文件数、真实原始索引种类及完整前驱链：版本1、文件数8字节和带版本的来源身份；Full 为77字节，最多64个前驱时为4301字节。不接受此前42/50字节原型记录，开发库需重建。选带跳过达到上限的卷，实际追加前再次检查，跨越上限的批次在任何预约/追加前拒绝。已提交请求的重试仍返回原成功结果，读取不受写入文件数限制。修改策略本身不装卸介质；介质限制、驱动角色与挂载上限在后续调度中生效。告警开关仅完成策略存储，新的 FDB 容量监控与告警执行仍待接入。

磁带 patch 支持 online=false、blacklisted 布尔值及 offline_message 文本，至少一个字段；online=true 必须通过 tape online 的实带核验任务。离线说明独立按 namespace/library/barcode/volume 存在 FDB，随原归属解除清理；不修改卷内容。任务还必须固定 barcode、pool、volume 和预期 revision；条码重新绑定、池/卷或修订号变化时拒绝旧变更。策略仅能针对已绑定卷，尚在接入保留阶段的条码不可修改；卷的扫描就绪状态不应阻止管理者将其禁用。CLI 的 `--pool` 可作额外归属断言，`tape import` 仍须提供目标池。条码归属使用必需的版本化44/60字节编码，含 revision 与两个策略标志；初始 revision=1、online=true、blacklisted=false。不接受此前33/49字节原型记录，也不回填冻结状态；开发库按本版重建。

离线或黑名单阻止后续内容读取、写入选带、实际追加及需要写索引的脏尾收尾；纯元数据完成已经物理提交的批次不受该策略阻断。读取前后均核对当前策略修订。策略禁用返回暂不可用并保留可信 owner 的 Serving 许可。已准备但未提交的上传保留原请求，重新允许后可重试同一请求；已经成功的上传与管理任务重试只返回原终态，不重复写带或应用策略。策略任务只改 FDB，不隐式 MOVE、写带或修改 MAM；禁用时已挂载介质可能留在驱动器，调度不会为腾出驱动器自动卸载它。显式机械管理使用 tape move；offline 本身不移动介质。

HTTP 前缀为 `/v1/fdb/control/SERIAL`：GET window、POST prepare 为只读；POST requests 登记任务（queued 返回202），GET requests 分页，GET/DELETE requests/EPOCH/OPERATION 查询/取消，GET policy?kind=drive|tape&target=BASE64URL 查询单资源。点查/取消必须给出唯一 x-tapers-catalog-namespace；列表默认/最多100条，游标绑定库、namespace和资源。管理请求使用独立代次窗口，不与上传窗口混用；历史回收尚未提供入口，当前不自动删除回执。


## 带库和磁带管理入口

管理命令及参数以 [CLI 参考](cli-reference.md) 为准；HTTP 路由与作用域见 [管理模型](management-model.md#http-层级)，只读库存、驱动、节点与磁带查询的分页、观测和错误语义见 [FDB 管理查询](fdb-management-queries.md)。查询只读取已保存的事实，不因 list/show 发设备命令；库存采集与发布见 [带库库存与巡检](fdb-library-observations.md)。历史 EE 行为和版本差异仅作 [生命周期研究](research/ee-management-lifecycle.md)，不作为项目现行接口或实带验收结论。

### 顶层磁带导入与异步任务

```sh
ltfsctl -e NODE:7401 tape import TAPE01L8 TAPE02L8 -l SERIAL -p POOL
ltfsctl -e NODE:7401 tape import TAPE01L8 -l SERIAL -p POOL -P /incoming -R --request intake.json
ltfsctl -e NODE:7401 tape import --request intake.json
ltfsctl -e NODE:7401 task show NAMESPACE:LIBRARY_SERIAL:EPOCH:OPERATION -l SERIAL
ltfsctl -e NODE:7401 task cancel NAMESPACE:LIBRARY_SERIAL:EPOCH:OPERATION -l SERIAL
```

池可用名称或 UUID。CLI 从服务捕获并固定当前库、namespace、池 UUID 与请求窗口；不要求用户操作 FoundationDB。默认在 `XDG_STATE_HOME/tape-rs/imports`（未设置时使用 `~/.local/state/tape-rs/imports`）的独立0700目录保存0600请求。`--request` 在单盘时指定新文件，多盘时指定保存各请求的目录。先保存原请求再登记任务；断线或等待超时后，只使用对应原文件恢复，不能重新生成请求来推断旧结果。多盘是独立任务，队列按设备许可串行执行；批次返回各盘的原文件和任务号，部分失败整体返回非零。

导入目录使用池内规范绝对路径。默认 `-P /IMPORT`，每卷放入 `/IMPORT/BARCODE`；指定 `-P /incoming` 时放入 `/incoming/BARCODE`；加 `-R` / `--merge-tapes` 时直接合并到指定目录，不再追加条码层。EE 导出卷保留原 GPFS 路径作为相对子树，所以原 `/ee-gpfs/dir/file` 导入 `-P /incoming -R` 后位于 `/incoming/ee-gpfs/dir/file`。已有目录合并并保留原 inode/属性；普通文件重名时在完整文件名后寻找 `_1`、`_2` 等空位，例如 `name.txt_1`，不覆盖原文件。文件与目录类型冲突明确失败。目标路径映射与任务进度持久化，新 owner 继续原映射；取消/失败只撤销本任务创建的节点，不删除已有合并目录。恢复 `--request FILE` 不允许另传路径或合并参数。

`tape import` 始终异步受理并立即返回任务号，不提供同步等待模式。命令成功只表示任务已受理，不代表磁带已导入；通过 `task show TASK_ID` / `task list` 或对应 HTTP GET 查询阶段、计数与终态。受理响应丢失时保留原文件，通过 `tape import --request FILE` 提交或查看同一任务；已经 failed/cancelled 的原请求只返回原终态，不偷偷生成新任务。公开任务号包含 namespace，切换目录后查询或取消旧任务不会误指新目录里的同号任务。 任务权威记录、阶段、已提交进度和终态保存在 FDB，与原请求身份绑定；SQLite 仅存本地可重建的索引暂存/重放缓存。SDK 使用 `submit_management_saved` 和 `management_status`；同步 `run_management_saved` 拒绝介质导入，避免客户端长期占用连接等待设备。

HTTP 先使用带库管理 context/requests/prepare 固定完整请求，再以规范 JSON 提交到 `POST /libraries/SERIAL/admin/pools/POOL_UUID/tapes/BARCODE/import`。请求中的 library、barcode、kind、namespace、epoch、operation 都与原准备结果一致；该接口复用同一持久管理任务，不另造第二套任务。`GET /libraries/SERIAL/admin/tasks/EPOCH/OPERATION` 查询原结果，`POST /libraries/SERIAL/admin/tasks/EPOCH/OPERATION/cancel` 请求取消，`GET /libraries/SERIAL/admin/tasks` 分页列任务。带库作用域路径和 `x-tapers-catalog-namespace` 头均为必需。只读服务拒绝导入和取消。

本项目恢复的是池内 FDB 目录及磁带归属，正文保留在源磁带，不构建 GPFS stub、不做 EE 的介质格式转换。默认 IMPORT/BARCODE、-P/-R 和自动冲突 _i 使用上文规则；已有源池标记不匹配时拒绝，不偷偷重写。空白带初始化使用另一个显式确认的 assign 任务。

### 流式处理与进度

索引物理块缓冲在分配前验证大小，范围为 1..=0xFF_FFFF 字节，与 `TapeDrive` 的 READ(6) 24-bit 限制一致；异常标签返回 `LocalCapacity`，不发送数据 READ 命令。

流式 XML 扫描在读取事件前限制事件缓冲，单事件和文本字段各有 64 MiB 预算；当前未闭合节点及祖先保留的元数据输入共享 128 MiB 预算。发出节点后归还该节点的预算，不按累计文件数保留目录树。超限返回 `LocalCapacity`，不截断属性或形成可发布的来源证明；完整目录与增量重放继续使用受容量和剩余空间约束的磁盘暂存。原始索引摘要、两分区构造和必需前驱链仍须完整核验，流式处理不代表只读头部。

索引读取、Full/Delta 重放和候选列举使用有界内存及受预算限制的磁盘暂存，不把所有文件或整份 XML 装进一个 Vec，也不把文件正文复制回磁盘。先核对固定来源，再以小页预检、分批事务物化；本任务的临时目录受池屏障保护，只有完整来源再次核验和最终发布成功后才对外可见。不能因某批元数据已写入便声称整盘成功。

任务查询的 `progress` 是与任务同一 FDB 读版本的派生视图：`source_pending` 表示尚未固定完整来源（可能等待介质或正在读索引）；随后为 `preflight`、`materialize`、`rollback` 或终态。来源确定后返回 `physical_files`、`total_paths`，物化/回滚阶段返回实际 `processed_paths`；未知计数为 null，不估算虚假百分比。取消正在执行的 CDB 不会立即中断设备命令；现有索引捕获及重放阶段的响应时间也受其分段检查边界约束，大索引的取消延迟与吞吐仍须现场验证。

## 原生介质接入

显式选择现有 LTFS 磁带与目标池：

```sh
ltfsctl -e NODE:7401 --library SERIAL --pool POOL tape import BARCODE --request intake.json
ltfsctl -e NODE:7401 tape import --request intake.json
```

HTTP/SDK 使用严格的 `media-import` change：`kind`、`pool`、`barcode`、`volume`（规范 UUID 或 null）、`path`（如 `/IMPORT`）、`merge_tapes`（布尔值），六个字段均必需。`volume` 提供时必须与实带标签 UUID 相同；执行器从实际介质读取并绑定卷身份。原 `fdb tape import` 入口已删除，原四字段请求也不再接受。首版持久化模型变更先完整归档核验受影响应用元数据，再在停机后清理并重建；不读取旧请求或节点分组格式，不清理 FDB 系统数据或磁带内容。

入口仅在 writer 模式注册。此命令明确授权对指定条码装带和只读核验；不格式化空白介质、不修尾、不写文件标记或 MAM。真实设备操作仍须遵守部署的带库与介质授权范围。本项目导入 FDB 对象目录，不进行 IBM EE 的 GPFS stub 转换，不因 EE import 会写磁带而隐式修改介质布局。

设备访问前先原子登记条码保留、running 任务和池屏障；首次导入保留未分配条码；已分配条码须与目标池及原卷一致，并固定原刷新快照。逐驱动器 HA 下，普通导入在原机械装带确认后登记目标驱动器的原任务占用，机械手可为不同池内、具备空闲且密度兼容驱动器的后续普通导入执行装带。介质核验及上线任务在机械位置确认后也登记各自的驱动器预约，允许符合相同条件的独立导入与核验并行。正文核验、目录投影及原请求回滚各自保持驱动器、池、条码和卷占用，结清一个任务不会释放另一个任务的屏障。建池选带等复合管理任务仍沿用其原准入协议。部署此版本前应结清原有导入和核验任务，统一更新同库执行节点；旧执行节点不支持并发 loaded 设备任务预约。两者均须符合池介质限制。写前文件预约、文件收据和批次占用均阻止接入开始；反向的文件预约及直接收据登记也在同一事务检查池屏障，不能让早先 prepared 的请求绕过接入。上传在查询已知终态后、装带前检查池屏障，池忙时返回 Busy 并保留原请求和健康 Serving；接入结束后可重试同一请求，已知成功或取消结果不受池忙影响。调度沿用 Serving、PR、库存、密度、驱动读取角色、启用与挂载上限约束。缺介质或合格驱动时等待，队列轮转使后续策略任务仍可执行。核对标签后，通过有界流式恢复流程捕获干净 Full 或完整增量链，核验 DP/IP 构造、有限历史及完整节点重放。任务首次绑定即固定原始 head 和每个必需前驱的卷、代数、位置、种类及原始字节 SHA-256，再交叉核对本机暂存清单和 extent 缓存；不将合成 Full 的摘要当成原始增量摘要。暂存使用私有文件、物理空间预留与配置上限；索引和候选分批处理，不把整份对象目录放进 FDB 单事务。

接入先预检全部逻辑路径，再分条物化目录、文件、原生链接、EE 别名与删除记录。来源的 files 是包含 EE 数据对象与链接的物理文件数，paths 是公开逻辑候选数，二者独立；隐藏的数据对象可能使前者更大。文件上限使用物理计数，接入进度使用逻辑候选计数。已有同名目录保留 inode 和属性，普通文件冲突追加 `_i`，类型与删除冲突拒绝覆盖；未知属性保持在独立不可变属性对象中。池屏障期间，该池的公开路径查询、目录分页、S3 对象分页和新上传均返回暂不可用，其他池继续使用。物化记录附带本任务回滚清单；取消或确定失败后，逐页核对记录摘要再撤销本任务创建的数据。目标被改动时保留屏障并报错，不猜测删除。失败或取消不会反向 MOVE 补偿，介质可能留在驱动器；后续显式机械管理使用 tape move；offline 本身不移动介质。遗留的不可变属性对象待后续 GC，不影响原有文件。

发布前再次核验标签、实带索引和整个固定前驱链；同一事务发布扫描来源、就绪指针、卷放置、条码归属与成功回执，并解除池屏障。中断后的新 owner 接续 running 任务与回滚进度，旧 owner 无权继续。接入没有 SQLite 目录导出或 namespace 根文件兼容路径。成功后常规读取使用 FDB 已发布的布局和摘要，上传按已发布卷头及写入证明推进；上传的增量 S4 发布后不再隐式追加未登记的 Full checkpoint。

完整重放基线缓存与原始 delta 子集缓存严格区分，缓存身份包含整个来源链。导入、恢复或专门核验需要重建旧增量基线时，按已登记来源重放，不要求旧基线仍在 DP 尾部，也不要求 IP 仍停留在旧代；暖缓存仍核对物理构造摘要和当前 head/owner/PR。来源或前驱不符则停止相关操作，并由现有执行器撤销不可信的服务许可。暂存清单和缓存采用本版必需字段，不读取旧原型 schema。

常规 GET（含冷读）按 [FDB 正文布局与摘要准入](adr/0006-managed-tape-read-layout-admission.md)固定版本并直接定位正文，核对介质、执行权、长度与摘要。不得为定位正文重放索引、逐请求对账或在 FDB 不可用时改用带上目录。

可写 owner 启动发现已分配磁带的干净 Full 与 FDB 旧头不符且没有本项目在途写入占用时，保留旧基线和管理 Serving，将该带留作待显式导入；普通读写、自动选带及 LRU 不使用它。原 running 刷新先核验原请求、池屏障和快照，再由新 owner 接续，成功发布后才登记可调度挂载。UUID 错误、异常尾、未知增量及已拥有 S4 仍按严格恢复处理。磁带无需先归槽，真实启动、异步刷新和队列取消证据见[物理报告（存档索引）](research/physical-evidence-index.md#loaded-media-refresh-physical-20261104)。

完整 13 项运维命令与 HTTP 层级、安全限制见 [管理模型](management-model.md)。单元测试和隔离 FDB 通过不等同于真实带库验收；现场状态及证据单独记录。

## 受管追加的卷尾证明

受管普通 PUT 优先使用 FDB 核验过的物理目录基线。独立键 `drive-append-tail/1/` 按命名空间 UUID、卷 UUID 各占 16 字节分隔，每卷至多一个值。值按大端顺序保存写驱 epoch（8 字节）、现行物理索引编码（50 字节，含代次、分区、位置、原文摘要和增量标志）和已确认的 DP EOD（8 字节）。卷尾指向下一条可追加记录。现有 writer 编码不变。旧节点不使用该键，缺少该键不能凭旧缓存授权追加。

- 原写驱接管时，读写双方独立核验卷标、物理构造、前驱链与真实 EOD。按核验的物理卷尾与恢复确认同事务登记。只有设备、PR、执行许可与 VCR 也可连续核验时才保留可复用的卷会话。接管保留原任期的记录供核对，旧记录不能授权新任期追加。同代索引或卷尾冲突禁止覆盖。完成写驱退役时清除记录。
- 普通写驱在正文持久屏障后，以严格 READ POSITION 核对实际末块，将原正文证明及布局与逻辑发布绑定。随后在 DP 检查点结清物理卷尾和新索引。原业务发布及原回执规则不变。旧证明只有与当前精确索引、写驱任期和本地已验证卷会话全匹配时才能复用。未决预约、恢复标记或证据冲突禁止直接追加。
- 使用前先在一致读版本核查执行权、索引、卷尾和预约。接管核验结束或已核验读取移动磁头后，直接定位实际 DP EOD 并核对分区、位置和介质连续性。原位连续写核实位置。写前登记容量时在原事务再次核对卷尾，保留逐命令守护、预约与物理持久化校验。
- 该记录只证明受管普通提交的物理边界。它不能跨执行任期单独恢复目录，也不能解释未确认的裸正文。新装载、没有已核验目录或会话证据失效时，仍需按恢复协议取得物理基线。延迟索引的独立正文水位与欠账按 ADR 0009 处理。

## 上传

```sh
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb prepare source.bin /dir/file --request upload-state
ltfsctl -e NODE:7401 fdb upload upload-state
ltfsctl -e NODE:7401 fdb status upload-state
ltfsctl -e NODE:7401 fdb status upload-state --details
```

父目录须已存在。默认只创建；覆盖必须显式指定 `--expected-version`。FDB 逻辑版本从1开始，覆盖版本必须大于0且可递增；0被拒绝，不能代替未指定的只创建条件。服务端从池中选择合格卷，条码仅可作为诊断约束，不是普通上传的必填项。准备只查询，不 MOVE、不写带、不预留路径或配额；实际写入重新验证资源、卷代数、路径和当前版本。 SDK `prepare_file` 使用必填 `UploadCondition`：创建传 `Create { namespace, parent }`，parent 是原直接父目录的 inode，覆盖传 `Replace(FileVersion::Fdb { namespace, inode, version })`。只含数字版本的 SDK 参数已删除；跨域版本、空 UUID、零或溢出版本在读取源文件和发 RPC 前拒绝。准备应答必须匹配原 namespace、创建父目录或覆盖 inode 和版本；同名删除重建即使版本号相同也失败，不把条件改绑到新 inode。CLI 沿用现有 `--expected-version`，只读捕获真实目标身份并核对用户版本后提交完整条件；创建只读捕获目标直接父目录的 namespace 与 inode（不绑定会因兄弟项变更而递增的目录版本），不新增命令或标志。

内容覆盖保留原逻辑文件的文本及二进制自定义 xattr 和 readonly，重新生成时间、卷内 UID、extent 与内容摘要，并清除源属性中的 `tapers.version`。同卷与跨卷覆盖均从 FDB 原逻辑 inode/版本读取完整属性；捕获后，预约事务再次核对原身份与版本条件。服务端沿用索引字节预算作为整个批次覆盖属性的编码字节上限，在任何文件追加前完成属性读取；属性缺失、损坏或超出预算时拒绝追加。

SDK `FdbClient::prepare_file(library, pool, path, source, condition, barcode, directory)` 在发出 prepare RPC **之前**，先保存原 operation UUID、完整逻辑条件、长度、SHA-256 与独立正文。CLI 先只读捕获目标身份，再进入此工作流。目录0700权限、`request.json` 和 `payload` 为0600；目标必须不存在。正文独立 inode 流式复制，核对长度和 SHA-256，文件及目录持久化后原子发布，不使用活动源文件的硬链接。原意图一经保存便固定，源文件后续修改、截断或删除不影响恢复。

本地必需状态文件采用当前格式 version=2，含 version=2 的原逻辑意图、可空的服务端准备结果及整体校验摘要。原意图的 parent 字段必需：创建必须是非空原父目录 UUID，覆盖必须为 null，并保留原文件 inode/版本。尚未准备的 Draft 不填造文件 inode、卷、扫描或代数。父目录删除重建后，即使路径相同，原 Draft 仍拒绝新的 parent，保留原 UUID 与正文，不自动改绑或发 PUT。纯 prepare RPC 成功后，核对原条件与原操作，先 fsync 临时状态文件，再在独占目录锁下原子替换整个状态并持久化；只有完整准备结果落盘后才允许 PUT。文件缺失、截断、摘要不符或字段不完整均报错，不解释成新的 Draft，不从当前路径修复。不接受旧物理头单 JSON 或旧本地头格式，没有兼容 reader。服务端准备头和上传身份采用当前 version=2：仅有 namespace、parent、file、previous、operation、epoch、size、sha256、可选 barcode，库、池、路径来自外层及 URL；不存在物理占位字段。

准备失败时已发布的原请求目录和正文保留。`FdbClient::status_saved(directory)` 返回 `NotPrepared` 表示尚未完成准备，此时不发物理结果查询；`upload_saved(directory)` 使用保存的同一 operation、条件和正文继续纯 prepare。不能重新生成 operation 或改绑目标。逻辑准备身份保存后，使用 `PreparedUpload::load(directory)` 和原身份状态查询。CLI 沿用 `prepare/upload/status` 入口，失败后保留目录并运行 `upload`，不重新 prepare。准备结果只固定原 namespace、父目录、路径、inode、覆盖条件、operation、请求代次、正文及可选条码约束，不绑定物理卷、扫描或下一次索引代数。同卷其他提交推进索引后，尚未准入的原逻辑请求仍可提交；执行线程在首次准入时选择当前合格目标。已有写前预约、已升级 I 收据或 S4 未确认的请求必须复用或恢复原物理尝试，不改写客户端准备记录、不生成新 operation，也不重新追加未知结果的内容。

`FdbClient::upload_saved(directory)` 返回 `CommittedUpload`，不再返回单个数字。成功必须取得并验证原操作的完整回执；`version()` 返回真实 `FileVersion::Fdb { namespace, inode, version }`，`operation()` 返回原 UUID，`details()` 保留原物理字段及完整属性。PUT 201 或轻量状态中的 committed 数字仅触发原回执查询，不能单独确认完成。 原完整回执验证后，SDK 将其以 `receipt.json` 保存到原请求目录：当前 envelope version=1，绑定必需原请求头的摘要，并以独立 domain SHA-256 校验全部字段；0600 临时文件 fsync 后以 NOREPLACE 原子发布，持久化目录。随后才校验并删除本目录中长度、SHA-256 与 dev/inode 均一致的独立 `payload`；源文件不删除。已保存的原请求头与回执继续保留。尚无本地完整回执且服务端完整回执缺失、损坏或属于其他操作时返回错误，保持原请求目录和正文，不从当前路径补证、不重新准备。原操作已提交且完整证据有效时，即使保存的正文已被用户移除，也能只读返回首次回执。CLI 沿用 `fdb upload`，输出原操作 UUID 与完整 FDB 版本。 已有本地完整回执时，重启后的 `upload_saved`、`status_saved` 和 `saved_receipt` 均可在无服务端、无正文的情况下返回原结果，不受服务端保留窗口清理影响。若回执已落盘但正文尚未删除，只有显式 `upload_saved` 会完成清理；查询不修改目录。`saved_receipt(directory)` 优先读本地完整回执，没有本地记录时只查询服务端原结果而不保存。CLI `fdb status --details` 使用该只读流程。损坏、截断、超预算、非普通或不属于原请求的本地回执均报错，不回退网络修复；缺少必需原请求头也不能从回执重建。

需要跨调用保留原目录身份时，使用 `UploadJournal::create(library, pool, path, source, condition, barcode, directory)`：它仅在本地保存原意图和独立正文，不发 RPC；`UploadJournal::open(directory)` 只独占打开现有请求，不创建新请求。句柄不可克隆，提供已验证的 library、namespace、pool、path、operation、condition、size、sha256 和 prepared 只读访问。将同一句柄传给 `FdbClient::prepare_journal` 与 `upload_journal`；失败后继续持有并重试，不按路径重新选择操作。目录被移动、原路径放入另一份合法请求时，句柄仍只操作原目录、原 UUID 和原正文；原请求头被替换或修改则在 RPC 前拒绝。独占租约随句柄跨线程移动，其他写入者无法同时打开；释放句柄只关闭描述符，保留磁盘记录。`prepare_file` 和 `upload_saved` 便捷入口共用这一实现。

一次 upload 调用仅发送一次可能到达服务端的 PUT。响应不确定时查询原 operation；不按路径内容推断归属，不新建 operation 或换卷重写。再次执行同一命令先查询原身份；已发布返回原回执，存在未结清物理尝试时只查询。允许原身份重试时，核验客户端已保存正文后发送。未确认且保存正文损坏或缺失时保留目录并报错，不重新准备请求。该约束用于写入正确性，避免首次版本中的重复追加，不是历史兼容功能。

所有新文件 PUT（含原生、S3 及副本成员）免服务端本地正文持久化。优先有界直传，需回读时使用无目录项的匿名 tmpfs，空间不足拒绝。旧版封存仅兼容恢复。此规则不改变客户端状态文件、FUSE 日志、FDB 预约和回执、介质提交及校验要求。客户端保留可重放输入至最终确认。失权后先查询原身份，未确认时核验原尝试与真实落带结果，只有确认未执行或安全结清且允许重试才可重传。

原生整文件入口对根目录新建、声明 SHA-256、长度至少 512 KiB 且不超过请求预算和摘要上限的普通上传采用有界流。短尾记录须在实际长度、SHA-256、EOF 都通过后才交给写驱。已写部分遇到断线或摘要错误时保留原尝试，禁止按收到的字节继续。小文件、子目录和覆盖保留易失缓冲路径。

`GET /v1/fdb/uploads/{serial}` 增加 `mode=whole-v1`、`phase`、`operation`、`epoch`、`size`、`confirmed_bytes` 和 `retry_allowed`。原回执、请求窗口、写前预约和升级后的物理尝试按同一 FDB 读版本判定。查询结果不授予设备执行权，派发和写前准入各自复核。

| HTTP | phase | confirmed_bytes | retry_allowed | 客户端处理 |
|---|---|---:|---|---|
| 202 | ready | 0 | true | 仅允许用原身份发送整文件，仍需通过当前条件检查 |
| 202 | pending | 0 | false | 保留客户端正文，等待原尝试结清 |
| 200 | published | 文件长度 | false | 使用原版本回执，不重传 |

零字节文件以 phase 区分状态。旧服务缺少全部扩展字段时，SDK 对 202 返回 `LegacyUnconfirmed`，仍遵循旧版原身份重试合同。部分扩展字段、身份不符、状态矛盾或中间字节数均拒绝。整文件接口不接受区间 PUT。

上传结果 GET 在元数据只读入口同样开放，不需要启用 writer、当前 owner 就绪或当前执行轮次。客户端继续提交保存的原身份与 namespace；服务端在同一 FDB 读版本核对 Active 路由、请求窗口及保留回执的原指纹，不读取当前路径，也不访问设备。原请求提交后，后续覆盖、删除、同内容重建及 owner 接管不会改变它的首次结果。未结清的物理尝试和仍在开放窗口内的未准入操作返回未确认。窗口已关闭且无尝试时拒绝派发。请求指纹或 namespace 不符时拒绝。已完成的 upload 重试可以先从只读入口取得原回执并直接返回；尚未确认的请求不能在该入口执行 PUT。

目录查询以原逻辑请求指纹识别首次结果，指纹覆盖逻辑条件和条码约束，不包含执行 owner、物理卷、扫描或索引代数。物理写前预约采用当前格式 version=2，保留实际卷、代数、扫描、owner 和逻辑条码约束；预约事务在同一读版本核对条码约束与实际不可变卷放置；不匹配返回 PlacementMismatch，且不写预约、占用或配额。未指定条码仍可自动选带。同一已准入操作的物理身份仍须完全一致，只有执行围栏可按已验证的接管协议更新。终态同时保留实际物理收据指纹和原逻辑指纹，原始详细回执返回真实提交时的物理字段。

详细回执使用 `GET /v1/fdb/upload-receipts/SERIAL?pool=UUID&path=BASE64URL`，携带与上传状态相同的原身份头。SDK `FdbClient::upload_receipt(&prepared)` 和现有 CLI `fdb status DIRECTORY --details` 返回原提交的 namespace、文件 inode、逻辑版本、copy、卷/代数/扫描、真实 LTFS fileuid、条码、长度、SHA-256 及完整原属性；未确认返回202/None。该查询不读取当前同名路径、节点 head、当前放置或 owner。后续属性修改、覆盖、删除、同名重建均不改变原回执。

原属性在 S4 已观测后的准备事务中与真实收据原子登记，终结前核对其身份与属性引用。小属性另存 namespace-owned `@u` 子键，大属性复用不可变 M 对象，正常物化和批次整理不删除；随 namespace 清理。原请求窗口仍限制可查询期；缺失、截断或不匹配的已提交证据报错，不补造或从当前路径修复。详细属性读取预算8 MiB、JSON响应预算64 MiB；轻量状态和上传确认不依赖详细属性预算。该回执不伪造 Raft round 或物理写入轮次；FDB 文件写入使用同一完整原回执和本地日志，见下方挂载说明。


逻辑身份与执行许可分别校验：未绑定执行者的身份可以用于纯路径校验和结果查询，但不能获得写前预约或物理发布许可。准备与正文 PUT 仍要求当前 writer、Serving、路由、Raft/PR 守护及原资源条件；只读结果查询不放宽这些写入检查。

同卷原生写入组的每次设备命令校验使用一个新的 FDB 只读事务，在同一读版本核对活动路由、owner、机械任务屏障、池归属、回收子任务证明及每个原物理预约或升级收据。公共权限不再按组内对象重复开启事务；活动路由、卷所属驱动器、已发布池、池占用及独立机械屏障的点查尽可能在同一读版本并行，保留原有非 snapshot 读取与错误优先级。校验结果不跨命令缓存。曾观察到的原预约消失、任一物理身份改变或依赖不可核实时，设备守护立即锁定，后续命令不能继续。逐 CDB 的多数派许可、PR 校验和提交屏障保持不变；这项查询优化不合并严格串行请求的独立磁带提交。

普通逐驱动器单文件新归档（512 KiB LTFS 记录、非零长度、SHA-256）在写前预约事务中同时登记原正文范围。记录使用 namespace-owned 正文布局键 0x80 子类型 10，按卷、原请求代次及 operation 索引。它绑定原请求、批次、活动路由、卷写入代次、PR 键、已提交索引身份、LTFS 记录长度及预期起止块。同卷其他预约与该范围的创建事务互斥。仅原批次、原 owner、原范围的事务重试可以复用已登记记录。实际追加后以完整摘要、READ POSITION 实际末块及 extent 核对原范围，再在 FDB 升级收据事务核对原记录和当前执行资格。批次封存接管原预约或现行恢复协议结清原预约时原子删除范围记录。原范围记录尚未提供跨 CDB 的执行许可，逐 CDB FDB 及 PR 守护仍生效。

设备线程在追加前检查大小、SHA-256、配额、池/驱动策略、Serving、PR及FDB路由。只有原正文持久证明、目录发布和原回执全部完成才确认提交。接任重放已观察/封存批次，不重新追加已经确认的数据。T1/T2 收尾遵守已有显式恢复策略；不自动salvage、不截断或覆盖已确认文件。

## 查询与下载

```sh
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb stat /dir/file
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb children /dir --limit 100
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb list --prefix dir/ --max-keys 1000
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb list --delimiter / --continuation-token TOKEN
ltfsctl -e NODE:7401 --library SERIAL --pool POOL_UUID fdb get /dir/file output.bin
```

`stat`、`children`、`get`、`list` 都以显式池为作用域。children是目录直接子项，每页最多100；对象list默认/最多1000，支持0，按完整UTF-8键的字节字典序排序后截页。`delimiter=/` 将后代合并为CommonPrefixes，每个公共前缀占一个名额。支持prefix、start-after和绑定库/池/namespace/查询条件的续页token。跨页不保证同一快照。

对象列举合并导入目录与已发布Active文件；未确认意图不出现。内部目录分页有界，单页使用一个FDB读版本，不全量收集命名空间排序；巨大或稀疏查询触发资源/事务上限时返回失败。百万/亿级性能仍待验收。

下载要求普通文件及记录中的SHA-256或MD5。客户端流式写0600同目录暂存，限制长度并校验摘要，复查对象身份/版本/位置后才不覆盖发布。传输/校验失败清理暂存；不覆盖已有文件、符号链接或发布时并发创建的输出。发布后的目录fsync失败可能留下已经校验的完整输出，应检查本地结果。断线不跨连接续写半个文件。

## FDB 挂载

```sh
tape-fuse -e NODE:7401 --library SERIAL --pool POOL_UUID \
  --fdb-namespace NAMESPACE_UUID --cache-dir /path/to/private-cache /existing/mountpoint
```

`--fdb-namespace` 显式选择 FDB 模式，要求真实带库序列号及池 UUID，与本地设备模式互斥。挂载固定 namespace，不接受读取过程中切换到另一命名空间。省略 `--fdb-journal-dir` 时强制内核只读，支持目录、普通文件、原始时间/只读属性、二进制 xattr、原生符号链接和 mmap；所有修改均拒绝。使用 `cargo build --release -p tape-fuse` 单独构建，FDB 挂载经 HTTP 访问服务，无需链接 FDB SDK。读取正文仍需要具备读取许可的服务 owner，元数据查询可以没有 owner。

文件属性先获取轻量 stat 与有界原属性，只有 namespace、池、inode、逻辑版本及类型相同才组合；变化时返回 EAGAIN，不拼接另一个节点的属性。文件 stat 的 `generation` 是当前副本的原内容来源代数，元数据更新不会把它改成逻辑版本或最新 S4 代数。目录没有物理卷代数，`FileStat.generation` 为未知；缺少的代数、条码和 SHA-256 不作为虚拟 xattr 暴露，自定义同名属性不能伪造这些字段。MD5 文件按 MD5 校验，不伪装成 SHA-256。

目录读取按100条分页，再对每个子项点查身份与类型，并核对读取前后的父目录身份和版本；目前会在内存收集本次目录项，不承诺百万级目录性能。该目录接口与最多1000条的 S3 ListObjectsV2 分开。跨页排序、身份冲突、非 UTF-8 名称或不完整属性返回错误，不静默隐藏或补造内容。

历史版本使用隔离 FDB、SimLibrary 与实际本机内核挂载验证了目录、文件、链接、时间、二进制 xattr、mmap 和修改拒绝。此结果不代表真实磁带验收。指定专用持久化日志目录可启用下述文件、节点修改及[持久改名](fdb-rename.md#fuse-rename-持久改名)。

启用文件与节点修改时显式指定日志目录：

```sh
tape-fuse -e NODE:7401 --library SERIAL --pool POOL_UUID \
  --fdb-namespace NAMESPACE_UUID --fdb-journal-dir /path/to/fdb-journals \
  --cache-dir /path/to/private-cache /existing/mountpoint
```

日志根为专用 0700 目录；不存在时仅创建末级，父目录须存在。挂载在根目录上持有独占租约，拒绝并发复用、符号链接、开放给其他用户的目录、未知文件或不属于该库/池/namespace 的记录。所有本地记录先校验作用域，再逐个恢复原操作，内存与同时打开的描述符不随记录数增长；恢复失败时不启动挂载，保留日志和未确认正文。目录内当前保留已确认头与回执，启动成本随历史请求数增长，回执归档与历史 GC 仍待完成。

共享 `UploadState` 持有原 `UploadJournal`，跨 RPC 失败、关闭、重开与根目录同步沿用同一个 operation。首次准备前持久保存原条件和独立正文；创建绑定原父目录，覆盖绑定打开时完整原版本。请求尚未确认时，写入和截断返回 EBUSY，不改写该原操作正文。上传和摘要均读取已打开的缓存文件描述符，缓存路径被替换也不会上传外来文件。日志根或请求目录改名后仍按原描述符访问；不按旧路径重新选择合法但不同的请求。必需原记录缺失或损坏时失败关闭，不生成替代操作。

FDB 文件 `flush` 等待正文持久证明和 FDB 发布并取得完整原回执；`fsync` 成功同样表示本次内容已确认。回执持久化并校验后才释放日志中的独立正文，随后允许以已确认版本开始下一次覆盖。挂载根 `user.ltfs.sync` 确认已有写句柄及已关闭 pending 的原上传，不按当前路径哈希推断结果，也不额外追加 Full 检查点。启动恢复只使用保存的原请求；缓存丢失、进程崩溃、原路径同内容重建及回执丢失后均不重放已确认的追加。

历史版本已用隔离 FDB、模拟磁带和默认构建的真实内核 FUSE 验证创建、覆盖、随机写、截断为空、重新挂载、原版本与父目录冲突、丢回执、SIGKILL 测试挂载进程后的原操作恢复。此入口还支持 mkdir/rmdir、unlink、链接、时间/只读属性、xattr 和持久 rename，并按保存的原操作恢复。上述故障注入来自隔离 FDB/模拟介质；正常物理带库读写及客户端重挂结果见[FUSE 实测报告（存档索引）](research/physical-evidence-index.md#fuse-fdb-physical-20261104)。

## S3 对象接口

池清单来自 FDB Active 记录。按[物理库直辖池与逻辑库池的命名规则](s3.md#bucket-与-pool)投影 bucket，逻辑库池的名称还绑定逻辑库 UUID。

已实现基础读取：ListBuckets、HeadBucket、GetBucketLocation、ListObjects V1/V2、HEAD、GET、单个字节区间 Range、ETag和修改时间条件。S3键直接对应池内路径，不带内部池UUID前缀，不查询命名空间根目录原型数据。ETag标识namespace/inode/逻辑版本，不伪装MD5。完整 HEAD/GET 在 checksum-mode=ENABLED 时，优先返回上传时验证且与当前 SHA-256 内容摘要匹配的 CRC32；没有有效 CRC32 时返回已知 SHA-256。Range 不返回全对象 checksum。

HEAD/GET 返回真实 LTFS 修改时间的 Last-Modified；对象列举返回 LastModified。支持 If-Modified-Since 和 If-Unmodified-Since，按 HTTP 秒精度比较：If-Match 优先于 If-Unmodified-Since，If-None-Match 优先于 If-Modified-Since。无效日期忽略、重复条件头拒绝；条件结果在 Range 和读带之前判断。304 不携带正文长度，保留 ETag、已知修改时间和保存的缓存策略。未知修改时间不伪造，需要该时间作条件判断时返回503。

读取 `tapers.s3.headers` 中保存的 Content-Type、Content-Encoding、Content-Language、Content-Disposition、Cache-Control、Expires 和 x-amz-meta-*。投影最多128个响应头、编码后最多8 KiB，拒绝非法字段、头注入、大小写重复或超限；正文长度和 ETag 不能由该属性覆盖。CRC32 与其正文 SHA-256 绑定可保存在投影中，格式须为标准 Base64 的四字节和32字节；回读只在绑定匹配当前内容时使用 CRC32，不能用旧属性替代当前内容摘要。投影在属性发布前生成，以 namespace 和完整属性摘要索引，导入封口时与完整属性核验。它与属性对象一同保留至命名空间回收；HEAD/list只读取小投影，不加载大属性正文。S3成功响应的Cache-Control仅来自已保存对象投影，不透传内部下载暂存接口的默认no-store，HEAD/GET保持一致。投影缺失或损坏返回失败，不从旧格式或大属性正文恢复。开发数据库按当前模型重建。

需要转发时仅向配置的 S3 节点端口转发一次。整对象读取按[GET 的完成条件](s3.md#get-的完成条件)选择分块校验流式返回或整对象校验。最终核验失败时不得交付完整响应。HEAD、列举、条件失败、错池与非法范围不读带。只读 owner 拒绝修改；可写 owner 支持普通 PutObject、DeleteObject 及下述 RenameObject，全部使用 FDB 与受隔离的设备执行器，不进入旧 SQLite 写入队列。ListBuckets 的 CreationDate 使用池记录中的真实创建时间，以 UTC 毫秒精度返回，不使用占位日期。PutObject 支持创建/覆盖并替换对象元数据；DeleteObject 复用原版本条件的单节点 Unlink 持久任务，等待 LTFS 索引提交与 FDB 发布后返回204。PutObject 在 FDB 发布前完成定长正文和声明的 MD5/SHA-256/CRC32 核验，原正文持久证明和目录原子发布完成才返回200。原 S3 替换属性在追加前以 QU 子域记录绑定 namespace、epoch、operation 和原逻辑请求指纹，带独立完整性校验，损坏不回退重建；原始 NodeMeta、MD5 和 S3 响应头随实际 LTFS 属性及提交回执发布。与现有属性共同保留至 namespace 清理。所有写入受单次请求和缓冲预算限制，HTTP断开后已开始的原任务继续持有资源至结束。multipart、CopyObject、批量删除等其他高级操作仍明确拒绝，支持范围见 [S3接口](s3.md)。

协议依据：[ListObjectsV2](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html)、[GetObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html)、[HeadObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_HeadObject.html)。


### S3 RenameObject

受管上传依据卷标签和已准入正文长度选择 WRITE 方式。记录大小为 512 KiB 的文件按正文长度选择 2/4/8 MiB 的固定块 WRITE(6)，至少四个完整批次时选择对应大小，默认最大 8 MiB。最后一批可使用少于最大批次的完整记录，恢复变长模式并核对预期带位后写不足一条记录的尾部及索引。进入及退出块模式均核验设备响应。小文件、其他记录大小或明确确认设备仍处于变长模式的模式选择拒绝沿用逐记录写入。`TAPE_RS_WRITE_BATCH_MIB=2/4/8` 可固定最大批次，`=0` 可关闭。SG 句柄初始申请 1 MiB 内核预留缓冲，正文定位前在原句柄命令互斥下按选定最大批次申请扩容至最多 8 MiB 并回读容量，申请不足沿用 SG 间接分配。短传输、命令结果未知或块模式/带位无法确认时冻结原写入尝试，保留原任务与物理预约，接管核验后恢复，禁止重发可能已部分成功的 WRITE。记录边界及哈希覆盖保持原义，普通 PUT 的发布以原正文持久证明为依据，DP 索引按原欠账结清。SCSI 语义依据 [IBM LTO SCSI Reference GA32-0928-06 第 4.11 节](https://www.ibm.com/support/pages/system/files/inline-files/%5BAPPROVED%5D%20LTO%20SCSI%20Reference%20GA32-0928-06.pdf#page=78)。

同池多个普通写入成员在同一逐 CDB 读事务内共享无回收门禁、无多副本父池及池可写屏障的核验，每个成员仍独立核对其回收子身份和原物理尝试。无法取得普通池分类证据或存在特殊任务时使用原成员核验。共享证据不跨事务。

同一逐 CDB 读事务内，普通和副本写入共享归档原成员查找的结果，核对该目标池精确原请求、接受代次及取消状态，保留回收、pool、原预约和 owner 的独立保护。普通上传准备及滚动新成员的只读准入查询可重叠执行，全部检查成功后仍由原预约事务原子准入。固定正文专用任务守护计数与全组 FDB/PR 计数分别记录，首条 WRITE 的完整守护仍计入全组指标。

逐 CDB 写入守护仍读取新 FDB 事务并核实 PR。独立的 owner、机械/管理屏障、pool 归属及原任务/物理尝试查询在同一一致读版本中并行，全部满足才允许发令。每次最多处理八个并发组成员查询。8 MiB 及以上的普通固定块直传按[预读字节预算和供数情况](design/put-recovery-plan.md#流水线与背压)调整窗口，前一批写带时读取后续正文并生成原分块摘要。只有驱动器线程消费正文、发出 SCSI 命令和登记物理收据。预读未完成、中断或写入失败时关闭通道并结清线程，保留原预约及故障恢复证据。 固定块批次直接从输入填充页对齐的传输缓冲，成功 WRITE 后将同一个缓冲交给独立摘要线程，驱动器同时填充或写入下一缓冲。两块缓冲循环使用，按写带顺序计算 LTFS 哈希，进入变长尾块前等待摘要线程结清；异常结果冻结原尝试。写入守护计时分别记录整个批次的 FDB 核验与 PR 核验次数和耗时。

`--fdb-s3` 取代仅表示只读的旧开关，不保留别名。`--fdb-owner-writable` 下支持 `PUT /<bucket>/<key>?renameObject`，返回成功时为 `200` 空正文；只读 owner 返回405。现有 pool bucket、匿名和 path-style 规则保持，不要求 AWS 目录桶名称。这是本项目扩展，AWS 仅对 S3 Express One Zone 目录桶提供该操作。[AWS API](https://docs.aws.amazon.com/AmazonS3/latest/API/API_RenameObject.html)、[请求示例](https://docs.aws.amazon.com/AmazonS3/latest/userguide/directory-buckets-objects-rename.html)。

`x-amz-rename-source` 接受 URL 编码的源 key 或同 bucket 的 `bucket/key`，只解码一次；源与目标 key 最长1024个UTF-8字节。源与替换目标必须是普通对象，两端父目录须已存在；不改名目录、符号链接或跨 bucket 对象。支持源 `x-amz-rename-source-if-match/if-none-match/if-modified-since/if-unmodified-since` 和目标对应的四个 HTTP 条件；不满足返回412。ETag 条件优先于对应时间条件。重复头、无效日期、非空正文和未支持的重命名条件拒绝，不忽略后执行。

`x-amz-client-token` 为1至64个非空格可打印ASCII字符。首次核对源、目标与两端父目录完整身份后，FDB `@/namespace/QJ` 记录在准入前原子绑定 token、规范参数和不可变 rename 请求。并发首次请求只选出一个原请求；相同 token 更换参数返回 `400 IdempotencyParameterMismatch`。记录使用严格版本1编码；损坏时报错，不修补或另选操作。省略 token 时每次调用生成新身份；需要断线恢复的客户端必须保存并重用显式 token。

同 token 重试先读取原任务与独立两路径回执，不重新定位当前源路径、不重做条件判断。完成回执在没有当前 owner、原源路径已重建或目标后来改名时仍返回首次成功；首次记录中的 epoch、operation 与时间不变。超时返回504，不撤销原任务；使用同一 token 和参数继续。只有全部参与卷的 S4 与 FDB 命名空间发布均完成才返回200，不把排队或局部提交当成成功。

改名保留源数据 extent、摘要、用户元数据和 Last-Modified，不复制文件正文。FDB 的 opaque ETag 仍表示 inode 与逻辑版本，改名后会变化。跨卷可能需要装带和改写多个 LTFS 索引，不能承诺 AWS S3 Express 的毫秒级延迟。token 及终态保留随后续生命周期与 GC 策略处理，目前不自动删除。本功能的软件验证与真实带库实测分开记录。

## 当前交付边界

上述 FDB 入口统一采用首版池内模型。

- [节点修改与恢复](fdb-node-mutations.md)说明来源证明、准备与写入、删除屏障、回执及原请求日志。
- [多卷改名协议](fdb-rename.md)说明子树捕获、逐卷物理执行、全卷发布屏障与接管。多副本管理和 FUSE rename 共用持久改名入口。

现行功能的完成与验收状态以对应协议、源码及 [最新交接](../.scratch/ltfs-ha/handoff-to-codex.md) 的相关证据为准，不再以旧阶段性待办列表作为开发依据。在线纳管、池及介质生命周期、S3/VIP、任务历史、备份恢复和规模/外存能力分别核对其实际调用链与验证范围；未验证能力不得视为完成。真实磁带的写入/恢复验收与纯软件结果分开记录，单元测试与 Holo 结果均不能代替物理验收。

## 文件系统写入与验收顺序

`tape-fuse` 的 Backend 以不可克隆的共享 `UploadState` 持有原目标及日志；上传目标显式区分 `UploadTarget::Native` 与 `UploadTarget::Fdb`。FDB 创建在本地文件建立时固定 namespace 和直接父目录 UUID，覆盖在打开时固定完整原 FileVersion；截断前先核对已有缓存的来源版本。根 inode 保存挂载构造时的真实池根身份，根或父目录删除重建后返回 ESTALE，目录属性版本正常推进不更换目录身份。未确认缓存关闭后重开仍保留原目标，不用当前路径重新选择覆盖条件。

返回类型区分原生暂存结果与完整 `CommittedUpload`。FDB 不接受原生布尔确认，不按当前路径的相同摘要确认成功；完整回执还须匹配原条件、路径及本次字节，成功后保留真实 FDB 版本、LTFS 代数、条码和属性，并将下一次写入条件推进到已确认版本。显式指定 `--fdb-journal-dir` 时启用文件内容与节点修改及启动恢复；省略时继续强制只读。

验收依用户 2026-11-02 的要求：先完成既定 FDB 功能的完整调用链和软件验收，再分阶段真实带库验收（不以 CLI 小文件写入提前启动物理验收）。文件系统上传、节点修改及 rename 的现行接线见本节及 [FUSE rename 持久改名](fdb-rename.md#fuse-rename-持久改名)；S3、介质生命周期、历史/任务 GC、备份恢复的实际完成状态按对应协议、源码及最新交接记录核实。物理阶段按目录与读取、正常读写、失败恢复、owner 切换、生命周期及规模推进；软件回归、隔离 FDB 事务恢复、内核 FUSE 和 Holo 的验证结果均不能代替实带验收。历史阶段性计划见 Git 历史，不作为当前待办。

### FDB 挂载的节点修改

可写挂载支持 mkdir/rmdir、unlink、symlink、只读标记与访问/修改时间、用户 xattr 创建/替换/删除。节点修改前先完成本挂载同 inode 的未确认内容上传；从原 inode 或共享缓存的来源版本捕获完整条件，再读取并核对原父目录身份。父目录版本可正常推进，同名重建不能替换原父 inode。旧读句柄的版本不会被当前路径查询悄悄替换。

节点与文件请求共用独占的 0700 日志根。节点目录使用 `node-UUID`，未发布草稿使用 `.fdb-node-UUID`，文件使用 UUID 或 `.fdb-upload-UUID`；按明确名称选择各自 codec，不探测或降级兼容。启动先流式核对全部记录的 scope、必需头与本地回执，再按各自原操作恢复，保持内存与句柄使用有界。历史终态继续保留，回收尚待完成。

节点操作跨 RPC 持有 `NodeJournal`。日志位置在创建前固定，发布后 fsync 失败也不会生成新请求。结果未知时保留原请求并暂停后续命名空间操作；通过根目录 `user.ltfs.sync` 显式继续原操作，或卸载后从持久日志恢复。仍不满足原版本的草稿保留并拒绝恢复，不按当前路径重新规划。已确认拒绝/取消返回失败；成功后删除仅移除原 inode 的路径绑定，旧读句柄保留原内容。创建/属性结果刷新必须严格匹配原回执的完整 inode/version；当前同名新对象不能提供旧操作的属性，无法取得对应快照时返回 ESTALE。rename 使用下述[持久改名入口](fdb-rename.md#fuse-rename-持久改名)，保留双路径原条件、逐卷计划和原子发布。

<!-- 保留原改名章节的深链接。 -->
<a id="rename-原请求预检"></a>
<a id="rename-持久任务与池占用"></a>
<a id="改名后的原数据与当前元数据节点"></a>
<a id="rename-prepared-规范输入"></a>
<a id="rename-有界子树捕获"></a>
<a id="rename-可信持久清单"></a>
<a id="rename-清单的类型化读取"></a>
<a id="rename-按卷外存视图"></a>
<a id="rename-卷内有效-uid-引用防护"></a>
<a id="rename-完整物理来源核对"></a>
<a id="ee-别名移动后的属性修改"></a>
<a id="rename-按卷规范物理投影"></a>
<a id="rename-原按卷计划封存"></a>
<a id="rename-介质改写与原尝试-s4-组件"></a>
<a id="rename-原全局参与卷封口"></a>
<a id="rename-未武装原尝试与共享卷占用"></a>
<a id="rename-整组-writing-准入与原记录恢复"></a>
<a id="rename-原-s4-原子观察与独立历史"></a>
<a id="rename-未发生证明与逐卷关闭"></a>
<a id="rename-原闭卷上的新物理尝试"></a>
<a id="rename-全卷-s4-发布屏障"></a>
<a id="rename-最终原子发布与两路径回执"></a>
<a id="rename-逐卷执行与接任恢复组件"></a>
<a id="rename-原准备记录恢复与参与卷预览"></a>
<a id="owner-自动执行原多卷-rename"></a>
<a id="rename-文件系统-http-协议"></a>
<a id="rename-sdk-与双路径持久日志"></a>
<a id="rename-cli"></a>
<a id="fuse-rename-持久改名"></a>

### 多卷改名

原各阶段的协议与验收细节已移至[多卷改名](fdb-rename.md)。客户端见 [CLI](fdb-rename.md#rename-cli) 和 [FUSE](fdb-rename.md#fuse-rename-持久改名)。

## 停机宽限与 VIP 收尾

`ltfsd --shutdown-grace-s` 默认 300 秒，当前物理部署显式设置 600 秒。这是等待在途设备任务、目录后台任务和 VIP 收尾的总上限；正常条件满足后会提前退出，与各条 SCSI 命令的超时分别配置。

有 Leader 时，节点仍等待 VIP 释放记录提交。无 Leader 时，只有设备执行线程全部结束、目录任务完成，且本机网络线程已删除 VIP 并回读确认不存在，才允许提前退出；确认必须匹配当前节点、执行轮次和 token。没有确认、旧 token 或其他节点的确认均不能放行。此路径保留未提交的 Raft 占用记录，不会伪造共识释放或允许其他节点凭超时接管；恢复集群时原持有节点会重新报告撤址。

单节点及多库实际 Raft 循环已覆盖无多数派退出与未确认状态保留；新版物理停机耗时仍待现场验收，不能将软件回归耗时当成带库实测。

### IBM EE 初始化与其他恢复方式

真实 IBM 带库上 EE 1.3.4 已完成四查询、普通 LTFS 导入、`-P`、`-R`、重名 `_1`、正文 SHA 读回、默认 reconcile 与 validate 的调用跟踪；用户提供的 `ee.md` 主要摘自 [IBM EE 1.4.0 命令行参考](https://www.ibm.com/docs/en/storage-archive-ee/1.4.0?topic=command-line-reference)，两种版本的差异独立记录。四查询成功窗口内前台及 MMM/MD/LE 全线程未发物理 SG_IO；显式 rescan 发出库存查询，不能据此视作已读取每卷 index。

初始化 `CLUSTER` / `ADD_CTRL_NODE` 建立配置和资源关系。库存发现、LE 读取 index/cache、EE 建立 GPFS stubs 是三个步骤；初始化与 rescan 不会自动重建用户文件目录。`tape import` 是本次已实测的外部 LTFS 目录导入入口，普通 LTFS 转为 EE 布局时会写 index/MAM。SOBAR 可从事先保存的 GPFS image 和 EE 配置恢复 stubs；`tape online`、迁池仅恢复已有映射的访问，reconcile/validate 不重建丢失的 stubs。SOBAR、online 与迁池未在本轮实测。

详细文档来源、真实命令结果及限制见 [EE index 导入研究（存档索引）](research/physical-evidence-index.md#ee-index-import-model-20261103)。Holo 结果不作为真实带库验收。


## 已分配磁带的索引刷新

`tape import` 与规范 HTTP import 管理端点同时支持首次接入和原卷刷新。已分配条码只能在原 Library/Pool 内刷新，持久核对原 UUID、assignment、ready/source 与活动索引；同代异源和旧代数拒绝。目录前缀是首次路径投影，不是磁带写入路由。刷新保留 UID/源路径映射，兼顾首次导入前缀、后续本项目追加和 EE 外部写入，避免重复前缀。

池屏障内逐页捕获旧引用和历史 UID，逐项保存精确旧值以便取消/错误回滚。该卷当前文件更新、新文件加入、缺失当前文件退休，已有共享目录保留；另一卷较新 head 及已删除文件的旧 UID 不复活。被取代 UID 的抑制标记属于新扫描，后续重复刷新仍有效。最终事务发布新来源/扫描基线，保留 assignment 与不可变历史，清理任务暂存；旧任务重放不触设备。新扫描成为后续正常写入的活动基线。

软件验证包含真实隔离 FDB 的多页接任/回滚/换卷与回退拒绝，以及真实 HTTP/CLI + Sim 的外部写入、原卷刷新、继续追加、跨磁带覆盖后重复刷新与删除后刷新。真实 EE/FUSE/S3 磁带内容验收结果见[现场报告（存档索引）](research/physical-evidence-index.md#fuse-s3-ee-physical-20261104)，进行中的项目不视为已通过。


2026-11-04 验收时，FUSE 私有缓存允许已导入 EE 普通文件的 digest 为 null。当时要求固定命名空间、完整传输长度、读取前后同一 inode/version/placement，已登记摘要存在时严格核验，不把损坏或未知算法当成缺失摘要。无带内摘要时没有正文摘要证明，保留 null。显式校验导出 fdb get 仍拒绝无摘要，不伪造 SHA。真实 EE 新文件通过独立数据源 SHA 对照的验收见[历史报告（存档索引）](research/physical-evidence-index.md#fuse-s3-ee-physical-20261104)。

当前受管读带须按 [ADR 0006](adr/0006-managed-tape-read-layout-admission.md) 核验 FDB 已发布的正文布局和摘要。客户端私有缓存的兼容行为不放宽读带准入条件。

磁带后台监控由当前 Library owner 串行执行，约 30 秒更新库存，采样已核验的装载介质；监控快照、告警历史和永久 I/O 故障也保存到 FDB，不落本地 SQLite。记录按 namespace/library/barcode 隔离，写入要求当前 owner epoch，CLI/HTTP 共用投影。库存失败不覆盖旧快照，索引验证不会清除永久故障；详细采集边界、状态及容量单位见 [磁带监控](management-model.md#磁带监控)。

监控运行时不依赖 IBM EE/LE：不调用其 CLI、HTTP/REST 或私有接口，也不读取其缓存作为监控来源。设备数据由 tape-rs 自身 SCSI/SG_IO 采集后写入 FDB；EE 仅供调研参考。
