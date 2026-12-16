//! 组装带库的 Raft、设备执行器与服务入口。
use super::*;

pub(super) enum LibraryMode {
    Bootstrap,
    ControlOnly(ControlOnlyMode),
    DriveService(DriveService),
}

pub(super) struct ControlOnlyMode {
    pub(super) audits:
        std::collections::BTreeMap<String, tape_rs::daemon::control_only::BoundDirectoryAudit>,
}

pub(super) struct DriveService {
    pub(super) writable: bool,
    pub(super) storage: tape_rs::daemon::media_read::ReadStorageBudget,
    pub(super) catalog: Arc<tape_rs::managed_catalog::ManagedCatalog>,
    pub(super) routes:
        std::collections::BTreeMap<String, tape_rs::managed_catalog::ActiveLibraryRoute>,
    pub(super) managed_libraries: Option<Vec<tape_rs::daemon::multilib::LibraryConfig>>,
}

fn lock_library_devices(
    library: &tape_rs::daemon::multilib::LibraryConfig,
) -> tape_rs::error::Result<Vec<nix::fcntl::Flock<std::fs::File>>> {
    let lock_dir = std::path::Path::new("/run/lock/tape-rs");
    std::fs::create_dir_all(lock_dir)?;
    std::iter::once(&library.changer_serial)
        .chain(&library.drive_serials)
        .map(|serial| {
            let path = lock_dir.join(format!(
                "ltfsd-{:x}.lock",
                Sha256::digest(serial.as_bytes())
            ));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?;
            nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock).map_err(
                |(_, e)| {
                    tape_rs::error::TapeError::Ltfs(format!("本机已有实例管理设备 {serial}：{e}"))
                },
            )
        })
        .collect()
}

fn open_device(
    provider: &executor::OfflineSgProvider,
) -> tape_rs::error::Result<Box<dyn tape_rs::scsi::transport::ScsiTransport + Send>> {
    provider.open_scoped()
}

/// 每节点共用 Raft 存储和网络。各带库分别运行机械手与驱动器执行器。
pub(super) fn run_libraries(
    args: Args,
    peers: HashMap<u64, String>,
    mut vip: Option<HttpVip>,
    mode: LibraryMode,
) -> tape_rs::error::Result<()> {
    let (control, drive_service) = match &mode {
        LibraryMode::ControlOnly(control) => (Some(control), None),
        LibraryMode::DriveService(service) => (None, Some(service)),
        LibraryMode::Bootstrap => (None, None),
    };
    use std::collections::BTreeMap;
    use tape_rs::daemon::{
        http::control,
        multilib::{self, GATEWAY, LibrariesConfig, LibraryRuntime},
    };
    let mut ids: Vec<_> = peers.keys().copied().collect();
    ids.sort();
    let fdb_authoritative = args.libraries_config.is_none();
    let config = if let Some(path) = args.libraries_config.as_ref() {
        let value = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|e| tape_rs::error::TapeError::Ltfs(format!("多库配置 JSON 无效：{e}")))?;
        let config = LibrariesConfig::parse(&value)?;
        if let Some(mode) = control {
            if mode.audits.len() != config.libraries.len() {
                return Err(tape_rs::error::TapeError::Ltfs(
                    "control-only 库绑定集合不符".into(),
                ));
            }
            for library in &config.libraries {
                mode.audits
                    .get(&library.changer_serial)
                    .ok_or_else(|| {
                        tape_rs::error::TapeError::Ltfs("control-only 缺少库来源绑定".into())
                    })?
                    .verify_startup(&args.data_dir, args.id as u64, &peers, &config)?;
            }
        } else {
            config.check_manifest(&args.data_dir)?;
        }
        config.load_additions(&args.data_dir)?
    } else {
        let managed = drive_service
            .and_then(|service| service.managed_libraries.clone())
            .ok_or_else(|| {
                tape_rs::error::TapeError::Ltfs(
                    "缺少 --libraries-config 且未启用 FDB 权威加载".into(),
                )
            })?;
        LibrariesConfig::from_managed(managed)?
    };
    let (config, split) = {
        let mut config = config;
        let mut split = std::collections::BTreeSet::new();
        if let Some(mode) = drive_service {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            for library in &config.libraries {
                let serial = &library.changer_serial;
                let route = mode.routes[serial];
                let devices = rt
                    .block_on(mode.catalog.drive_ha_devices(serial, route))
                    .map_err(|error| tape_rs::error::TapeError::Catalog(error.to_string()))?
                    .ok_or_else(|| {
                        tape_rs::error::TapeError::NotReady(format!(
                            "带库 {serial} 缺少逐驱动器 FDB 活动路由"
                        ))
                    })?;
                let mut expected = library.drive_serials.clone();
                expected.push(serial.clone());
                expected.sort();
                if devices != expected {
                    return Err(tape_rs::error::TapeError::NotReady(format!(
                        "带库 {serial} 的实际配置与逐驱动器 FDB 路由不符"
                    )));
                }
                split.insert(serial.clone());
            }
        }
        for serial in &split {
            config = config.with_drive_recalls(serial)?;
        }
        (config, split)
    };
    let bootstrap = is_catalog_bootstrap_mode(&args);
    let mut locks = Vec::new();
    for l in config.libraries.iter().filter(|_| drive_service.is_some()) {
        locks.extend(lock_library_devices(l)?);
    }
    let (tx, rx) = channel();
    let others = peers
        .iter()
        .filter(|(id, _)| **id != args.id as u64)
        .map(|(id, a)| (*id, a.clone()))
        .collect();
    let bundle = args.data_dir.join("cluster-directory.db");
    let net = TcpNet::start(
        &args.listen,
        &others,
        tx.clone(),
        bootstrap.then(|| tape_rs::daemon::directory::Directory::snapshot_path(&bundle)),
    )?;
    let fetcher = net.fetcher();
    let validity = Duration::from_millis(args.execution_permit_ms);
    let group = if fdb_authoritative {
        multilib::fdb_cluster_group(&ids)
    } else {
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&config.value()).unwrap())
        )
    };
    let registry = tape_rs::daemon::http::DynamicLibraryRegistry::new_empty();
    let mut contexts = BTreeMap::new();
    let mut runtimes = Vec::new();
    let mut loaded_drives = Vec::new();
    let mut changer_statuses = BTreeMap::new();
    let client_addrs: HashMap<u64, String> = peers
        .iter()
        .map(|(id, addr)| {
            (
                *id,
                format!(
                    "{}:{}",
                    addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr),
                    args.client_port
                ),
            )
        })
        .collect();
    // 管理入口使用 VIP；FUSE / Client 的数据访问与重试直接使用物理节点地址。
    let hints = args
        .http_vip
        .map(|address| {
            peers
                .keys()
                .map(|id| (*id, format!("{address}:{}", args.client_port)))
                .collect()
        })
        .unwrap_or_else(|| client_addrs.clone());
    let policy = BatchPolicy {
        max_bytes: args.batch_mib << 20,
        max_files: args.batch_files,
        idle: Duration::from_millis(args.batch_idle_ms),
        max_wait: Duration::from_millis(args.batch_max_wait_ms),
    };
    for library in &config.libraries {
        let dir = config.library_dir(&args.data_dir, &library.changer_serial);
        if control.is_none() {
            std::fs::create_dir_all(&dir)?;
        }
        if split.contains(&library.changer_serial) {
            use tape_rs::daemon::{changer, drive};
            let mode = drive_service.expect("驱动器级 HA 需 FDB writer");
            let serial = &library.changer_serial;
            let owner = executor::DeviceCatalog {
                serial: serial.clone(),
                route: mode.routes[serial],
                catalog: mode.catalog.clone(),
                storage: mode.storage,
            };
            let first_drive = loaded_drives.len();
            for drive in &library.drive_serials {
                let provider = executor::OfflineSgProvider(SgProvider {
                    changer_serial: None,
                    changer_target_port: None,
                    drive_serials: vec![drive.clone()],
                });
                let (runtime, reader) = drive::spawn_drive_actor(
                    owner.clone(),
                    drive.clone(),
                    args.id,
                    FileService::with_options(
                        dir.join(format!("fdb-drive-{drive}")),
                        policy,
                        None,
                    )?,
                    tx.clone(),
                    mode.writable,
                    move || open_device(&provider),
                )?;
                runtimes.push(runtime);
                loaded_drives.push(reader);
            }
            if mode.writable {
                drive::spawn_local_reclaim(
                    owner.clone(),
                    args.id,
                    loaded_drives[first_drive..].to_vec(),
                )?;
            }
            let provider = executor::OfflineSgProvider(SgProvider {
                changer_serial: Some(serial.clone()),
                changer_target_port: library.changer_target_port.clone(),
                drive_serials: Vec::new(),
            });
            let changer = changer::spawn_changer_actor(
                owner,
                library.drive_serials.clone(),
                args.id,
                tx.clone(),
                mode.writable,
                move || open_device(&provider),
            )?;
            registry.register_library(
                library.clone(),
                mode.routes[serial],
                Some(changer.status.clone()),
                loaded_drives[first_drive..].to_vec(),
                true,
            );
            changer_statuses.insert(serial.clone(), changer.status.clone());
            runtimes.push(changer);
            continue;
        }
        let directory_file = bootstrap.then(|| dir.join("directory.db"));
        if let Some(path) = directory_file.as_ref() {
            // 初始化屏障的审计可在协调线程之前打开目录。
            drop(tape_rs::daemon::directory::Directory::open(path)?);
        }
        let files = if let Some(mode) = control {
            FileService::control_only(Some(mode.audits[&library.changer_serial].clone()))
        } else {
            FileService::catalog_bootstrap(directory_file.clone().expect("空库初始化控制目录"))
        };
        let status = Arc::new(Mutex::new(RaftNodeStatus::default()));
        let (exec, requests) = channel();
        let (events, event_rx) = channel();
        thread::Builder::new()
            .name(format!("ltfsd-{}", library.changer_serial))
            .spawn(move || tape_rs::daemon::control_only::run_deny(requests, events))?;
        let scoped = multilib::scoped_sender(library.changer_serial.clone(), tx.clone());
        let forward = scoped.clone();
        thread::spawn(move || {
            for event in event_rx {
                if forward.send(NodeInput::Exec(event)).is_err() {
                    break;
                }
            }
        });
        let ctx = Arc::new(RuntimeContext {
            files,
            status: status.clone(),
            exec: Mutex::new(exec.clone()),
            node: Mutex::new(scoped),
            client_addrs: client_addrs
                .iter()
                .map(|(id, a)| (*id, format!("{a}{}", library.http_prefix())))
                .collect(),
            wait_timeout: Duration::from_secs(600),
        });
        contexts.insert(library.changer_serial.clone(), ctx.clone());
        runtimes.push(LibraryRuntime {
            id: library.changer_serial.clone(),
            group: format!("{group}:{}", library.changer_serial),
            drives: library.drive_serials.len(),
            directory_file,
            exec,
            status,
        });
    }
    let gateway_files = if drive_service.is_some() {
        FileService::with_options(args.data_dir.join("fdb-gateway-spool"), policy, None)?
    } else {
        FileService::control_only(None)
    };
    let gateway_status = Arc::new(Mutex::new(RaftNodeStatus::default()));
    let (exec, requests) = channel();
    let (events, event_rx) = channel();
    if drive_service.is_none() {
        thread::spawn(move || tape_rs::daemon::control_only::run_deny(requests, events));
    } else {
        #[cfg(test)]
        CONTROL_ONLY_PROVIDER_CONSTRUCTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let provider: Box<dyn tape_rs::daemon::executor::DeviceProvider> =
            Box::new(multilib::GatewayProvider);
        let provider = match vip.as_ref() {
            Some(v) => v.guard_provider(provider),
            None => provider,
        };
        let files = gateway_files.clone();
        thread::spawn(move || multilib::run_gateway(provider, requests, events, files));
    }
    let forward = tx.clone();
    thread::spawn(move || {
        for event in event_rx {
            if forward.send(NodeInput::Exec(event)).is_err() {
                break;
            }
        }
    });
    runtimes.push(LibraryRuntime {
        id: GATEWAY.into(),
        group: format!("{group}:gateway"),
        drives: 0,
        directory_file: None,
        exec: exec.clone(),
        status: gateway_status.clone(),
    });
    let gateway = Arc::new(RuntimeContext {
        files: gateway_files.clone(),
        status: gateway_status.clone(),
        exec: Mutex::new(exec),
        node: Mutex::new(tx.clone()),
        client_addrs: hints,
        wait_timeout: Duration::from_secs(600),
    });
    if let Some(listen) = &args.s3_listen {
        {
            let mode = drive_service.ok_or_else(|| {
                tape_rs::error::TapeError::NotReady("S3 入口要求 FDB owner".into())
            })?;
            tape_rs::daemon::http::s3::serve_with_drive_ha_registry(
                listen,
                mode.catalog.clone(),
                registry.clone(),
                gateway.clone(),
                s3_peer_addrs(&args, &peers),
                mode.writable,
                mode.storage,
            )?;
        }
    }
    let mut attach_handle = None;
    let attach_tx = if let Some(mode) = drive_service.filter(|_| fdb_authoritative) {
        let (tx_attach, handle) = tape_rs::daemon::http::onboard::spawn_library_attacher(
            tape_rs::daemon::http::onboard::LibraryAttachConfig {
                node_id: args.id,
                data_dir: args.data_dir.clone(),
                policy,
                writable: mode.writable,
                storage: mode.storage,
                catalog: mode.catalog.clone(),
                registry: registry.clone(),
                node_tx: tx.clone(),
                provider_factory: Arc::new(
                    tape_rs::daemon::discovery::SgDeviceProviderFactory::new(),
                ),
                lock_devices: Arc::new(|lib| {
                    lock_library_devices(lib).map(|guards| {
                        guards
                            .into_iter()
                            .map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
                            .collect()
                    })
                }),
            },
        )?;
        attach_handle = Some(handle);
        Some(tx_attach)
    } else {
        None
    };
    if let Some(listen) = &args.client_listen {
        if control.is_some() {
            control::serve_control_only(
                listen,
                config.clone(),
                contexts.clone(),
                gateway.clone(),
                client_addrs.clone(),
            )?;
        } else if let Some(mode) = drive_service {
            let cluster = args
                .fdb_cluster_file
                .as_ref()
                .and_then(|path| path.to_str())
                .expect("clap 已检查 FDB 集群文件路径");
            let catalog = Arc::new(
                tape_rs::managed_catalog::ManagedCatalog::open(Some(cluster))
                    .map_err(|error| tape_rs::error::TapeError::Catalog(error.to_string()))?,
            );
            let discover_registry = registry.clone();
            let discover_cfg = tape_rs::daemon::http::discover::DiscoverConfig::new(
                args.id as u64,
                client_addrs.clone(),
                Arc::new(tape_rs::daemon::discovery::SgNodeDiscovery::new()),
                Arc::new(move || {
                    let (_, libraries, _) = discover_registry.control_snapshot();
                    libraries
                        .into_iter()
                        .flat_map(|lib| {
                            std::iter::once(lib.changer_serial).chain(lib.drive_serials.into_iter())
                        })
                        .collect()
                }),
            );
            let discover = tape_rs::daemon::http::discover::discover_router(discover_cfg.clone());
            let onboard = tape_rs::daemon::http::onboard::onboard_router(
                tape_rs::daemon::http::onboard::OnboardConfig::new(
                    catalog.clone(),
                    discover_cfg,
                    tx.clone(),
                ),
            );
            let control = if fdb_authoritative {
                control::dynamic_control_router(registry.clone(), gateway.status.clone())
            } else {
                control::control_router(
                    config.clone(),
                    runtimes
                        .iter()
                        .map(|runtime| (runtime.id.clone(), runtime.status.clone()))
                        .collect(),
                    gateway.status.clone(),
                )
            }
            .merge(discover)
            .merge(onboard);
            let _ = (&loaded_drives, &changer_statuses);
            tape_rs::daemon::http::catalog::serve_drive_ha_with_registry(
                listen,
                catalog,
                registry.clone(),
                client_addrs,
                mode.writable.then_some(mode.storage),
                control,
            )?;
        } else {
            control::serve_catalog_bootstrap(
                listen,
                config.clone(),
                contexts,
                gateway,
                client_addrs,
            )?;
        }
        if let Some(vip) = vip.as_mut() {
            vip.start(gateway_status, gateway_files, tx.clone())?;
        }
    }
    let store = RaftStore::open(&args.data_dir.join("raft.db"), &ids)?;
    let cfg = NodeConfig {
        id: args.id as u64,
        peers: ids,
        tick: Duration::from_millis(args.tick_ms),
        election_ticks: 10,
        heartbeat_ticks: 1,
        status_file: Some(args.data_dir.join("status.json")),
        directory_file: bootstrap.then_some(bundle),
        cooldown: Duration::from_secs(20),
        snapshot: tape_rs::daemon::raft_store::SnapshotPolicy {
            entries: args.snapshot_entries,
            bytes: args.snapshot_mib << 20,
        },
        shutdown_grace: Duration::from_secs(args.shutdown_grace_s),
        drives: 0,
        coordination: Some(CoordinationConfig { group, validity }),
    };
    install_signal_handler(tx.clone());
    let result = multilib::run_with_library_hook(
        cfg,
        config,
        store,
        Box::new(net),
        Some(fetcher),
        tx,
        rx,
        runtimes,
        attach_tx,
    );
    drop(vip);
    if let Some(handle) = attach_handle {
        let _ = handle.join();
    }
    drop(locks);
    result
}
