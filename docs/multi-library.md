# ltfsd 多带库与统一 HTTP 入口

一个 `ltfsd` 节点使用一份 `raft.db` 和一组 Raft 成员。FDB 保存受管清单、设备范围和业务目录。机械手及每台驱动器独立取得执行权，单个设备失去通路时可由其他具备路径的节点接管。池、条码和目录在库内隔离。启动参数见 [FoundationDB 运行模式](foundationdb.md#运行模式)。

## 在线发现与纳管

服务可在 0 台受管带库时启动。在运行中的集群执行 `ltfsctl library discover` 查看未受管候选、节点可见性、FC 路径和 PR 占用。管理员通过 `ltfsctl library onboard SERIAL` 显式提交，使用 `ltfsctl library onboard-status` 查询原回执。完整命令见[在线纳管物理带库](foundationdb.md#在线纳管物理带库)。

带库以机械手 VPD 序列号标识，驱动器归属通过机械手 DVCID 核对。FDB 在同一个事务登记整库及其路由，共享 Raft 分发设备范围，节点在线挂载执行器。首次库存完整且设备就绪后，库进入 `online`，管理员即可划分逻辑带库与池。已受管库的移除、换驱和增减驱不在该接口范围。

## 固定 VIP

继续使用原 `--http-vip`、`--http-vip-interface`、`--client-listen`、`--client-port`。VIP 入口独立获得同一 Raft 集群的多数派许可，只要求入口网络资格，不依赖某个带库的 FC 通路或是否已有可写磁带。各节点 HTTP 端口须能相互访问。

客户端始终访问同一个地址，例如 `http://10.131.7.219:17821`。入口把数据请求转到目标库当前 owner，把管理写请求转到控制 Leader；管理查询可由入口的已应用状态回答。用户选择库和资源，不需要选择节点。接管期间仍可能返回明确暂态 503。

每个请求最多转发一次；owner/Leader 在转发途中变化时不会继续跨节点转发。连接建立失败是暂态；请求开始发送后连接中断返回 504 `indeterminate`，不会自动重发写请求。调用方应查询文件或管理任务状态确认结果。原 VIP 的有限地址寿命和严格撤址确认协议继续适用，超时本身不授权强制抢占 VIP。

## HTTP 路径

| 路径 | 作用 |
| --- | --- |
| `GET /admin/libraries`、`GET /cluster` | 列出带库序列号（id 与 changer_serial 同值）、各库 owner、就绪状态；同时给出入口与 VIP 信息 |
| `GET /readyz` | 当前节点的带库服务就绪状态，可用 `?library=SERIAL` 查询单库 |
| `GET /admin/libraries/discover` | 跨节点只读发现候选带库 |
| `PUT /admin/libraries/onboard/{operation}` | 显式提交或接续整库纳管 |
| `GET /admin/libraries/onboard/{operation}` | 查询原操作的进度和回执 |
| `/libraries/<serial>/admin/...` | 该库的管理接口，沿用原接口语义 |
| `/libraries/<serial>/files/<path>` | 该库的上传、读取、删除 |
| `/libraries/<serial>/stat/<path>`、`/libraries/<serial>/list` | 该库的文件查询 |
| `/libraries/<serial>/tasks/<task>` | 该库的文件任务 |
| `GET /admin/libraries/<serial>` | 单库详情 |
| `/admin/libraries/<serial>/tapes/...`、`/admin/libraries/<serial>/pools/...` | 对应库内管理路径的别名 |
| `POST /admin/libraries/<serial>/rescan` | 对应库的显式库存刷新 |

原 `/files`、`/admin/tapes`、`/admin/pools` 等路径映射到默认库，保留原单库入口。非默认库的客户端应始终保留 `/libraries/<serial>` 前缀。容量、状态、清洗带识别和管理任务均在库内隔离。

快照包含全部分库控制状态；目录以 1 MiB 分片打包到一个 SQLite 快照文件。各库目录覆盖同一个全局日志索引，接收方验证库集合、分片序号和目录索引后安装，再按日志补齐。目录尚未同步或领先于本地控制日志时禁止获得执行许可。

## 验证记录

纯软件集群测试覆盖：同节点持有两个库、分散持有、经固定入口转发读写、相同条码/池名/UUID/路径隔离、单库失去通路不影响另一库、目录快照打包恢复、旧快照默认库映射和 VIP 占用保留、转发写入断连返回结果未定。

历史版本的真实硬件验收记录保存在 `.scratch/ltfs-ha/probes/results/`；模拟器结果不代表物理验收通过。

2026-10-21 已完成双物理库与固定 VIP 数据面、真实节点目录快照及旧 VIP 迁移保护验收，详见[现场验收记录](multi-library-physical-acceptance-20261021.md)。HTTP 转发启用现有 Hyper 的 client 特性，锁文件新增其 want/try-lock 两个传递依赖；不需要额外代理进程。


## FUSE 与命令行选库

两个客户端都支持 `--library <真实 changer 序列号>`，所有文件、目录、任务和管理请求自动携带 `/libraries/<serial>` 前缀；省略时使用默认库。未知序列号返回 404，不回退到其他库。入口提示不会改变客户端已经选定的库。

```bash
mkdir -p /mnt/tape/55L3A78011W9LL01 /mnt/tape/55L3A7802K19LL01
# 以下两个挂载进程分别在前台运行。
tape-fuse -e 10.131.7.219:17821 --library 55L3A78011W9LL01 \
  --cache-dir /var/tmp/tape-cache/55L3A78011W9LL01 /mnt/tape/55L3A78011W9LL01
tape-fuse -e 10.131.7.219:17821 --library 55L3A7802K19LL01 \
  --cache-dir /var/tmp/tape-cache/55L3A7802K19LL01 /mnt/tape/55L3A7802K19LL01

ltfsctl -e 10.131.7.219:17821 --library 55L3A78011W9LL01 put ./archive.bin /archive.bin
curl -i --upload-file ./archive.bin \
  'http://10.131.7.219:17821/libraries/55L3A7802K19LL01/files/archive.bin?wait=1'
```

FUSE `close` 仍只确认暂存；应用须在关闭文件前调用 `fsync` 确认落带。`--library` 只用于远程集群模式，与直接打开设备的 `--library-changer` 互斥。挂载点名称可以自行选择，但目标始终由参数中的真实序列号决定。

序列号唯一身份、两个真实内核 FUSE 挂载及双物理库读写已经完成[本轮现场验收](library-serial-physical-acceptance-20261021.md)。前一份多库报告中的 l8/l9 是历史版本事实，不代表当前接口仍支持别名。

`ltfsctl` 的管理子命令使用同一固定入口和 `--library` 选择库。`library rescan`、`drive up/down/role`、`pool set/delete`、`tape offline/online/blacklist/clear-blacklist/validate/objects`、`task cancel/clearhistory --yes` 调用对应 HTTP 管理路由；设备操作返回任务号，须再用 `task show <ID>` 查询终态。`tape objects` 查询 EE 保存对象，不是普通文件列表。`admin` 子命令仍可显式调用尚未列为具名命令的管理路由。三节点隔离候选已验证 B 库的 rescan、保留驱动 up/down/role、空池属性、上述磁带策略/校验/对账/对象查询与旧文件读回；其余命令和正式服务部署范围见[差距进展](multi-library-gap-progress-20261022.md)。

驱动 `up/down/role` 只接受当前 owner 轮次经 `library rescan` 观测到的真实驱动序列号；旧库存和未列出的序列号都会拒绝，避免替换驱动后把策略写给不存在的设备。

`ltfsctl copy` 已在 [同节点 owner 的 A→B 试验](multi-library-cross-copy-physical-20261022.md)与[分散 owner 的 A→B 试验](multi-library-split-owner-copy-physical-20261022.md)中将 A 库的普通文件显式复制到 B 库，并在独立冷挂后从 B 磁带读回。源和目标仍是分库目录中的两个文件；当前没有全局副本集合、自动同步或物理迁池事务。
