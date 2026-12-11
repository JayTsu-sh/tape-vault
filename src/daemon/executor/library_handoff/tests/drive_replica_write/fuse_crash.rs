//! Ordinary-pool journal recovery through the native HTTP writer and SimLibrary.
use super::*;
use crate::client::fdb::{NodeJournal, RenameJournal, management::ManagementIntent};
use crate::tapefs::{ROOT_INO, TapeFs, TapePoolBackend};
use axum::response::IntoResponse;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;

pub(super) enum Mode {
    Core,
    Process(PathBuf),
}

#[test]
#[ignore = "需要隔离的本机 FDB_TEST_CLUSTER；仅模拟磁带"]
fn ordinary_fuse_core_recovers_original_node_and_rename() {
    run_native_sim(false, false, Some(Mode::Core));
}

#[test]
#[ignore = "需要本机 FDB_TEST_CLUSTER、显式 TAPE_RS_FDB_FUSE_BIN、/dev/fuse 和挂载权限"]
fn ordinary_fuse_process_crash_recovers_original_node_and_rename() {
    let binary = PathBuf::from(
        std::env::var_os("TAPE_RS_FDB_FUSE_BIN").expect("指定 cargo build -p tape-fuse 的产物"),
    )
    .canonicalize()
    .unwrap();
    assert!(binary.is_file());
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .expect("内核 FUSE 测试需要可用的 /dev/fuse");
    run_native_sim(false, false, Some(Mode::Process(binary)));
}

pub(super) fn assert_local_cluster(cluster: &str) {
    let contents = fs::read_to_string(cluster).unwrap();
    let mut lines = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let (_, coordinators) = lines.next().unwrap().split_once('@').unwrap();
    assert!(lines.next().is_none(), "需要单一的隔离 FDB 集群");
    for coordinator in coordinators.split(',') {
        let address: SocketAddr = coordinator.parse().expect("FDB 测试需要本机 IP 和端口");
        assert!(address.ip().is_loopback(), "FDB 测试禁止连接远端 {address}");
    }
}

#[derive(Clone, Copy)]
enum Change {
    Mkdir,
    Rename,
}

impl Change {
    fn domain(self) -> &'static str {
        match self {
            Self::Mkdir => "nodes",
            Self::Rename => "renames",
        }
    }

    fn journal_prefix(self) -> &'static str {
        match self {
            Self::Mkdir => "node-",
            Self::Rename => "rename-",
        }
    }

    fn destination(self) -> &'static str {
        match self {
            Self::Mkdir => "original",
            Self::Rename => "renamed",
        }
    }

    fn remote_receipt(self, client: &FdbClient, journal: &Path) -> Option<serde_json::Value> {
        match self {
            Self::Mkdir => {
                let saved = NodeJournal::open(journal).unwrap();
                client.node_mutation_status(saved.prepared().unwrap())
            }
            Self::Rename => {
                let saved = RenameJournal::open(journal).unwrap();
                client.rename_status(saved.prepared().unwrap())
            }
        }
        .unwrap()
    }

    fn local_receipt(self, journal: &Path) -> serde_json::Value {
        match self {
            Self::Mkdir => NodeJournal::open(journal).unwrap().terminal(),
            Self::Rename => RenameJournal::open(journal).unwrap().terminal(),
        }
        .unwrap()
        .unwrap()
    }
}

fn wait_for<T>(reason: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "{reason}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct Process(Child);

impl Process {
    fn wait(&mut self) -> ExitStatus {
        wait_for("子进程退出超时", || self.0.try_wait().unwrap())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Mount {
    child: Process,
    path: PathBuf,
}

impl Mount {
    fn mounted(&self) -> bool {
        let path = self
            .path
            .to_str()
            .unwrap()
            .replace('\\', "\\134")
            .replace(' ', "\\040")
            .replace('\t', "\\011")
            .replace('\n', "\\012");
        fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .any(|line| line.split_whitespace().nth(4) == Some(path.as_str()))
    }

    fn unmount(&self, flags: &str) -> bool {
        Command::new("fusermount3")
            .args([flags, "--"])
            .arg(&self.path)
            .status()
            .unwrap()
            .success()
    }

    fn finish(mut self) {
        assert!(self.unmount("-u"));
        assert!(self.child.wait().success());
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if self.mounted() {
            let _ = self.unmount("-uz");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    mode: Mode,
    root: &Path,
    serial: &str,
    namespace: Uuid,
    tape: &str,
    direct: SocketAddr,
    app: axum::Router,
    start_http: impl Fn(axum::Router) -> (SocketAddr, tokio::task::JoinHandle<()>),
) {
    let root = root.canonicalize().unwrap();
    eprintln!("ordinary_fuse_workspace={}", root.display());
    let client = |address: SocketAddr| {
        FdbClient::new([address.to_string()])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(5))
    };
    let observer = client(direct);
    let pool = Uuid::new_v4();
    observer
        .create_pool(serial, namespace, pool, "ordinary-fuse", 100, 1)
        .unwrap();
    let assignment = root.join("assign.json");
    observer
        .prepare_management(
            serial,
            ManagementIntent::TapeAssign {
                barcode: tape.into(),
                pool_selector: pool.to_string(),
                confirm_format: true,
                force_format: false,
            },
        )
        .unwrap()
        .save_new(&assignment)
        .unwrap();
    observer.submit_management(&assignment).unwrap();
    wait_for("普通池介质分配未完成", || {
        let task = observer
            .management_request_status(&assignment, false)
            .unwrap();
        match task["status"].as_str() {
            Some("succeeded") => Some(()),
            Some("failed" | "cancelled") => panic!("{task}"),
            _ => None,
        }
    });

    let journal = root.join("journals");
    let mountpoint = root.join("mount");
    fs::create_dir(&mountpoint).unwrap();
    let core = |address| {
        let backend = TapePoolBackend::new_writable(
            client(address),
            serial.into(),
            namespace,
            pool,
            &journal,
        )
        .unwrap();
        TapeFs::new(backend, root.join("cache")).unwrap()
    };
    let mount = |binary: &Path, address: SocketAddr| {
        let log_path = root.join(format!("tape-fuse-{}.log", Uuid::new_v4()));
        let log = fs::File::create(&log_path).unwrap();
        let mut mounted = Mount {
            child: Process(
                Command::new(binary)
                    .args([
                        "-e",
                        &address.to_string(),
                        "--library",
                        serial,
                        "--pool",
                        &pool.to_string(),
                    ])
                    .args(["--fdb-namespace", &namespace.to_string()])
                    .arg("--fdb-journal-dir")
                    .arg(&journal)
                    .arg("--cache-dir")
                    .arg(root.join("cache"))
                    .arg(&mountpoint)
                    .stdout(Stdio::from(log.try_clone().unwrap()))
                    .stderr(Stdio::from(log))
                    .spawn()
                    .unwrap(),
            ),
            path: mountpoint.clone(),
        };
        wait_for("tape-fuse 未挂载", || {
            assert_eq!(
                mounted.child.0.try_wait().unwrap(),
                None,
                "{}",
                fs::read_to_string(&log_path).unwrap()
            );
            mounted.mounted().then_some(())
        });
        mounted
    };

    let mut original_node = None;
    for (index, change) in [Change::Mkdir, Change::Rename].into_iter().enumerate() {
        let armed = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (accepted, admission) = mpsc::sync_channel(1);
        let process_mode = matches!(mode, Mode::Process(_));
        let endpoint = format!("/v1/fdb/{}/{serial}/requests", change.domain());
        let fault = app.clone().layer(axum::middleware::from_fn({
            let armed = armed.clone();
            let requests = requests.clone();
            let endpoint = endpoint.clone();
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let armed = armed.clone();
                let requests = requests.clone();
                let accepted = accepted.clone();
                let endpoint = endpoint.clone();
                async move {
                    let method = request.method().clone();
                    let path = request.uri().path().to_owned();
                    let admission = method == "POST" && path == endpoint;
                    let status = method == "GET" && path.starts_with(&format!("{endpoint}/"));
                    if admission || status || method == "POST" && path.starts_with("/v1/fdb/") {
                        requests.lock().unwrap().push((method, path));
                    }
                    if status && armed.load(Ordering::Acquire) {
                        // The initial status lookup must reach FDB so the client can register.
                        if requests
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(method, path)| method == "POST" && path == &endpoint)
                        {
                            return axum::http::StatusCode::GATEWAY_TIMEOUT.into_response();
                        }
                    }
                    let response = next.run(request).await;
                    if admission && response.status().is_success() && armed.load(Ordering::Acquire)
                    {
                        let body = response.into_body().collect().await.unwrap().to_bytes();
                        let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let _ = accepted.try_send(receipt);
                        if process_mode {
                            // Wait past SIGKILL without sending any bytes of the reply.
                            std::future::pending::<()>().await;
                        }
                        return axum::http::StatusCode::GATEWAY_TIMEOUT.into_response();
                    }
                    response
                }
            }
        }));
        let (address, server) = start_http(fault);

        let crash = match &mode {
            Mode::Core => {
                let fs = core(address);
                let result = match change {
                    Change::Mkdir => fs.mkdir(ROOT_INO, "original").map(|_| ()),
                    Change::Rename => fs.rename(ROOT_INO, "original", ROOT_INO, "renamed", false),
                };
                assert_eq!(result, Err(nix::libc::EIO));
                None
            }
            Mode::Process(binary) => {
                let mounted = mount(binary, address);
                let syscall = match change {
                    Change::Mkdir => "os.mkdir('original')",
                    Change::Rename => "os.rename('original', 'renamed')",
                };
                let syscall = Process(
                    Command::new("python3")
                        .current_dir(&mounted.path)
                        .args(["-c", &format!("import os; {syscall}")])
                        .spawn()
                        .unwrap(),
                );
                Some((mounted, syscall))
            }
        };
        let accepted = admission
            .recv_timeout(Duration::from_secs(15))
            .expect("未拦截原操作的 FDB 登记回执");
        let entries: Vec<_> = fs::read_dir(&journal)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), index + 1);
        let saved = entries
            .into_iter()
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(change.journal_prefix())
            })
            .unwrap();
        let original = fs::read(saved.join("request.json")).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&original).unwrap();
        assert_eq!(header["original"]["operation"], accepted["operation"]);
        assert!(header["prepared"].is_object());
        assert!(!saved.join("receipt.json").exists());

        if let Some((mut mounted, mut syscall)) = crash {
            assert_eq!(
                syscall.0.try_wait().unwrap(),
                None,
                "丢回执的系统调用提前结束"
            );
            mounted.child.0.kill().unwrap();
            assert_eq!(mounted.child.wait().signal(), Some(9));
            assert!(!syscall.wait().success());
            if mounted.mounted() {
                assert!(mounted.unmount("-u"));
            }
        }

        let terminal = wait_for("原操作未提交", || {
            let receipt = change.remote_receipt(&observer, &saved).unwrap();
            match receipt["status"].as_str() {
                Some("completed") => Some(receipt),
                Some("rejected" | "cancelled") => panic!("{receipt}"),
                _ => None,
            }
        });
        for field in ["operation", "epoch", "fingerprint"] {
            assert_eq!(terminal[field], accepted[field]);
        }
        assert!(!saved.join("receipt.json").exists());
        let initial_requests = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(
            initial_requests
                .iter()
                .filter(|(method, path)| { method == "POST" && path == &endpoint })
                .count(),
            1
        );

        armed.store(false, Ordering::Release);
        for first_restart in [true, false] {
            match &mode {
                Mode::Core => {
                    let fs = core(address);
                    assert!(fs.lookup(ROOT_INO, change.destination()).unwrap().is_dir);
                    if matches!(change, Change::Rename) {
                        assert_eq!(
                            fs.lookup(ROOT_INO, "original").unwrap_err(),
                            nix::libc::ENOENT
                        );
                    }
                }
                Mode::Process(binary) => {
                    let mounted = mount(binary, address);
                    assert!(
                        mounted
                            .path
                            .join(change.destination())
                            .metadata()
                            .unwrap()
                            .is_dir()
                    );
                    if matches!(change, Change::Rename) {
                        assert_eq!(
                            mounted.path.join("original").metadata().unwrap_err().kind(),
                            std::io::ErrorKind::NotFound
                        );
                    }
                    mounted.finish();
                }
            }
            let status_path = format!(
                "{endpoint}/{}/{}",
                terminal["epoch"],
                terminal["operation"].as_str().unwrap()
            );
            let traffic = std::mem::take(&mut *requests.lock().unwrap());
            if first_restart {
                assert_eq!(traffic, [(axum::http::Method::GET, status_path)]);
            } else {
                assert!(traffic.is_empty(), "{traffic:?}");
            }
            assert_eq!(fs::read(saved.join("request.json")).unwrap(), original);
            assert_eq!(change.local_receipt(&saved), terminal);
            assert_eq!(
                change.remote_receipt(&observer, &saved),
                Some(terminal.clone())
            );
            assert_eq!(fs::read_dir(&journal).unwrap().count(), index + 1);
        }
        let node = observer
            .node_attributes(serial, pool, &format!("/{}", change.destination()))
            .unwrap()
            .unwrap();
        if let Some((id, version)) = original_node.take() {
            assert_eq!(node["id"], id);
            assert_eq!(node["version"].as_u64(), Some(version + 1));
            assert!(
                observer
                    .node_attributes(serial, pool, "/original")
                    .unwrap()
                    .is_none()
            );
        } else {
            original_node = Some((node["id"].clone(), node["version"].as_u64().unwrap()));
        }
        server.abort();
    }
}
