# ltfsd 完整参数参考

集群服务进程。用法说明见[命令行参考手册](../cli-reference.md)。

本页由 `tools/generate-cli-reference.py` 从实际构建产物递归采集 `--help` 生成，不表示所有服务模式均支持所有命令，也不表示列出的操作均已完成硬件验收。可选命令随构建特性变化，下面的帮助为本次构建内容。

构建产物 SHA256：`358432b4d3c00384b9b40c2133ed1078de38d3ee9443d4a748cf5def55f9bac7`。共 1 个帮助入口。

## 目录

- [ltfsd](#ltfsd)

## ltfsd

```text
磁带库高可用守护进程：Raft 控制面、设备隔离与 FDB 业务服务

Usage: ltfsd [OPTIONS] --id <ID> --listen <LISTEN> --data-dir <DATA_DIR>

Options:
      --id <ID>
          本节点编号（1..=255，同时写进预留键）
      --listen <LISTEN>
          节点间通信的监听地址
      --peer <ID=ADDR>
          全部成员，形如 1=10.10.2.71:7400，包含本节点，重复给出
      --data-dir <DATA_DIR>
          控制存储与状态文件所在目录
      --fdb-cluster-file <PATH>
          FDB 集群连接文件；服务启动与目录初始化均需要
      --verify-library-release-offline <SERIAL>
          全体执行器停机且原命令排空后，核验现有逐驱动器交还操作
      --verify-library-acquire-offline <SERIAL>
          停止所有设备访问并排空命令后，核验逐驱动器原加载的空 PR 状态
      --verify-acquire-operation <UUID>
          已发起且结果未知的原加载操作 UUID
      --confirm-acquire-commands-drained
          确认全部执行器和外部应用已停机，设备上的原命令已经排空
      --offline-sg-path <PATH>
          离线核验时允许实时查询这些 /dev/sgN 路径的身份，路径可重复指定
      --offline-sg-exclude-path <PATH>
          离线核验时授权用 INQUIRY 确认这些 /dev/sgN 路径属于范围外设备
      --handoff-namespace <HANDOFF_NAMESPACE>
          原交还或加载所属的 FDB namespace
      --verify-release-operation <UUID>
          已发起且待核验的原交还操作 UUID
      --confirm-release-commands-drained
          确认所有设备访问已停止，且原命令均已结清
      --apply-shared-ie-layout-offline <SERIAL>
          在原整库交还完成并排空设备命令后，核验并发布原共享 I/E 布局申请
      --shared-ie-layout-operation <UUID>
          可信网关受理的原共享 I/E 布局申请 UUID
      --shared-ie-layout-authorization <FILE>
          可信网关的 JSON 配置，用于核对管理域和原操作者当前权限
      --confirm-layout-commands-drained
          确认所有设备访问已停止，原命令已排空，发布前保持离线
      --activate-logical-library-offline <SERIAL>
          已登记设备范围的物理库在完成整库交还后预览逻辑库离线启用
      --logical-library-namespace <UUID>
          首次启用的当前 FDB namespace
      --logical-library-operation <UUID>
          首次启用的原操作 UUID，同时用作默认逻辑带库 UUID
      --logical-library-release <UUID>
          已完成的原交还操作 UUID
      --commit-logical-library-plan <SHA256>
          确认提交刚预览的计划，传入原 plan_sha256
      --fdb-control-only
          显式无业务控制副本：只观察原 Frozen 空目录，永不打开设备或暂存区
      --control-binding <FILE>
          该节点原链、Frozen 目录与 FDB 原路由的不可变绑定 JSON
      --fdb-metadata-readonly
          只读 FDB 目录元数据入口
      --fdb-owner-readonly
          逐驱动器只读文件服务及池运维，按需装卸磁带
      --fdb-owner-writable
          逐驱动器读写服务，向已归属卷提交上传并恢复原批次
      --shared-ie-gateway-config <FILE>
          共享 I/E 可信 Unix 网关的 JSON 配置
      --fdb-s3
          在独立 S3 端口提供 FDB 对象访问；写操作要求可写 owner，可共用受管理 VIP
      --fdb-read-index-mib <FDB_READ_INDEX_MIB>
          FDB owner 每库索引核验临时库上限（MiB；默认 131072）
      --fdb-read-cache-mib <FDB_READ_CACHE_MIB>
          FDB owner 每库 extent 缓存总预算（MiB；默认 131072）
      --fdb-read-spool-mib <FDB_READ_SPOOL_MIB>
          FDB owner 单文件上传/下载暂存上限（MiB；默认 131072）
      --fdb-read-headroom-mib <FDB_READ_HEADROOM_MIB>
          FDB owner 本地读取预留文件系统余量（MiB；默认 1024，可为 0）
      --changer-serial <CHANGER_SERIAL>
          仅元数据模式可用，查询单个真实带库的 FDB 路由
      --batch-mib <BATCH_MIB>
          合批：队列累计字节数达到即提交（MiB） [default: 8192]
      --batch-files <BATCH_FILES>
          合批：队列累计文件数达到即提交 [default: 20000]
      --batch-idle-ms <BATCH_IDLE_MS>
          合批：这么久没有新的上传完成即提交（毫秒） [default: 2000]
      --batch-max-wait-ms <BATCH_MAX_WAIT_MS>
          固定分页合批的到达时间跨度上限（毫秒）。达到上限即分组，0 表示单文件提交 [default: 60000]
      --client-listen <CLIENT_LISTEN>
          客户端接口（HTTP）的监听地址。不给则不开
      --s3-listen <S3_LISTEN>
          匿名 S3 HTTP 监听地址（path-style）；须启用 FDB owner 与 --fdb-s3
      --s3-max-inflight <S3_MAX_INFLIGHT>
          本节点 S3 在途请求上限（1 到 256，默认 8）
      --config <PATH>
          节点动态配置文件，每秒检查一次，支持 s3-max-inflight
      --s3-port <S3_PORT>
          各节点 S3 端口，主机取自 --peer；须与各节点 --s3-listen 的端口一致 [default: 7402]
      --http-vip <HTTP_VIP>
          同子网 HTTP IPv4 VIP：单库跟随设备 owner，多库跟随统一入口；不给则不管理地址
      --http-vip-interface <HTTP_VIP_INTERFACE>
          HTTP VIP 所在以太网接口，各节点可不同（最多 13 字节）
      --client-port <CLIENT_PORT>
          各节点客户端接口的端口，用来在 503 里给出 Leader 地址（主机取自 --peer） [default: 7401]
      --tick-ms <TICK_MS>
          Raft 逻辑时钟周期（毫秒） [default: 100]
      --execution-permit-ms <EXECUTION_PERMIT_MS>
          多数派执行许可时限（毫秒），不改变磁带命令超时 [default: 6000]
      --snapshot-entries <SNAPSHOT_ENTRIES>
          日志压缩：距上次快照累积这么多条目即做一次快照 [default: 2000]
      --snapshot-mib <SNAPSHOT_MIB>
          日志压缩：距上次快照累积这么多字节即做一次快照（MiB） [default: 256]
      --shutdown-grace-s <SHUTDOWN_GRACE_S>
          收到 SIGTERM/SIGINT 后最多等多久让执行线程落带、退带、释放预留（秒） [default: 300]
  -h, --help
          Print help
```
