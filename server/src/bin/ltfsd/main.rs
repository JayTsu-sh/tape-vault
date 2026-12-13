//! ltfsd：三节点 Raft 控制面、设备隔离与 FDB 业务服务。

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::Parser;
use sha2::{Digest, Sha256};
use tape_rs::daemon::executor::{self, SgProvider};
use tape_rs::daemon::file_service::{BatchPolicy, FileService};
use tape_rs::daemon::net::{NodeInput, TcpNet};
use tape_rs::daemon::node::{CoordinationConfig, NodeConfig, RaftNodeStatus};
use tape_rs::daemon::raft_store::RaftStore;
use tape_rs::daemon::runtime::RuntimeContext;
use tape_rs::daemon::vip::{HttpVip, VipConfig};

mod libraries;
use libraries::{ControlOnlyMode, DriveService, LibraryMode, run_libraries};

#[derive(Parser)]
#[command(
    name = "ltfsd",
    about = "磁带库高可用守护进程：Raft 控制面、设备隔离与 FDB 业务服务",
    group(clap::ArgGroup::new("s3_access_mode").multiple(true))
)]
struct Args {
    /// 本节点编号（1..=255，同时写进预留键）
    #[arg(long)]
    id: u8,
    /// 节点间通信的监听地址
    #[arg(long)]
    listen: String,
    /// 全部成员，形如 1=10.10.2.71:7400，包含本节点，重复给出
    #[arg(long = "peer", value_name = "ID=ADDR")]
    peers: Vec<String>,
    /// 控制存储与状态文件所在目录
    #[arg(long)]
    data_dir: PathBuf,
    /// FDB 集群连接文件；服务启动与目录初始化均需要
    #[arg(long, value_name = "PATH")]
    fdb_cluster_file: Option<PathBuf>,
    /// 全体执行器停机且原命令排空后，核验现有逐驱动器交还操作
    #[arg(long, group = "verify_library_handoff_offline", value_name = "SERIAL", requires_all = ["fdb_cluster_file", "libraries_config", "handoff_namespace", "verify_release_operation"],
        conflicts_with_all = ["fdb_control_only", "fdb_metadata_readonly", "fdb_owner_mode", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    verify_library_release_offline: Option<String>,
    /// 停止所有设备访问并排空命令后，核验逐驱动器原加载的空 PR 状态
    #[arg(long, group = "verify_library_handoff_offline", value_name = "SERIAL", requires_all = ["fdb_cluster_file", "libraries_config", "handoff_namespace", "verify_acquire_operation", "confirm_acquire_commands_drained"],
        conflicts_with_all = ["verify_library_release_offline", "activate_logical_library_offline", "fdb_control_only", "fdb_metadata_readonly", "fdb_owner_mode", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    verify_library_acquire_offline: Option<String>,
    /// 已发起且结果未知的原加载操作 UUID
    #[arg(long, requires = "verify_library_acquire_offline", value_name = "UUID")]
    verify_acquire_operation: Option<uuid::Uuid>,
    /// 确认全部执行器和外部应用已停机，设备上的原命令已经排空
    #[arg(long, requires = "verify_library_acquire_offline")]
    confirm_acquire_commands_drained: bool,
    /// 原交还或加载所属的 FDB namespace
    #[arg(long, requires = "verify_library_handoff_offline")]
    handoff_namespace: Option<uuid::Uuid>,
    /// 已发起且待核验的原交还操作 UUID
    #[arg(long, requires = "verify_library_release_offline", value_name = "UUID")]
    verify_release_operation: Option<uuid::Uuid>,
    /// 在原整库交还完成并排空设备命令后，核验并发布原共享 I/E 布局申请
    #[arg(long, group = "verify_library_handoff_offline", value_name = "SERIAL",
        requires_all = ["fdb_cluster_file", "libraries_config", "handoff_namespace", "shared_ie_layout_operation", "shared_ie_layout_authorization", "confirm_layout_commands_drained"],
        conflicts_with_all = ["activate_logical_library_offline", "fdb_control_only", "fdb_metadata_readonly", "fdb_owner_mode", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    apply_shared_ie_layout_offline: Option<String>,
    /// 可信网关受理的原共享 I/E 布局申请 UUID
    #[arg(long, requires = "apply_shared_ie_layout_offline", value_name = "UUID")]
    shared_ie_layout_operation: Option<uuid::Uuid>,
    /// 可信网关的 JSON 配置，用于核对管理域和原操作者当前权限
    #[arg(long, requires = "apply_shared_ie_layout_offline", value_name = "FILE")]
    shared_ie_layout_authorization: Option<PathBuf>,
    /// 确认所有设备访问已停止，原命令已排空，发布前保持离线
    #[arg(long, requires = "apply_shared_ie_layout_offline")]
    confirm_layout_commands_drained: bool,
    /// 已完成整库交还并停止所有成员后，预览现有 pool 的离线迁移
    #[arg(long, value_name = "SERIAL", requires_all = ["fdb_cluster_file", "libraries_config", "logical_library_namespace", "logical_library_operation", "logical_library_release"],
        conflicts_with_all = ["verify_library_release_offline", "fdb_control_only", "fdb_metadata_readonly", "fdb_owner_mode", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    activate_logical_library_offline: Option<String>,
    /// 首次启用的当前 FDB namespace
    #[arg(
        long,
        requires = "activate_logical_library_offline",
        value_name = "UUID"
    )]
    logical_library_namespace: Option<uuid::Uuid>,
    /// 首次启用的原操作 UUID，同时用作默认逻辑带库 UUID
    #[arg(
        long,
        requires = "activate_logical_library_offline",
        value_name = "UUID"
    )]
    logical_library_operation: Option<uuid::Uuid>,
    /// 已完成的原交还操作 UUID
    #[arg(
        long,
        requires = "activate_logical_library_offline",
        value_name = "UUID"
    )]
    logical_library_release: Option<uuid::Uuid>,
    /// 确认提交刚预览的计划，传入原 plan_sha256
    #[arg(
        long,
        requires = "activate_logical_library_offline",
        value_name = "SHA256"
    )]
    commit_logical_library_plan: Option<String>,
    /// 显式无业务控制副本：只观察原 Frozen 空目录，永不打开设备或暂存区
    #[arg(long, requires_all = ["fdb_cluster_file", "libraries_config", "control_binding"],
        conflicts_with_all = ["fdb_metadata_readonly", "fdb_owner_readonly", "fdb_owner_writable", "fdb_s3", "s3_listen", "http_vip", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    fdb_control_only: bool,
    /// 该节点原链、Frozen 目录与 FDB 原路由的不可变绑定 JSON
    #[arg(long, requires = "fdb_control_only", value_name = "FILE")]
    control_binding: Option<PathBuf>,
    /// 只读 FDB 目录元数据入口
    #[arg(
        long,
        requires_all = ["fdb_cluster_file", "client_listen"],
        conflicts_with_all = [
            "http_vip",
            "expand_libraries_offline",
            "replace_drive_offline",
            "remove_drive_offline"
        ]
    )]
    fdb_metadata_readonly: bool,
    /// 逐驱动器只读文件服务及池运维，按需装卸磁带
    #[arg(
        long,
        group = "fdb_owner_mode",
        requires_all = ["fdb_cluster_file", "client_listen", "libraries_config"],
        conflicts_with_all = [
            "fdb_metadata_readonly",
            "expand_libraries_offline",
            "replace_drive_offline",
            "remove_drive_offline"
        ]
    )]
    fdb_owner_readonly: bool,
    /// 逐驱动器读写服务，向已归属卷提交上传并恢复原批次
    #[arg(long, group = "fdb_owner_mode", requires_all = ["fdb_cluster_file", "client_listen", "libraries_config"],
        conflicts_with_all = ["fdb_metadata_readonly", "fdb_owner_readonly", "expand_libraries_offline", "replace_drive_offline", "remove_drive_offline"])]
    fdb_owner_writable: bool,
    /// 共享 I/E 可信 Unix 网关的 JSON 配置
    #[arg(long, value_name = "FILE", requires = "fdb_owner_writable")]
    shared_ie_gateway_config: Option<PathBuf>,
    /// 在独立 S3 端口提供 FDB 对象访问；写操作要求可写 owner，可共用受管理 VIP
    #[arg(long, group = "s3_access_mode", requires_all = ["s3_listen", "fdb_owner_mode"])]
    fdb_s3: bool,
    /// FDB owner 每库索引核验临时库上限（MiB；默认 131072）
    #[arg(long, requires = "fdb_owner_mode", value_parser = clap::value_parser!(u64).range(1..=8796093022207))]
    fdb_read_index_mib: Option<u64>,
    /// FDB owner 每库 extent 缓存总预算（MiB；默认 131072）
    #[arg(long, requires = "fdb_owner_mode", value_parser = clap::value_parser!(u64).range(1..=8796093022207))]
    fdb_read_cache_mib: Option<u64>,
    /// FDB owner 单文件上传/下载暂存上限（MiB；默认 131072）
    #[arg(long, requires = "fdb_owner_mode", value_parser = clap::value_parser!(u64).range(1..=8796093022207))]
    fdb_read_spool_mib: Option<u64>,
    /// FDB owner 本地读取预留文件系统余量（MiB；默认 1024，可为 0）
    #[arg(long, requires = "fdb_owner_mode", value_parser = clap::value_parser!(u64).range(..=8796093022207))]
    fdb_read_headroom_mib: Option<u64>,
    /// 带库 JSON 配置（default_library、libraries）；空库初始化使用同一配置
    #[arg(long, conflicts_with = "changer_serial")]
    libraries_config: Option<PathBuf>,
    /// 全集群停机后逐节点执行，将新带库写入本地 Raft 配置记录后退出
    #[arg(long, alias = "add-libraries-offline", requires_all = ["libraries_config", "fdb_cluster_file"])]
    expand_libraries_offline: bool,
    /// 记录原离线换驱参数，格式 OLD=NEW；活动设备变更需要 FDB 身份迁移
    #[arg(
        long,
        value_name = "OLD=NEW",
        requires_all = ["libraries_config", "fdb_cluster_file"],
        conflicts_with_all = ["expand_libraries_offline", "remove_drive_offline"]
    )]
    replace_drive_offline: Option<String>,
    /// 记录原离线退役参数，使用真实 VPD 序列号；活动设备变更需要 FDB 身份迁移
    #[arg(
        long,
        value_name = "SERIAL",
        requires_all = ["libraries_config", "fdb_cluster_file"],
        conflicts_with = "expand_libraries_offline"
    )]
    remove_drive_offline: Option<String>,
    /// 仅元数据模式可用，查询单个真实带库的 FDB 路由
    #[arg(long, requires = "fdb_metadata_readonly")]
    changer_serial: Option<String>,
    /// 合批：队列累计字节数达到即提交（MiB）
    #[arg(long, default_value_t = 8192)]
    batch_mib: u64,
    /// 合批：队列累计文件数达到即提交
    #[arg(long, default_value_t = 20_000)]
    batch_files: usize,
    /// 合批：这么久没有新的上传完成即提交（毫秒）
    #[arg(long, default_value_t = 2000)]
    batch_idle_ms: u64,
    /// 合批：队列里最早的文件最多等这么久（毫秒）。带 wait 的上传的延迟上界
    #[arg(long, default_value_t = 60_000)]
    batch_max_wait_ms: u64,
    /// 客户端接口（HTTP）的监听地址。不给则不开
    #[arg(long)]
    client_listen: Option<String>,
    /// 匿名 S3 HTTP 监听地址（path-style）；须启用 FDB owner 与 --fdb-s3
    #[arg(long, requires_all = ["client_listen", "s3_access_mode"])]
    #[arg(requires = "fdb_s3")]
    s3_listen: Option<String>,
    /// 各节点 S3 端口，主机取自 --peer；须与各节点 --s3-listen 的端口一致
    #[arg(long, default_value_t = 7402)]
    s3_port: u16,
    /// 同子网 HTTP IPv4 VIP：单库跟随设备 owner，多库跟随统一入口；不给则不管理地址
    #[arg(long, group = "s3_access_mode", requires_all = ["http_vip_interface", "client_listen"])]
    http_vip: Option<Ipv4Addr>,
    /// HTTP VIP 所在以太网接口，各节点可不同（最多 13 字节）
    #[arg(long, requires = "http_vip")]
    http_vip_interface: Option<String>,
    /// 各节点客户端接口的端口，用来在 503 里给出 Leader 地址（主机取自 --peer）
    #[arg(long, default_value_t = 7401)]
    client_port: u16,
    /// Raft 逻辑时钟周期（毫秒）
    #[arg(long, default_value_t = 100)]
    tick_ms: u64,
    /// 多数派执行许可时限（毫秒），不改变磁带命令超时
    #[arg(long, default_value_t = 6000, value_parser = clap::value_parser!(u64).range(1000..))]
    execution_permit_ms: u64,
    /// 日志压缩：距上次快照累积这么多条目即做一次快照
    #[arg(long, default_value_t = 2000)]
    snapshot_entries: u64,
    /// 日志压缩：距上次快照累积这么多字节即做一次快照（MiB）
    #[arg(long, default_value_t = 256)]
    snapshot_mib: u64,
    /// 收到 SIGTERM/SIGINT 后最多等多久让执行线程落带、退带、释放预留（秒）
    #[arg(long, default_value_t = 300)]
    shutdown_grace_s: u64,
}

/// SIGTERM/SIGINT 只置一个标志——信号处理函数里能做的事很少，发通道不在其中。
/// 再来一次信号就直接退出，好让"按两次 Ctrl-C"可以放弃等待。
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_stop_signal(_: nix::libc::c_int) {
    if STOPPING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        // 已经在停了，第二次信号不再等待
        unsafe { nix::libc::_exit(1) };
    }
}

/// 装上信号处理，并起一个线程把它转成 `NodeInput::Shutdown`。
fn install_signal_handler(inbox: std::sync::mpsc::Sender<NodeInput>) {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    let action = SigAction::new(
        SigHandler::Handler(on_stop_signal),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for sig in [Signal::SIGTERM, Signal::SIGINT] {
        // SAFETY: 处理函数只对一个 AtomicBool 做 swap，失败路径只调 _exit，都是信号安全的
        if let Err(e) = unsafe { sigaction(sig, &action) } {
            eprintln!("装 {:?} 处理失败: {}", sig, e);
        }
    }
    thread::Builder::new()
        .name("ltfsd-signal".into())
        .spawn(move || {
            while !STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(100));
            }
            log::info!("收到停机信号，正在计划停机（再按一次直接退出）");
            let _ = inbox.send(NodeInput::Shutdown);
        })
        .expect("信号线程");
}

fn require_handoff_peers_offline(peers: &HashMap<u64, String>) -> tape_rs::error::Result<()> {
    use std::io::ErrorKind;
    use std::net::{TcpStream, ToSocketAddrs};
    for (&id, address) in peers {
        let mut sockets = address.to_socket_addrs()?.peekable();
        if sockets.peek().is_none() {
            return Err(tape_rs::error::TapeError::NotReady(format!(
                "节点 {id} 没有可检查的 Raft 地址"
            )));
        }
        for socket in sockets {
            match TcpStream::connect_timeout(&socket, Duration::from_millis(500)) {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => continue,
                Err(error) => {
                    return Err(tape_rs::error::TapeError::NotReady(format!(
                        "无法确认节点 {id} 的 Raft 端口：{error}"
                    )));
                }
                Ok(_) => {
                    return Err(tape_rs::error::TapeError::NotReady(format!(
                        "节点 {id} 的 Raft 端口仍可连接，请先停止全部成员"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    if let Err(error) = validate_s3_listen(args.s3_listen.as_deref(), args.s3_port) {
        eprintln!("S3 监听配置失败：{error}");
        std::process::exit(2);
    }
    if let Err(error) = require_startup_mode(&args) {
        eprintln!("{error}");
        std::process::exit(2);
    }
    let mut peers: HashMap<u64, String> = HashMap::new();
    for p in &args.peers {
        let Some((id, addr)) = p.split_once('=') else {
            eprintln!("--peer 需要 ID=ADDR 形式: {}", p);
            std::process::exit(2);
        };
        peers.insert(id.parse().expect("节点编号"), addr.to_string());
    }
    let me = args.id as u64;
    if !peers.contains_key(&me) || peers.len() < 3 {
        eprintln!("--peer 必须列出包含本节点在内的至少三个成员");
        std::process::exit(2);
    }
    if is_catalog_bootstrap_mode(&args)
        && (peers.len() != 3 || peers.get(&me) != Some(&args.listen))
    {
        eprintln!("初始化要求三个 Raft 成员，且 --listen 与本节点的 --peer 地址一致");
        std::process::exit(2);
    }
    // 在任何目录创建、VIP/provider、网络及 spool 操作之前验证原始来源。
    let control_binding = if args.fdb_control_only {
        if peers.get(&me) != Some(&args.listen) {
            eprintln!("control-only 的 --listen 必须与该节点原成员地址完全一致");
            std::process::exit(2);
        }
        let result = (|| -> tape_rs::error::Result<_> {
            use tape_rs::daemon::{control_only::ControlOnlyBinding, multilib::LibrariesConfig};
            let value =
                serde_json::from_slice(&std::fs::read(args.libraries_config.as_ref().unwrap())?)
                    .map_err(|e| tape_rs::error::TapeError::Ltfs(format!("多库配置无效：{e}")))?;
            let config = LibrariesConfig::parse(&value)?;
            let binding = Arc::new(ControlOnlyBinding::load(
                args.control_binding.as_ref().unwrap(),
            )?);
            binding.validate_local(
                &args.data_dir,
                me,
                &peers,
                args.fdb_cluster_file.as_ref().unwrap(),
                &config,
            )?;
            let pinned = Arc::new(tape_rs::daemon::control_only::PinnedCluster::new(
                args.fdb_cluster_file.as_ref().unwrap(),
                &binding.cluster_sha256,
            )?);
            Ok((binding, config, pinned))
        })();
        Some(result.unwrap_or_else(|e| {
            eprintln!("control-only 原始绑定预检失败：{e}");
            std::process::exit(2);
        }))
    } else {
        None
    };
    let http_vip = args
        .http_vip
        .filter(|_| {
            !args.expand_libraries_offline
                && args.replace_drive_offline.is_none()
                && args.remove_drive_offline.is_none()
        })
        .map(|address| {
            let config = VipConfig {
                address,
                interface: args.http_vip_interface.clone().expect("VIP 接口"),
            };
            config
                .validate(
                    args.client_listen.as_deref().expect("HTTP 监听地址"),
                    Duration::from_millis(args.execution_permit_ms),
                )
                .and_then(|()| {
                    HttpVip::prepare(config, Duration::from_millis(args.execution_permit_ms))
                })
                .unwrap_or_else(|e| {
                    eprintln!("HTTP VIP 配置失败：{e}");
                    std::process::exit(2);
                })
        });
    let mut ids: Vec<u64> = peers.keys().copied().collect();
    ids.sort();
    let is_control_only = args.fdb_control_only;
    if !is_control_only {
        std::fs::create_dir_all(&args.data_dir).expect("创建数据目录");
    }
    // 必须在打开 SQLite、清理 spool、启动网络和设备线程之前取得锁。
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(args.data_dir.join("ltfsd.lock"))
        .expect("打开进程锁");
    let activation_preview = args.activate_logical_library_offline.is_some()
        && args.commit_logical_library_plan.is_none();
    let (_instance_lock, _preview_lock_blocker) =
        match nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock) {
            Ok(lock) => (Some(lock), None),
            Err((_, error)) if activation_preview => {
                (None, Some(format!("该数据目录已有 ltfsd 实例：{error}")))
            }
            Err((_, error)) => {
                eprintln!("该数据目录已有 ltfsd 实例：{error}");
                std::process::exit(2)
            }
        };
    if let Some(serial) = args
        .verify_library_release_offline
        .as_ref()
        .or(args.verify_library_acquire_offline.as_ref())
        .or(args.activate_logical_library_offline.as_ref())
        .or(args.apply_shared_ie_layout_offline.as_ref())
    {
        let result = (|| -> tape_rs::error::Result<()> {
            use tape_rs::daemon::multilib::LibrariesConfig;
            use tape_rs::error::TapeError;
            let value =
                serde_json::from_slice(&std::fs::read(args.libraries_config.as_ref().unwrap())?)
                    .map_err(|e| TapeError::Ltfs(format!("多库配置 JSON 无效：{e}")))?;
            let config = LibrariesConfig::parse(&value)?;
            config.check_manifest(&args.data_dir)?;
            let config = config.load_additions(&args.data_dir)?;
            let library = config
                .libraries
                .iter()
                .find(|entry| entry.changer_serial == *serial)
                .ok_or_else(|| TapeError::NotReady("配置中不存在目标带库".into()))?;
            let peer_check = require_handoff_peers_offline(&peers);
            let offline_blocker = if activation_preview {
                _preview_lock_blocker.or_else(|| peer_check.err().map(|e| e.to_string()))
            } else {
                peer_check?;
                None
            };
            let cluster = args
                .fdb_cluster_file
                .as_ref()
                .unwrap()
                .to_str()
                .ok_or_else(|| TapeError::NotReady("FDB 集群文件路径需要有效 UTF-8".into()))?;
            let _network = unsafe { foundationdb::boot() };
            let catalog = tape_rs::managed_catalog::ManagedCatalog::open(Some(cluster))
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            if args.activate_logical_library_offline.is_some() {
                let namespace = args.logical_library_namespace.unwrap();
                let operation = args.logical_library_operation.unwrap();
                let release = args.logical_library_release.unwrap();
                let value = if let Some(error) = offline_blocker {
                    runtime
                        .block_on(catalog.preview_blocked_logical_activation(
                            serial, namespace, operation, release, &error,
                        ))
                        .map_err(|e| TapeError::Catalog(e.to_string()))?
                } else {
                    let provider = tape_rs::daemon::executor::OfflineSgProvider(
                        tape_rs::daemon::executor::SgProvider {
                            changer_serial: Some(library.changer_serial.clone()),
                            changer_target_port: library.changer_target_port.clone(),
                            drive_serials: library.drive_serials.clone(),
                        },
                    );
                    runtime.block_on(
                        tape_rs::daemon::executor::activate_logical_library_offline(
                            &catalog,
                            serial,
                            namespace,
                            operation,
                            release,
                            args.commit_logical_library_plan.as_deref(),
                            &provider,
                        ),
                    )?
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("启用结果可编码")
                );
                return Ok(());
            }
            let namespace = args.handoff_namespace.unwrap();
            let provider = executor::OfflineSgProvider(SgProvider {
                changer_serial: Some(library.changer_serial.clone()),
                changer_target_port: library.changer_target_port.clone(),
                drive_serials: library.drive_serials.clone(),
            });
            if let Some(operation) = args.shared_ie_layout_operation {
                let authorization = runtime.block_on(
                    tape_rs::daemon::http::shared_ie_gateway::SharedIeGatewayConfig::load_offline(
                        args.shared_ie_layout_authorization.as_deref().unwrap(),
                        &catalog,
                    ),
                )?;
                let applied = runtime.block_on(executor::apply_shared_ie_layout_offline(
                    &catalog,
                    serial,
                    namespace,
                    operation,
                    &authorization,
                    &provider,
                ))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&applied).expect("共享 I/E 布局回执可编码")
                );
                return Ok(());
            }
            if let Some(operation) = args.verify_acquire_operation {
                let mut configured = library.drive_serials.clone();
                configured.push(serial.clone());
                configured.sort_unstable();
                runtime.block_on(executor::verify_library_acquire_offline(
                    &catalog,
                    serial,
                    namespace,
                    operation,
                    &configured,
                    &provider,
                ))?;
                println!("带库 {serial} 原加载 {operation} 已回到等待逐设备核验");
            } else {
                let operation = args.verify_release_operation.unwrap();
                runtime.block_on(executor::verify_library_release_offline(
                    &catalog, serial, namespace, operation, &provider,
                ))?;
                println!("带库 {serial} 原交还 {operation} 回执已确认");
            }
            Ok(())
        })();
        match result {
            Ok(()) => {}
            Err(error) => {
                eprintln!("带库离线操作失败：{error}");
                std::process::exit(2);
            }
        }
        return;
    }
    if args.expand_libraries_offline
        || args.replace_drive_offline.is_some()
        || args.remove_drive_offline.is_some()
    {
        let result = (|| -> tape_rs::error::Result<u64> {
            require_handoff_peers_offline(&peers)?;
            let value =
                serde_json::from_slice(&std::fs::read(args.libraries_config.as_ref().unwrap())?)
                    .map_err(|e| {
                        tape_rs::error::TapeError::Ltfs(format!("多库配置 JSON 无效：{e}"))
                    })?;
            let config = tape_rs::daemon::multilib::LibrariesConfig::parse(&value)?;
            let cluster_file = args.fdb_cluster_file.as_ref().expect("clap offline FDB");
            let cluster = cluster_file.to_str().ok_or_else(|| {
                tape_rs::error::TapeError::NotReady("FDB 集群文件路径需要有效 UTF-8".into())
            })?;
            let _network = unsafe { foundationdb::boot() };
            let catalog = tape_rs::managed_catalog::ManagedCatalog::open(Some(cluster))
                .map_err(|error| tape_rs::error::TapeError::Catalog(error.to_string()))?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let manifest = args.data_dir.join("libraries.json");
            let original = serde_json::from_slice(&std::fs::read(&manifest)?).map_err(|error| {
                tape_rs::error::TapeError::Ltfs(format!("原带库配置无效：{error}"))
            })?;
            let original = tape_rs::daemon::multilib::LibrariesConfig::parse(&original)?
                .load_additions(&args.data_dir)?;
            runtime.block_on(require_offline_configuration_scope(
                &catalog, &original, &config,
            ))?;
            if let Some(spec) = &args.replace_drive_offline {
                let (old, new) = spec.split_once('=').ok_or_else(|| {
                    tape_rs::error::TapeError::Ltfs("驱动更换格式应为 OLD=NEW".into())
                })?;
                if old.is_empty() || new.is_empty() || new.contains('=') {
                    return Err(tape_rs::error::TapeError::Ltfs(
                        "驱动更换格式应为非空的 OLD=NEW".into(),
                    ));
                }
                config.replace_drive_offline(&args.data_dir, old, new)
            } else if let Some(serial) = &args.remove_drive_offline {
                config.remove_drive_offline(&args.data_dir, serial)
            } else {
                config.add_libraries_offline(&args.data_dir)
            }
        })();
        match result {
            Ok(index) => println!(
                "已记录离线配置变更（本节点变更前 Raft 提交索引 {index}）；核对全部节点索引一致后再启动集群"
            ),
            Err(e) => {
                eprintln!("离线配置变更失败：{e}");
                std::process::exit(2);
            }
        }
        return;
    }
    // 启动设备执行器前验证 FDB 路由；初始化屏障仅能为尚无活动路由的库创建。
    let mut fdb_routes = None;
    let mut control_authority = None;
    let _fdb_network = if let Some(cluster_file) = args.fdb_cluster_file.as_ref() {
        let network = unsafe { foundationdb::boot() };
        if let Some((binding, config, pinned)) = control_binding.as_ref() {
            use tape_rs::daemon::control_only::{
                AuthorityReader, CatalogExpectation, FdbAuthorityReader,
            };
            let reader = Arc::new(
                FdbAuthorityReader::open(pinned.clone()).unwrap_or_else(|e| {
                    eprintln!("control-only 固定连接失败：{e}");
                    std::process::exit(2);
                }),
            );
            for library in &config.libraries {
                let actual = reader
                    .active_route(&library.changer_serial)
                    .unwrap_or_else(|e| {
                        eprintln!("control-only FDB 依赖未确认：{e}");
                        std::process::exit(2);
                    });
                let CatalogExpectation::ExistingRoute { route } =
                    &binding.libraries[&library.changer_serial].catalog
                else {
                    unreachable!("本批仅支持 ExistingRoute")
                };
                if actual.as_ref() != Some(route) {
                    eprintln!("control-only 原 FDB 路由绑定不符");
                    std::process::exit(2);
                }
            }
            control_authority = Some(reader);
        } else {
            match preflight_catalog(&args, cluster_file) {
                Ok(routes) => fdb_routes = Some(routes),
                Err(error) => {
                    eprintln!("FDB 目录权威预检失败：{error}");
                    std::process::exit(2);
                }
            }
        }
        Some(network)
    } else {
        None
    };
    if args.fdb_metadata_readonly {
        let cluster = args
            .fdb_cluster_file
            .as_ref()
            .and_then(|path| path.to_str())
            .expect("clap 已检查 FDB 集群文件路径");
        let catalog =
            tape_rs::managed_catalog::ManagedCatalog::open(Some(cluster)).unwrap_or_else(|error| {
                eprintln!("FDB 目录连接失败：{error}");
                std::process::exit(2);
            });
        let listen = args
            .client_listen
            .as_deref()
            .expect("clap 已检查 HTTP 地址");
        if let Err(error) = tape_rs::daemon::http::catalog::serve(
            listen,
            catalog,
            fdb_routes.expect("FDB 目录权威预检已经通过"),
        ) {
            eprintln!("FDB 元数据 HTTP 监听失败：{error}");
            std::process::exit(2);
        }
        let (signal_tx, _signal_rx) = channel();
        install_signal_handler(signal_tx);
        while !STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
        }
        return;
    }
    let drive_service = if args.fdb_owner_readonly || args.fdb_owner_writable {
        let storage = local_storage_budget(&args).unwrap_or_else(|error| {
            eprintln!("FDB 本地读取预算无效：{error}");
            std::process::exit(2);
        });
        let cluster = args
            .fdb_cluster_file
            .as_ref()
            .and_then(|path| path.to_str())
            .expect("clap 已检查 FDB 集群文件路径");
        let catalog =
            tape_rs::managed_catalog::ManagedCatalog::open(Some(cluster)).unwrap_or_else(|error| {
                eprintln!("FDB owner 连接失败：{error}");
                std::process::exit(2);
            });
        Some(DriveService {
            writable: args.fdb_owner_writable,
            storage,
            catalog: Arc::new(catalog),
            routes: fdb_routes.take().expect("FDB 活动路由预检已通过"),
        })
    } else {
        None
    };
    let control = control_binding.map(|(binding, config, _pinned)| {
        let cluster = args.fdb_cluster_file.as_ref().unwrap();
        let reader = control_authority
            .take()
            .expect("control-only 已用同一固定 catalog 完成预检");
        let mut audits = std::collections::BTreeMap::new();
        for library in &config.libraries {
            let source = binding
                .audit_source(
                    &library.changer_serial,
                    cluster.clone(),
                    config.clone(),
                    reader.clone(),
                )
                .and_then(|source| {
                    source.audit()?;
                    Ok(source)
                })
                .unwrap_or_else(|e| {
                    eprintln!("control-only 原目录/路由预检失败：{e}");
                    std::process::exit(2);
                });
            audits.insert(library.changer_serial.clone(), source);
        }
        ControlOnlyMode { audits }
    });
    let mode = match (control, drive_service) {
        (Some(control), None) => LibraryMode::ControlOnly(control),
        (None, Some(service)) => LibraryMode::DriveService(service),
        (None, None) => LibraryMode::Bootstrap,
        (Some(_), Some(_)) => unreachable!("clap 已检查互斥启动模式"),
    };
    if let Err(error) = run_libraries(args, peers, http_vip, mode) {
        eprintln!("多库 ltfsd 退出：{error}");
        std::process::exit(1);
    }
}

/// Local Raft configuration records cannot alter an activated FDB device set.
async fn require_offline_configuration_scope(
    catalog: &tape_rs::managed_catalog::ManagedCatalog,
    original: &tape_rs::daemon::multilib::LibrariesConfig,
    config: &tape_rs::daemon::multilib::LibrariesConfig,
) -> tape_rs::error::Result<()> {
    use tape_rs::error::TapeError;

    for library in &original.libraries {
        let serial = &library.changer_serial;
        let desired = config
            .libraries
            .iter()
            .find(|entry| &entry.changer_serial == serial);
        if !desired.is_some_and(|entry| entry.drive_serials == library.drive_serials) {
            return Err(TapeError::NotReady(format!(
                "带库 {serial} 的设备变更需要 FDB 设备身份迁移，离线 Raft 命令无法执行"
            )));
        }
    }
    for library in &config.libraries {
        let serial = &library.changer_serial;
        let route = catalog
            .active_library_route(serial)
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        if let Some(route) = route {
            let devices = catalog
                .drive_ha_devices(serial, route)
                .await
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
            let mut desired = library.drive_serials.clone();
            desired.push(serial.clone());
            desired.sort();
            if devices.as_ref() != Some(&desired) {
                return Err(TapeError::NotReady(format!(
                    "带库 {serial} 已有 FDB 活动路由，离线 Raft 配置命令不能修改其活动设备集合"
                )));
            }
        }
    }
    Ok(())
}

fn is_catalog_bootstrap_mode(args: &Args) -> bool {
    !(args.fdb_metadata_readonly
        || args.fdb_owner_readonly
        || args.fdb_owner_writable
        || args.fdb_control_only
        || args.verify_library_release_offline.is_some()
        || args.verify_library_acquire_offline.is_some()
        || args.activate_logical_library_offline.is_some()
        || args.apply_shared_ie_layout_offline.is_some()
        || args.expand_libraries_offline
        || args.replace_drive_offline.is_some()
        || args.remove_drive_offline.is_some())
}

fn require_startup_mode(args: &Args) -> Result<(), &'static str> {
    if !is_catalog_bootstrap_mode(args) {
        return Ok(());
    }
    if args.fdb_cluster_file.is_none()
        || args.libraries_config.is_none()
        || args.client_listen.is_none()
    {
        return Err("初始化启动要求 --fdb-cluster-file、--libraries-config 和 --client-listen");
    }
    if args.http_vip.is_some() {
        return Err("初始化启动只监听各节点的 HTTP 地址，不能启用 VIP");
    }
    Ok(())
}

/// 启动前确认 FDB 路由，连接失败或活动路由损坏时停止。
fn preflight_catalog(
    args: &Args,
    cluster_file: &std::path::Path,
) -> tape_rs::error::Result<
    std::collections::BTreeMap<String, tape_rs::managed_catalog::ActiveLibraryRoute>,
> {
    if args.fdb_control_only {
        return Err(tape_rs::error::TapeError::Ltfs(
            "control-only 必须复用固定 catalog 预检，禁止按原路径重连".into(),
        ));
    }
    use tape_rs::daemon::multilib::LibrariesConfig;
    use tape_rs::error::TapeError;
    use tape_rs::managed_catalog::ManagedCatalog;

    let serials = if let Some(path) = args.libraries_config.as_ref() {
        let value = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|error| TapeError::Ltfs(format!("多库配置 JSON 无效：{error}")))?;
        let config = LibrariesConfig::parse(&value)?;
        config.check_manifest(&args.data_dir)?;
        config
            .load_additions(&args.data_dir)?
            .libraries
            .into_iter()
            .map(|library| library.changer_serial)
            .collect::<Vec<_>>()
    } else {
        vec![
            args.changer_serial
                .clone()
                .ok_or_else(|| TapeError::Ltfs("FDB 权威预检需要带库真实序列号".into()))?,
        ]
    };
    let cluster = cluster_file
        .to_str()
        .ok_or_else(|| TapeError::Ltfs("FDB 集群文件路径不是 UTF-8".into()))?;
    let catalog = ManagedCatalog::open(Some(cluster))
        .map_err(|error| TapeError::Ltfs(format!("连接 FDB 失败：{error}")))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut active_routes = std::collections::BTreeMap::new();
    for serial in &serials {
        let active = runtime
            .block_on(catalog.active_library_route(serial))
            .map_err(|error| TapeError::Ltfs(format!("带库 {serial} 的 FDB 路由无效：{error}")))?;
        if is_catalog_bootstrap_mode(args) {
            if active.is_some() {
                return Err(TapeError::Ltfs(format!(
                    "带库 {serial} 已有 FDB 活动路由，禁止再启动初始化屏障"
                )));
            }
        } else {
            let route = active.ok_or_else(|| {
                TapeError::Ltfs(format!(
                    "带库 {serial} 尚未激活 FDB 路由，禁止启动 FDB 运行时"
                ))
            })?;
            active_routes.insert(serial.clone(), route);
        }
    }
    Ok(active_routes)
}

fn local_storage_budget(
    args: &Args,
) -> Result<tape_rs::daemon::media_read::ReadStorageBudget, String> {
    let bytes = |value: Option<u64>, default, name: &str, zero: bool| {
        let value = value.unwrap_or(default);
        if !zero && value == 0 {
            return Err(format!("{name} 必须大于 0"));
        }
        value
            .checked_mul(1 << 20)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or_else(|| format!("{name} 超过本地文件长度上限"))
    };
    Ok(tape_rs::daemon::media_read::ReadStorageBudget {
        index_bytes: bytes(args.fdb_read_index_mib, 131072, "索引临时库", false)?,
        cache_bytes: bytes(args.fdb_read_cache_mib, 131072, "extent 缓存", false)?,
        download_bytes: bytes(args.fdb_read_spool_mib, 131072, "下载暂存", false)?,
        headroom_bytes: bytes(args.fdb_read_headroom_mib, 1024, "保留余量", true)?,
    })
}

fn validate_s3_listen(listen: Option<&str>, port: u16) -> Result<(), String> {
    if let Some(listen) = listen {
        let address: std::net::SocketAddrV4 = listen.parse().map_err(|_| {
            "S3 监听地址须为 0.0.0.0:<端口>，同时接收客户端请求和节点间转发".to_string()
        })?;
        if !address.ip().is_unspecified() || address.port() == 0 || address.port() != port {
            return Err("S3 监听地址须为 0.0.0.0:<s3-port>，各节点端口必须一致".into());
        }
    }
    Ok(())
}

fn s3_peer_addrs(args: &Args, peers: &HashMap<u64, String>) -> HashMap<u64, String> {
    peers
        .iter()
        .map(|(id, address)| {
            let host = address
                .rsplit_once(':')
                .map(|(host, _)| host)
                .unwrap_or(address);
            (*id, format!("{host}:{}", args.s3_port))
        })
        .collect()
}

#[cfg(test)]
mod startup_mode_tests;

#[cfg(test)]
mod s3_cli_tests;

#[cfg(test)]
static CONTROL_ONLY_PROVIDER_CONSTRUCTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod control_only_tests;
