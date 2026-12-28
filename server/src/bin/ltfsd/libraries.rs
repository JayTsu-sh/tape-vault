//! 组装带库的 Raft、设备执行器与服务入口。
use super::*;

pub(super) enum LibraryMode {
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
    pub(super) managed_libraries: Option<Vec<tape_rs::managed_catalog::ManagedPhysicalLibrary>>,
}

fn lock_library_devices(
    library: &tape_rs::daemon::multilib::LibraryConfig,
) -> tape_rs::error::Result<Vec<nix::fcntl::Flock<std::fs::File>>> {
    let lock_dir = std::path::Path::new("/run/lock/tape-rs");
    std::iter::once(&library.changer_serial)
        .chain(&library.drive_serials)
        .map(|serial| {
            tape_rs::daemon::discovery::lock_local_device(
                lock_dir,
                serial,
                nix::fcntl::FlockArg::LockExclusiveNonblock,
            )
            .map_err(|err| {
                tape_rs::error::TapeError::Ltfs(format!("无法独占本机设备 {serial}：{err}"))
            })
        })
        .collect()
}

/// 每节点共用 Raft 存储和网络。各带库分别运行机械手与驱动器执行器。
pub(super) fn run_libraries(
    args: Args,
    peers: HashMap<u64, String>,
    mut vip: Option<HttpVip>,
    mode: LibraryMode,
) -> tape_rs::error::Result<()> {
    let s3_limit = config::load(args.config.as_deref(), args.s3_max_inflight)?;
    let (control, drive_service) = match &mode {
        LibraryMode::ControlOnly(control) => (Some(control), None),
        LibraryMode::DriveService(service) => (None, Some(service)),
    };
    use std::collections::BTreeMap;
    use tape_rs::daemon::{
        http::{control, shared_ie_gateway},
        multilib::{self, GATEWAY, LibrariesConfig, LibraryRuntime},
    };
    let mut ids: Vec<_> = peers.keys().copied().collect();
    ids.sort();
    let (tx, rx) = channel();
    let others = peers
        .iter()
        .filter(|(id, _)| **id != args.id as u64)
        .map(|(id, a)| (*id, a.clone()))
        .collect();
    let net = TcpNet::start(&args.listen, &others, tx.clone(), None)?;
    let ie_gateway = match (&args.shared_ie_gateway_config, drive_service) {
        (Some(path), Some(service)) => {
            Some(shared_ie_gateway::Gateway::prepare(path, &service.catalog)?)
        }
        (Some(_), None) => {
            return Err(tape_rs::error::TapeError::NotReady(
                "共享 I/E 需要可写驱动器服务".into(),
            ));
        }
        _ => None,
    };
    let shared_ie = ie_gateway.as_ref().map(shared_ie_gateway::Gateway::config);
    let fetcher = net.fetcher();
    let validity = Duration::from_millis(args.execution_permit_ms);
    let registry = tape_rs::daemon::http::DynamicLibraryRegistry::new_empty();
    let mut contexts = BTreeMap::new();
    let mut runtimes = Vec::new();
    let mut locks: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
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
    let discover_cfg = drive_service.map(|mode| {
        let discover_registry = registry.clone();
        tape_rs::daemon::http::discover::DiscoverConfig::new(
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
        )
        .with_catalog(mode.catalog.clone())
        .with_shared_ie(shared_ie.is_some())
    });
    let (config, group, attach_tx, attach_handle) = if let Some(mode) = control {
        let value =
            serde_json::from_slice(&std::fs::read(args.data_dir.join("libraries.json"))?)
                .map_err(|e| tape_rs::error::TapeError::Ltfs(format!("多库配置 JSON 无效：{e}")))?;
        let config = LibrariesConfig::parse(&value)?;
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
        let group = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&config.value()).unwrap())
        );
        for library in &config.libraries {
            let files =
                FileService::control_only(Some(mode.audits[&library.changer_serial].clone()));
            let status = Arc::new(Mutex::new(RaftNodeStatus::default()));
            let (exec, requests) = channel();
            let (events, event_rx) = channel();
            thread::Builder::new()
                .name(format!("ltfsd-{}", library.changer_serial))
                .spawn(move || tape_rs::daemon::control_only::run_deny(requests, events))?;
            let scoped = multilib::scoped_sender(library.changer_serial.clone(), tx.clone())?;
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
                directory_file: None,
                exec,
                status,
            });
        }
        (config, group, None, None)
    } else {
        let mode = drive_service.expect("驱动器级 HA 需 FDB mode");
        let managed = mode
            .managed_libraries
            .as_ref()
            .ok_or_else(|| tape_rs::error::TapeError::Ltfs("缺少 FDB 受管带库权威清单".into()))?;
        let attach_cfg = tape_rs::daemon::http::onboard::LibraryAttachConfig {
            discovery: discover_cfg.clone(),
            shared_ie,
            node_id: args.id,
            data_dir: args.data_dir.clone(),
            policy,
            writable: mode.writable,
            storage: mode.storage,
            catalog: mode.catalog.clone(),
            registry: registry.clone(),
            node_tx: tx.clone(),
            provider_factory: Arc::new(tape_rs::daemon::discovery::SgDeviceProviderFactory::new()),
            lock_devices: Arc::new(|lib| {
                lock_library_devices(lib).map(|guards| {
                    guards
                        .into_iter()
                        .map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
                        .collect()
                })
            }),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entries: Vec<_> = managed
            .iter()
            .filter_map(|lib| {
                mode.routes
                    .get(&lib.changer_serial)
                    .copied()
                    .map(|route| (lib.clone(), route))
            })
            .collect();
        let startup =
            tape_rs::daemon::http::onboard::attach_startup_libraries(&rt, &attach_cfg, &entries);
        runtimes.extend(startup.runtimes);
        locks.extend(startup.locks);
        let config = LibrariesConfig::from_managed(startup.attached_configs)?;
        let group = multilib::fdb_cluster_group(&ids);
        let (tx_attach, handle) =
            tape_rs::daemon::http::onboard::spawn_library_attacher_with_retries(
                attach_cfg,
                startup.skipped_libraries,
            )?;
        (config, group, Some(tx_attach), Some(handle))
    };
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
            tape_rs::daemon::http::s3::serve_with_drive_ha_registry_limited(
                listen,
                mode.catalog.clone(),
                registry.clone(),
                gateway.clone(),
                s3_peer_addrs(&args, &peers),
                mode.writable,
                mode.storage,
                s3_limit,
            )?;
        }
    }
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
            if let Some(gateway) = ie_gateway {
                gateway.serve(mode.catalog.clone(), registry.clone())?;
            }
            let catalog = mode.catalog.clone();
            let discover_cfg = discover_cfg.expect("设备服务已配置本机发现");
            let discover = tape_rs::daemon::http::discover::discover_router(discover_cfg.clone());
            let mut onboard_config = tape_rs::daemon::http::onboard::OnboardConfig::new(
                catalog.clone(),
                discover_cfg,
                tx.clone(),
            )
            .with_fc_switch_probe(
                registry.clone(),
                Arc::new(tape_rs::daemon::discovery::SgDeviceProviderFactory::new()),
            );
            if mode.writable {
                onboard_config = onboard_config.with_acquire_writer(registry.clone());
            }
            let onboard = tape_rs::daemon::http::onboard::onboard_router(onboard_config);
            let control = control::dynamic_control_router(registry.clone(), gateway.status.clone())
                .merge(discover)
                .merge(onboard);
            tape_rs::daemon::http::catalog::serve_drive_ha_with_registry(
                listen,
                catalog,
                registry.clone(),
                client_addrs,
                mode.writable.then_some(mode.storage),
                control,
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
        directory_file: None,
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
