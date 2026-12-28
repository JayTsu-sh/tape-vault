//! Concurrency-safe, hot-updatable runtime registry shared by catalog HTTP,
//! control (`/cluster`), and S3 routers so dynamically onboarded physical
//! libraries become routable without restarting `ltfsd`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

#[cfg(feature = "fdb")]
use crate::daemon::drive::DriveHandle;
use crate::daemon::multilib::LibraryConfig;
use crate::daemon::node::SharedStatus;
#[cfg(feature = "fdb")]
use crate::managed_catalog::ActiveLibraryRoute;

#[derive(Clone, Default)]
pub struct DynamicLibraryRegistry {
    inner: Arc<RwLock<RegistryState>>,
}

#[derive(Clone, Default)]
struct RegistryState {
    default_library: String,
    libraries: BTreeMap<String, LibraryConfig>,
    library_names: BTreeMap<String, String>,
    changers: BTreeMap<String, SharedStatus>,
    #[cfg(feature = "fdb")]
    routes: Arc<BTreeMap<String, ActiveLibraryRoute>>,
    #[cfg(feature = "fdb")]
    drives: Arc<Vec<DriveHandle>>,
    #[cfg(feature = "fdb")]
    library_drives: BTreeMap<String, Arc<Vec<DriveHandle>>>,
    #[cfg(feature = "fdb")]
    recalls: Arc<BTreeSet<String>>,
}

impl DynamicLibraryRegistry {
    pub fn new_empty() -> Self {
        Self::default()
    }

    pub fn from_control(
        default_library: String,
        libraries: Vec<LibraryConfig>,
        changers: BTreeMap<String, SharedStatus>,
    ) -> Self {
        let libraries = libraries
            .into_iter()
            .map(|lib| (lib.changer_serial.clone(), lib))
            .collect();
        Self {
            inner: Arc::new(RwLock::new(RegistryState {
                default_library,
                libraries,
                library_names: BTreeMap::new(),
                changers,
                #[cfg(feature = "fdb")]
                routes: Arc::default(),
                #[cfg(feature = "fdb")]
                drives: Arc::default(),
                #[cfg(feature = "fdb")]
                library_drives: BTreeMap::new(),
                #[cfg(feature = "fdb")]
                recalls: Arc::default(),
            })),
        }
    }

    #[cfg(feature = "fdb")]
    pub fn from_static(
        routes: BTreeMap<String, ActiveLibraryRoute>,
        changers: BTreeMap<String, SharedStatus>,
        drives: Vec<DriveHandle>,
        recalls: BTreeSet<String>,
        libraries: Vec<LibraryConfig>,
        default_library: String,
    ) -> Self {
        let libraries = libraries
            .into_iter()
            .map(|lib| (lib.changer_serial.clone(), lib))
            .collect();
        let mut library_drives: BTreeMap<String, Vec<DriveHandle>> = BTreeMap::new();
        for drive in &drives {
            library_drives
                .entry(drive.library.clone())
                .or_default()
                .push(drive.clone());
        }
        let library_drives = library_drives
            .into_iter()
            .map(|(serial, drives)| (serial, Arc::new(drives)))
            .collect();
        Self {
            inner: Arc::new(RwLock::new(RegistryState {
                default_library,
                libraries,
                library_names: BTreeMap::new(),
                changers,
                routes: Arc::new(routes),
                drives: Arc::new(drives),
                library_drives,
                recalls: Arc::new(recalls),
            })),
        }
    }

    #[cfg(feature = "fdb")]
    pub fn from_routes(routes: BTreeMap<String, ActiveLibraryRoute>) -> Self {
        Self::from_static(
            routes,
            BTreeMap::new(),
            Vec::new(),
            BTreeSet::new(),
            Vec::new(),
            String::new(),
        )
    }

    /// Hot-register (or update) a physical library in the shared routing table.
    /// Immediately visible to `/cluster`, catalog HTTP, and S3 handlers.
    #[cfg(feature = "fdb")]
    pub fn register_library(
        &self,
        library: LibraryConfig,
        route: ActiveLibraryRoute,
        changer: Option<SharedStatus>,
        drives: Vec<DriveHandle>,
        enable_recall: bool,
    ) {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let serial = library.changer_serial.clone();
        state.libraries.insert(serial.clone(), library);
        Arc::make_mut(&mut state.routes).insert(serial.clone(), route);
        if let Some(status) = changer {
            state.changers.insert(serial.clone(), status);
        }
        if enable_recall {
            Arc::make_mut(&mut state.recalls).insert(serial.clone());
        }
        let all = Arc::make_mut(&mut state.drives);
        all.retain(|existing| existing.library != serial);
        all.extend(drives.iter().cloned());
        state.library_drives.insert(serial, Arc::new(drives));
    }

    /// Update only metadata route, library config, and display name without
    /// touching locally attached changers, drives, or recall sets.
    #[cfg(feature = "fdb")]
    pub fn upsert_metadata_route(
        &self,
        library: LibraryConfig,
        route: ActiveLibraryRoute,
        name: Option<String>,
    ) {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let serial = library.changer_serial.clone();
        state.libraries.insert(serial.clone(), library);
        Arc::make_mut(&mut state.routes).insert(serial.clone(), route);
        match name {
            Some(name) => {
                state.library_names.insert(serial, name);
            }
            None => {
                state.library_names.remove(&serial);
            }
        }
    }

    pub fn register_control_library(&self, library: LibraryConfig, changer: Option<SharedStatus>) {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let serial = library.changer_serial.clone();
        state.libraries.insert(serial.clone(), library);
        if let Some(status) = changer {
            state.changers.insert(serial, status);
        }
    }

    pub fn set_library_name(&self, serial: &str, name: Option<String>) {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        match name {
            Some(name) => {
                state.library_names.insert(serial.to_owned(), name);
            }
            None => {
                state.library_names.remove(serial);
            }
        }
    }

    pub fn library_name(&self, serial: &str) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .library_names
            .get(serial)
            .cloned()
    }

    pub fn control_snapshot(&self) -> (String, Vec<LibraryConfig>, BTreeMap<String, SharedStatus>) {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        (
            state.default_library.clone(),
            state.libraries.values().cloned().collect(),
            state.changers.clone(),
        )
    }

    pub fn changer(&self, serial: &str) -> Option<SharedStatus> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .changers
            .get(serial)
            .cloned()
    }

    #[cfg(feature = "fdb")]
    pub fn route(&self, serial: &str) -> Option<ActiveLibraryRoute> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .get(serial)
            .copied()
    }

    #[cfg(feature = "fdb")]
    pub fn contains_route(&self, serial: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .contains_key(serial)
    }

    #[cfg(feature = "fdb")]
    pub fn routes_snapshot(&self) -> BTreeMap<String, ActiveLibraryRoute> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .as_ref()
            .clone()
    }

    #[cfg(feature = "fdb")]
    pub fn route_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .len()
    }

    #[cfg(feature = "fdb")]
    pub fn drives_snapshot(&self) -> Vec<DriveHandle> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .drives
            .as_ref()
            .clone()
    }

    #[cfg(feature = "fdb")]
    pub fn drives_for_library(&self, serial: &str) -> Vec<DriveHandle> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .library_drives
            .get(serial)
            .map_or_else(Vec::new, |drives| drives.as_ref().clone())
    }

    #[cfg(feature = "fdb")]
    pub fn has_recall(&self, serial: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recalls
            .contains(serial)
    }

    #[cfg(feature = "fdb")]
    pub(super) fn s3_routes(&self) -> Arc<BTreeMap<String, ActiveLibraryRoute>> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .clone()
    }

    #[cfg(feature = "fdb")]
    pub fn s3_snapshot(
        &self,
    ) -> (
        BTreeMap<String, ActiveLibraryRoute>,
        Vec<DriveHandle>,
        BTreeSet<String>,
    ) {
        #[cfg(test)]
        S3_DEVICE_SNAPSHOTS.with(|count| count.set(count.get() + 1));
        let (routes, drives, recalls) = {
            let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
            (
                state.routes.clone(),
                state.drives.clone(),
                state.recalls.clone(),
            )
        };
        (
            routes.as_ref().clone(),
            drives.as_ref().clone(),
            recalls.as_ref().clone(),
        )
    }

    #[cfg(feature = "fdb")]
    pub(super) fn s3_devices(
        &self,
        serial: Option<&str>,
    ) -> (Arc<Vec<DriveHandle>>, Arc<BTreeSet<String>>) {
        #[cfg(test)]
        S3_DEVICE_SNAPSHOTS.with(|count| count.set(count.get() + 1));
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let drives = match serial {
            Some(serial) => state
                .library_drives
                .get(serial)
                .cloned()
                .unwrap_or_default(),
            None => state.drives.clone(),
        };
        (drives, state.recalls.clone())
    }
}

#[cfg(all(test, feature = "fdb"))]
std::thread_local! {
    pub(super) static S3_DEVICE_SNAPSHOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::http::control::dynamic_control_router;
    use crate::daemon::node::RaftNodeStatus;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Mutex;
    use std::time::Duration;

    fn get_cluster(address: std::net::SocketAddr) -> serde_json::Value {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            stream,
            "GET /cluster HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let at = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let header = String::from_utf8_lossy(&bytes[..at]);
        assert!(header.starts_with("HTTP/1.1 200"));
        serde_json::from_slice(&bytes[at + 4..]).unwrap()
    }

    #[test]
    fn dynamic_control_router_starts_empty_and_hot_updates_on_registration() {
        let registry = DynamicLibraryRegistry::new_empty();
        let gateway = Arc::new(Mutex::new(RaftNodeStatus {
            id: 1,
            leader: 1,
            applied_index: 5,
            ..Default::default()
        }));
        let router = dynamic_control_router(registry.clone(), gateway);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = runtime.spawn(async move { axum::serve(listener, router).await.unwrap() });

        // 0-library empty startup
        let initial = get_cluster(address);
        assert_eq!(initial["id"], 1);
        assert_eq!(initial["libraries"].as_array().unwrap().len(), 0);

        // Hot-register a new library without restarting the router
        let changer = Arc::new(Mutex::new(RaftNodeStatus {
            applied_index: 99,
            ..Default::default()
        }));
        registry.register_control_library(
            LibraryConfig {
                changer_serial: "LIB-HOT".into(),
                changer_target_port: Some("0x500507630f000102".into()),
                drive_serials: vec!["DRV-1".into(), "DRV-2".into()],
            },
            Some(changer),
        );

        let updated = get_cluster(address);
        let libs = updated["libraries"].as_array().unwrap();
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0]["changer_serial"], "LIB-HOT");
        assert_eq!(libs[0]["name"], "LIB-HOT");
        assert_eq!(libs[0]["applied_index"], 99);

        // Custom human-readable name overrides the default serial fallback
        registry.set_library_name("LIB-HOT", Some("Primary Archive".into()));
        let renamed = get_cluster(address);
        assert_eq!(renamed["libraries"][0]["name"], "Primary Archive");
        assert_eq!(renamed["libraries"][0]["changer_serial"], "LIB-HOT");

        server.abort();
    }

    #[cfg(feature = "fdb")]
    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn zero_library_http_and_s3_routers_hot_update_after_fdb_onboard() {
        use crate::daemon::file_service::FileService;
        use crate::daemon::http::{catalog, s3};
        use crate::daemon::media_read::ReadStorageBudget;
        use crate::daemon::runtime::RuntimeContext;
        use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog};
        use std::collections::HashMap;
        use std::sync::mpsc;
        use uuid::Uuid;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog_db = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let registry = DynamicLibraryRegistry::new_empty();
        let gateway_status = Arc::new(Mutex::new(RaftNodeStatus {
            id: 1,
            leader: 1,
            applied_index: 10,
            executor: Some(crate::daemon::state::Executor {
                node: 1,
                round: 1,
                fenced: true,
                term: 1,
            }),
            executor_ready: true,
            ..Default::default()
        }));
        let (exec_tx, _exec_rx) = mpsc::channel();
        let (node_tx, _node_rx) = mpsc::channel();
        let spool = std::env::temp_dir().join(format!("reg-s3-spool-{}", Uuid::new_v4()));
        let files = FileService::with_options(
            spool.clone(),
            crate::daemon::file_service::BatchPolicy::default(),
            None,
        )
        .unwrap();
        let perm = Arc::new(crate::daemon::permission::Permission::default());
        perm.renew(
            1,
            crate::daemon::permission::Phase::Serving,
            std::time::Instant::now() + Duration::from_secs(60),
        );
        files.set_permission(perm);
        let gateway_ctx = Arc::new(RuntimeContext {
            files,
            status: gateway_status.clone(),
            exec: Mutex::new(exec_tx),
            node: Mutex::new(node_tx),
            client_addrs: HashMap::new(),
            wait_timeout: Duration::from_secs(5),
        });

        let control = dynamic_control_router(registry.clone(), gateway_status.clone());
        let http_app = catalog::drive_ha_router_with_registry(
            catalog_db.clone(),
            registry.clone(),
            HashMap::new(),
            None,
        )
        .unwrap()
        .merge(control);
        let s3_app = s3::drive_ha_router_with_registry(
            catalog_db.clone(),
            registry.clone(),
            gateway_ctx,
            HashMap::new(),
            false,
            ReadStorageBudget::default(),
        );

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv =
            tokio::spawn(async move { axum::serve(http_listener, http_app).await.unwrap() });

        let s3_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s3_addr = s3_listener.local_addr().unwrap();
        let s3_srv = tokio::spawn(async move { axum::serve(s3_listener, s3_app).await.unwrap() });

        async fn request(addr: std::net::SocketAddr, method: &str, path: &str) -> (u16, Vec<u8>) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    format!("{method} {path} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            let at = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let header = String::from_utf8_lossy(&buf[..at]);
            let status: u16 = header.split_whitespace().nth(1).unwrap().parse().unwrap();
            (status, buf[at + 4..].to_vec())
        }
        async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, Vec<u8>) {
            request(addr, "GET", path).await
        }

        // 0-library empty startup: /readyz, /cluster, /admin/libraries, S3 GET / all succeed
        let (st, ready_body) = http_get(http_addr, "/readyz").await;
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&ready_body));
        let (st, cluster_body) = http_get(http_addr, "/cluster").await;
        assert_eq!(st, 200);
        let cluster_json: serde_json::Value = serde_json::from_slice(&cluster_body).unwrap();
        assert_eq!(cluster_json["libraries"].as_array().unwrap().len(), 0);
        let (st, libs_body) = http_get(http_addr, "/admin/libraries").await;
        assert_eq!(st, 200);
        let libs_json: serde_json::Value = serde_json::from_slice(&libs_body).unwrap();
        assert_eq!(libs_json["items"].as_array().unwrap().len(), 0);
        let (st, s3_body) = http_get(s3_addr, "/").await;
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&s3_body));
        assert!(String::from_utf8_lossy(&s3_body).contains("<Buckets"));

        // Admit a new physical library in FDB & hot-register without restarting routers
        let op = Uuid::new_v4();
        let ns = Uuid::new_v4();
        let serial = format!("HOT-{}", &op.simple().to_string()[..8]);
        let drive = format!("HDRV-{}", &op.simple().to_string()[..8]);
        let outcome = catalog_db
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace: ns,
                name: Some("hot-onboarded".into()),
                changer_target_port: None,
                auto_resume: None,
                requested_changer_target_port: None,
                drive_serials: vec![drive.clone()],
            })
            .await
            .unwrap();
        let (library, route) = match outcome {
            LibraryOnboardOutcome::Admitted { library, route, .. } => (library, route),
            other => panic!("expected Admitted, got {other:?}"),
        };
        use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
        use crate::managed_catalog::{
            DeviceClaim, InitialRegistrationUpdate, PoolPolicy, PoolRecord,
        };
        let claim = DeviceClaim {
            node: 2,
            round: 700,
        };
        catalog_db
            .begin_recall_changer(
                &serial,
                route,
                claim,
                &crate::scsi::reservation::PrStatus {
                    generation: 0,
                    keys: vec![],
                    holder: None,
                },
            )
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        for update in [
            InitialRegistrationUpdate::Issue,
            InitialRegistrationUpdate::Confirm,
        ] {
            catalog_db
                .update_initial_registration(&serial, route, &serial, claim, issue, update)
                .await
                .unwrap();
        }
        catalog_db
            .confirm_recall_changer(&serial, route, claim)
            .await
            .unwrap();
        let inventory = serde_json::json!({"library_serial":serial,"owner":claim.node,"round":claim.round,
            "observed_at":crate::ltfs::label::ltfs_time_now(),"volumes":[],
            "drives":[{"serial":drive,"address":1,"barcode":null}],"num_of_slots":3,"num_of_ieslots":1,
            "slot_layout":{"storage_start":1001,"ie_start":101},"scsi_vendor_id":"SIM",
            "scsi_product_id":"TAPE-RS CHANGER","scsi_firmware_revision":"0001"});
        catalog_db
            .record_changer_inventory(&serial, route, claim, &inventory)
            .await
            .unwrap();
        // The routers observe a completed onboarding. Pending libraries
        // deliberately refuse logical allocations.
        catalog_db
            .mark_library_onboard_online(&serial)
            .await
            .unwrap();
        let logical = Uuid::new_v4();
        let created = catalog_db
            .create_logical_library(
                &serial,
                route,
                None,
                CreateLogicalLibrary {
                    version: 1,
                    id: logical,
                    name: "s3-remote".into(),
                    resources: LogicalLibraryResources {
                        drives: vec![drive],
                        storage_slots: vec![1001],
                        ie_slots: vec![],
                    },
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            created,
            crate::managed_catalog::LogicalLibraryCreation::Created(_)
        ));
        let pool = PoolRecord {
            id: Uuid::new_v4(),
            library_serial: serial.clone(),
            name: "s3-remote".into(),
            file_limit: 100,
            created_at_millis: chrono::Utc::now().timestamp_millis() as u64,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        catalog_db
            .create_drive_admin_pool(&serial, route, Some(logical), &pool)
            .await
            .unwrap();
        let bucket = s3::logical_bucket_name(&serial, logical, pool.id);
        let (status, body) = http_get(s3_addr, "/").await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert!(
            String::from_utf8_lossy(&body).contains(&format!("<Name>{bucket}</Name>")),
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(request(s3_addr, "HEAD", &format!("/{bucket}")).await.0, 200);
        let changer_status = Arc::new(Mutex::new(RaftNodeStatus {
            applied_index: 77,
            ..Default::default()
        }));
        registry.register_library(
            library.to_library_config(),
            route,
            Some(changer_status),
            Vec::new(),
            true,
        );
        registry.set_library_name(&serial, library.name.clone());

        // Immediately routable on /cluster and /admin/libraries without restart!
        let (st, cluster_body) = http_get(http_addr, "/cluster").await;
        assert_eq!(st, 200);
        let cluster_json: serde_json::Value = serde_json::from_slice(&cluster_body).unwrap();
        assert_eq!(cluster_json["libraries"][0]["changer_serial"], serial);
        assert_eq!(cluster_json["libraries"][0]["name"], "hot-onboarded");

        let (st, libs_body) = http_get(http_addr, "/admin/libraries").await;
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&libs_body));
        let libs_json: serde_json::Value = serde_json::from_slice(&libs_body).unwrap();
        assert_eq!(libs_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(libs_json["items"][0]["library_serial"], serial);
        assert_eq!(libs_json["items"][0]["name"], "hot-onboarded");

        // S3 list buckets still works with the new route registered
        let (st, s3_body) = http_get(s3_addr, "/").await;
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&s3_body));

        http_srv.abort();
        s3_srv.abort();
    }
}
