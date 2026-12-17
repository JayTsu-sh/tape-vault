//! Drive ownership acceptance through the S3 TCP entry point and SimLibrary.
use super::*;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::collections::BTreeMap;
use std::sync::{Condvar, atomic::AtomicUsize};
use tape_rs::client::fdb::UploadCondition;

use tape_rs::daemon::{
    drive::spawn_drive_actor, http::catalog as catalog_http, http::s3, runtime::RuntimeContext,
};
use tape_rs::error::{Result, TapeError};
use tape_rs::scsi::{device::ScsiResult, reservation};

struct RestartableNetwork(Arc<Mutex<HashMap<u64, mpsc::Sender<NodeInput>>>>);

impl Network for RestartableNetwork {
    fn send(&self, message: Message) {
        if let Some(tx) = self.0.lock().unwrap().get(&message.to) {
            let _ = tx.send(NodeInput::Raft(Box::new(message)));
        }
    }
}

#[derive(Default)]
struct Reads {
    arrived: Mutex<u8>,
    both: Condvar,
    range_commands: Mutex<Vec<u8>>,
    index_reads: AtomicUsize,
    body_reads: AtomicUsize,
    fixed_reads: AtomicUsize,
    fixed_read_gate: Mutex<Option<FixedReadGate>>,
    short_fixed_after: AtomicUsize,
    lose_fixed_owner: AtomicBool,
    loss_trace_end: Mutex<Option<usize>>,
    corrupt_body: AtomicBool,
}

struct FixedReadGate {
    at: usize,
    reached: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

fn batched_payload() -> Vec<u8> {
    // At least three commands let the fault stop an in-flight READ after
    // the client already holds a verified prefix.
    let full_mib = if std::env::var("TAPE_RS_WHOLE_READ_BATCH_MIB").as_deref() == Ok("8") {
        20
    } else {
        12
    };
    (0usize..(full_mib * (1 << 20) + (1 << 19) + 37))
        .map(|offset| ((offset.wrapping_mul(17) + (offset >> 19)) % 251) as u8)
        .collect()
}

#[derive(Default)]
struct Writes {
    arrival: Mutex<Vec<(u64, usize, Vec<u8>)>>,
    progress: Condvar,
    lose_s4_reply: AtomicBool,
    lost_http_ack: Mutex<Option<String>>,
    released: Mutex<u8>,
    release: Condvar,
    fdb: Option<Pid>,
    fdb_paused: AtomicBool,
    mutations_while_paused: AtomicUsize,
}

struct ResumeIsolatedFdb(Pid);

impl ResumeIsolatedFdb {
    fn from_fixture(cluster: &str) -> Self {
        let pid: i32 = std::env::var("TAPE_RS_ISOLATED_FDB_PID")
            .expect("需要本用例启动脚本提供的隔离 FDB PID")
            .parse()
            .unwrap();
        assert!(pid > 1 && std::path::Path::new(cluster).is_absolute());
        let args = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let args: Vec<_> = args.split(|byte| *byte == 0).collect();
        assert!(args[0].ends_with(b"/fdbserver"));
        assert!(
            args.windows(2)
                .any(|arg| arg == [b"--cluster_file".as_slice(), cluster.as_bytes()])
        );
        let address = fs::read_to_string(cluster).unwrap();
        assert!(
            address
                .split_once('@')
                .is_some_and(|(_, address)| address.starts_with("127.0.0.1:"))
        );
        Self(Pid::from_raw(pid))
    }
}

impl Drop for ResumeIsolatedFdb {
    fn drop(&mut self) {
        let _ = kill(self.0, Signal::SIGCONT);
    }
}

// 让行场景在放行左驱前还要等右驱、暂存、召回、接管和右驱回执。
// 模拟写带从实际到达后才开始计时，至少覆盖请求转发的完整等待窗口。
const YIELD_WAIT_SECS: u64 = 40;
const SLOW_HTTP_TIMEOUT: Duration = Duration::from_secs(YIELD_WAIT_SECS + 5);

impl Writes {
    fn observe(&self, node: u64, drive: usize, body: &[u8]) -> Result<()> {
        if !matches!(
            body,
            b"archive"
                | b"low-load"
                | b"parallel-a"
                | b"parallel-b"
                | b"original-body"
                | b"fdb-fault"
                | b"native-drive-body"
                | b"name-race"
                | b"published-body"
                | b"yield-a"
                | b"yield-b"
                | b"postponed"
        ) {
            return Ok(());
        }
        let mut arrival = self.arrival.lock().unwrap();
        arrival.push((node, drive, body.to_vec()));
        self.progress.notify_all();
        if matches!(body, b"yield-a" | b"yield-b") {
            drop(arrival);
            let (_released, timeout) = self
                .release
                .wait_timeout_while(
                    self.released.lock().unwrap(),
                    Duration::from_secs(YIELD_WAIT_SECS),
                    |released| *released & (1 << drive) == 0,
                )
                .unwrap();
            if timeout.timed_out() {
                return Err(TapeError::NotReady("模拟写带未获放行".into()));
            }
            return Ok(());
        }
        if body == b"fdb-fault" {
            let pid = self.fdb.expect("隔离 FDB PID");
            kill(pid, Signal::SIGSTOP).unwrap();
            self.fdb_paused.store(true, Ordering::SeqCst);
        }
        if body == b"parallel-a" {
            let (_arrival, timeout) = self
                .progress
                .wait_timeout_while(arrival, Duration::from_secs(7), |writes| {
                    !writes.iter().any(|(_, _, body)| body == b"parallel-b")
                })
                .unwrap();
            if timeout.timed_out() {
                return Err(TapeError::NotReady("第二个执行节点未与原写带重叠".into()));
            }
        }
        Ok(())
    }
}

struct ObservedDrive {
    inner: Box<dyn ScsiTransport + Send>,
    reads: Arc<Reads>,
    enabled: Arc<AtomicBool>,
    body: &'static [u8],
    bit: u8,
    require_overlap: bool,
    trace_ranges: bool,
    writes: Option<(Arc<Writes>, u64, usize)>,
}

impl ScsiTransport for ObservedDrive {
    fn execute_no_data(&self, cdb: &[u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        if self.trace_ranges {
            self.reads.range_commands.lock().unwrap().push(cdb[0]);
        }
        self.trace_mutation_during_fdb_outage(cdb[0]);
        self.inner.execute_no_data(cdb, ms)
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        if self.trace_ranges {
            self.reads.range_commands.lock().unwrap().push(cdb[0]);
        }
        let fixed_read = cdb[0] == 0x08 && cdb[1] & 1 != 0;
        let read_number =
            fixed_read.then(|| self.reads.fixed_reads.fetch_add(1, Ordering::Relaxed) + 1);
        if fixed_read && self.reads.lose_fixed_owner.swap(false, Ordering::Relaxed) {
            *self.reads.loss_trace_end.lock().unwrap() =
                Some(self.reads.range_commands.lock().unwrap().len());
            return Err(TapeError::OwnershipLost {
                device: self.identity().into(),
                detail: "模拟固定块 READ 执行权失效".into(),
            });
        }
        let result = if fixed_read
            && self
                .reads
                .short_fixed_after
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                == Ok(1)
        {
            let mut shorter = <[u8; 6]>::try_from(cdb).unwrap();
            shorter[4] = 3;
            let mut result = self
                .inner
                .execute_read(&shorter, &mut buf[..3 * (512 << 10)], ms)?;
            result.status = 2;
            result.sense = tape_rs::scsi::sense::SenseInfo::from_bytes(&[
                0xf0,
                0,
                0x20,
                0,
                0,
                0,
                cdb[4] - shorter[4],
                10,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ]);
            result
        } else {
            self.inner.execute_read(cdb, buf, ms)?
        };
        let gate = read_number.and_then(|at| {
            let mut gate = self.reads.fixed_read_gate.lock().unwrap();
            if gate.as_ref().is_some_and(|gate| gate.at == at) {
                gate.take()
            } else {
                None
            }
        });
        if let Some(gate) = gate {
            gate.reached.send(()).unwrap();
            gate.resume.recv_timeout(Duration::from_secs(8)).unwrap();
        }
        if cdb[0] == 0x08
            && buf[..result.transferred]
                .split(|byte| *byte == b'<')
                .skip(1)
                .any(|bytes| bytes.starts_with(b"ltfsindex"))
        {
            self.reads.index_reads.fetch_add(1, Ordering::Relaxed);
        }
        if cdb[0] == 0x08 && buf[..result.transferred].starts_with(self.body) {
            self.reads.body_reads.fetch_add(1, Ordering::Relaxed);
            if self.reads.corrupt_body.load(Ordering::Relaxed) {
                buf[0] ^= 1;
            }
        }
        if self.require_overlap
            && cdb.first() == Some(&0x08)
            && buf[..result.transferred].starts_with(self.body)
        {
            let mut arrived = self.reads.arrived.lock().unwrap();
            *arrived |= self.bit;
            self.reads.both.notify_all();
            let (_arrived, timeout) = self
                .reads
                .both
                .wait_timeout_while(arrived, Duration::from_secs(3), |bits| *bits != 3)
                .unwrap();
            if timeout.timed_out() {
                return Err(TapeError::NotReady("两台驱动器的正文读取没有重叠".into()));
            }
        }
        Ok(result)
    }

    fn execute_write(&self, cdb: &[u8], buf: &[u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        if self.writes.is_none() {
            assert!(matches!(cdb[0], 0x5f | 0x55), "正文读只可更改预留和块模式");
        }
        if self.trace_ranges {
            self.reads.range_commands.lock().unwrap().push(cdb[0]);
        }
        self.trace_mutation_during_fdb_outage(cdb[0]);
        let result = self.inner.execute_write(cdb, buf, ms)?;
        if let Some((writes, node, index)) = &self.writes {
            if cdb[0] == 0x0a {
                writes.observe(*node, *index, buf)?;
            }
            if cdb[0] == 0x8d
                && *node == 71
                && *index == 0
                && writes.lose_s4_reply.swap(false, Ordering::SeqCst)
            {
                self.enabled.store(false, Ordering::SeqCst);
                return Err(TapeError::NotReady(
                    "模拟 DP 索引已持久化、VCI 回执丢失".into(),
                ));
            }
        }
        Ok(result)
    }

    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn session_epoch(&self) -> Option<u64> {
        if self.trace_ranges {
            return self.inner.session_epoch();
        }
        None
    }
}

impl ObservedDrive {
    fn trace_mutation_during_fdb_outage(&self, opcode: u8) {
        if let Some((writes, _, _)) = &self.writes
            && writes.fdb_paused.load(Ordering::SeqCst)
            && matches!(opcode, 0x0a | 0x10 | 0x8d)
        {
            writes.mutations_while_paused.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn check_path(&self) -> Result<()> {
        if self.enabled.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(TapeError::NotReady("模拟驱动器 FC 通路失效".into()))
        }
    }
}

#[derive(Default)]
struct ChangerTrace {
    ongoing: AtomicUsize,
    moves: Mutex<Vec<(u64, u16, u16)>>,
    hide_postcondition: AtomicBool,
    lose_owner: AtomicBool,
    drive_handoff: Mutex<Option<DrivePathHandoff>>,
}

struct DrivePathHandoff {
    original: Arc<AtomicBool>,
    successor: Arc<AtomicBool>,
}

struct ObservedChanger {
    inner: Box<dyn ScsiTransport + Send>,
    trace: Arc<ChangerTrace>,
    enabled: Arc<AtomicBool>,
    node: u64,
}

impl ScsiTransport for ObservedChanger {
    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn execute_no_data(&self, cdb: &[u8], ms: u32) -> Result<ScsiResult> {
        if cdb[0] != 0xa5 {
            return self.inner.execute_no_data(cdb, ms);
        }
        assert_eq!(
            self.trace.ongoing.fetch_add(1, Ordering::SeqCst),
            0,
            "机械 MOVE 重叠"
        );
        let result = self.inner.execute_no_data(cdb, ms);
        self.trace.moves.lock().unwrap().push((
            self.node,
            u16::from_be_bytes([cdb[4], cdb[5]]),
            u16::from_be_bytes([cdb[6], cdb[7]]),
        ));
        self.trace.ongoing.fetch_sub(1, Ordering::SeqCst);
        if result.is_ok()
            && let Some(paths) = self.trace.drive_handoff.lock().unwrap().take()
        {
            paths.original.store(false, Ordering::SeqCst);
            paths.successor.store(true, Ordering::SeqCst);
        }
        if result.is_ok() && self.trace.lose_owner.swap(false, Ordering::SeqCst) {
            self.enabled.store(false, Ordering::SeqCst);
            return Err(TapeError::NotReady(
                "模拟 MOVE 执行后丢回执并断开旧 owner".into(),
            ));
        }
        result
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], ms: u32) -> Result<ScsiResult> {
        if cdb[0] == 0xb8
            && self.trace.hide_postcondition.load(Ordering::SeqCst)
            && !self.trace.moves.lock().unwrap().is_empty()
        {
            return Err(TapeError::NotReady("模拟暂时无法确认机械库存".into()));
        }
        self.inner.execute_read(cdb, buf, ms)
    }

    fn execute_write(&self, cdb: &[u8], data: &[u8], ms: u32) -> Result<ScsiResult> {
        assert_eq!(cdb[0], 0x5f);
        self.inner.execute_write(cdb, data, ms)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Scenario {
    Loaded,
    NativeWrite,
    WriteLoaded,
    WriteParallel,
    WriteCold,
    WriteYield,
    WriteYieldFault,
    WriteYieldTakeover,
    WriteRecovery,
    WriteFdbFault,
    Cold,
    CatalogCold,
    ColdMountLimit,
    ChangerFailover,
    MovedDriveFailover,
}

impl Scenario {
    fn writes(self) -> bool {
        matches!(
            self,
            Self::WriteLoaded
                | Self::WriteParallel
                | Self::WriteCold
                | Self::WriteYield
                | Self::WriteYieldFault
                | Self::WriteYieldTakeover
                | Self::WriteRecovery
                | Self::WriteFdbFault
        )
    }
}

fn assert_fdb_unavailable_keeps_reservation(f: &Fixture) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cluster = f.root.join("unreachable.cluster");
    fs::write(
        &cluster,
        format!("unreachable:test@{}\n", listener.local_addr().unwrap()),
    )
    .unwrap();
    let (events, replies) = mpsc::channel();
    let library = f.library.clone();
    let (drive, _) = spawn_drive_actor(
        DeviceCatalog {
            catalog: Arc::new(ManagedCatalog::open(cluster.to_str()).unwrap()),
            serial: f.serial.clone(),
            route: f.route,
            storage: Default::default(),
        },
        "SIMDRV0000".into(),
        71,
        FileService::new(f.root.join("unreachable-spool")).unwrap(),
        events,
        true,
        move || Ok(Box::new(library.drive_as(0, 71))),
    )
    .unwrap();
    let before = reservation::read_status(&f.library.drive(0)).unwrap();
    let permission = Arc::new(Permission::default());
    assert!(permission.renew(91, Phase::Fencing, Instant::now() + Duration::from_secs(15)));
    drive
        .exec
        .send(ExecRequest::AttachPermission { permission })
        .unwrap();
    drive
        .exec
        .send(ExecRequest::Takeover { round: 91 })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let message = replies
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let NodeInput::Library { event, .. } = message {
            match *event {
                NodeInput::Exec(ExecEvent::Capability { .. }) => continue,
                NodeInput::Exec(ExecEvent::FenceFailed { round: 91, .. }) => break,
                _ => panic!("FDB 不可达时不能报告驱动器隔离成功"),
            }
        }
    }
    assert_eq!(
        reservation::read_status(&f.library.drive(0)).unwrap(),
        before
    );
    let (done, stopped) = mpsc::channel();
    drive
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    // The unreachable FDB can consume the worker's two-second handoff poll
    // before it receives Shutdown and joins its capability probe.
    stopped
        .recv_timeout(Duration::from_secs(5))
        .expect("FDB 不可达时驱动器执行器应在有界时间内退出");
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 Raft、真实 S3 TCP 和已装载的 SimLibrary 磁带"]
fn s3_loaded_get_survives_unrelated_drive_loss() {
    run_drive_reads(Scenario::Loaded);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 Raft、S3 TCP 和 SimLibrary"]
fn s3_put_commits_on_loaded_drive_owner() {
    run_drive_reads(Scenario::WriteLoaded);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；原生文件 HTTP、三节点 Raft 和 SimLibrary"]
fn native_upload_and_retry_commit_on_loaded_drive_owner() {
    run_drive_reads(Scenario::NativeWrite);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；并行写带与低负载卷复用"]
fn s3_put_overlaps_on_distinct_drive_owners() {
    run_drive_reads(Scenario::WriteParallel);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；自动从槽位召回第二盘写卷"]
fn s3_put_recalls_second_appendable_volume_under_load() {
    run_drive_reads(Scenario::WriteCold);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；原请求媒体提交与独立数据路径接管"]
fn s3_put_recovers_original_batch_after_lost_s4_reply() {
    run_drive_reads(Scenario::WriteRecovery);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 与同一私有 fdbserver PID；暂停实际目录服务验证 CDB 边界"]
fn s3_put_stops_device_mutations_when_fdb_is_unavailable() {
    run_drive_reads(Scenario::WriteFdbFault);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 Raft、S3 TCP 和 SimLibrary"]
fn s3_get_recalls_two_cold_volumes() {
    run_drive_reads(Scenario::Cold);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 Raft、S3 TCP 和 SimLibrary"]
fn s3_cold_get_reads_published_layout_without_scanning_tape_index() {
    run_drive_reads(Scenario::CatalogCold);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和私有 fdbserver PID，验证流式 GET 在途读期间目录断连"]
fn s3_streaming_get_stops_after_fdb_permission_is_lost() {
    exercise_drive_reads(Scenario::CatalogCold, Some(ReadFault::Whole));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和私有 fdbserver PID，验证 Range 续读在途失权"]
fn s3_range_get_stops_after_fdb_permission_is_lost() {
    exercise_drive_reads(Scenario::CatalogCold, Some(ReadFault::Range));
}

#[test]
#[ignore = "需要隔离 FDB；用异构驱动器验证冷读按池挂载上限退带"]
fn s3_cold_get_frees_mount_capacity_on_another_drive() {
    run_drive_reads(Scenario::ColdMountLimit);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟 MOVE 回执丢失、库存不可用和机械手接管"]
fn s3_cold_get_recovers_original_move_after_changer_takeover() {
    run_drive_reads(Scenario::ChangerFailover);
}

#[test]
#[ignore = "需要隔离 FDB；机械搬带后原驱动 owner 丢失，接任完成同一召回"]
fn s3_cold_get_recovers_moved_recall_after_drive_takeover() {
    run_drive_reads(Scenario::MovedDriveFailover);
}

#[test]
#[ignore = "需要隔离 FDB"]
fn s3_cold_get_yields_one_writer_at_batch_boundary() {
    run_drive_reads(Scenario::WriteYield);
}

#[test]
#[ignore = "需要隔离 FDB"]
fn s3_cold_get_waits_for_original_writer_recovery() {
    run_drive_reads(Scenario::WriteYieldFault);
}

#[test]
#[ignore = "需要隔离 FDB；模拟机械手接管后继续原冷读"]
fn s3_cold_get_preserves_waiting_recall_across_changer_takeover() {
    run_drive_reads(Scenario::WriteYieldTakeover);
}

const SEED_NODE: u8 = 74;

fn drive_fixture(
    rt: &tokio::runtime::Runtime,
    cluster: &str,
    third_tape_pool: usize,
    mount_limit: bool,
    import_seed: bool,
) -> Fixture {
    use super::library_bootstrap::{start_native_actor, stop_native_actors};
    use tape_rs::client::fdb::FdbClient;
    use tape_rs::daemon::changer::spawn_changer_actor;

    let catalog = Arc::new(ManagedCatalog::open(Some(cluster)).unwrap());
    let namespace = Uuid::new_v4();
    let serial = format!("SIM-DRIVES-{namespace}");
    let root = std::env::temp_dir().join(format!("tape-rs-drive-fixture-{namespace}"));
    fs::create_dir(&root).unwrap();
    let pools = [Uuid::new_v4(), Uuid::new_v4()];
    let drive_serials = ["SIMDRV0000", "SIMDRV0001"];
    let challenge = Uuid::new_v4();
    let barriers = (1..=3)
        .map(|id| {
            json!({
                "version":1,"library_serial":serial,"challenge":challenge,"node_id":id,"term":7,
                "leader":2,"role":if id==2 {"Leader"} else {"Follower"},
                "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
                "applied_index":92,"executor_absent":true,"catalog_pending":false,
                "shutting_down":false,"catalog_empty":true,
                "devices":[serial,drive_serials[0],drive_serials[1]],
            })
        })
        .collect::<Vec<_>>();
    let route = rt
        .block_on(
            catalog.initialize_native_drive_library(
                namespace,
                &tape_rs::managed_catalog::verify_native_barriers(&serial, challenge, &barriers)
                    .unwrap(),
            ),
        )
        .unwrap();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let library = SimLibrary::new(2, 8, 1);
    library.enable_changer_pr();
    let mut volumes = Vec::new();
    for (index, barcode) in BARCODES.iter().enumerate() {
        let medium = SimLibrary::new(1, 1, 0);
        medium
            .insert_cartridge(SimCartridge::blank(barcode, 128 << 20), 0)
            .unwrap();
        medium.load_into_drive(barcode, 0).unwrap();
        let tape = medium.drive(0);
        let id = mkltfs(
            &tape,
            &MkltfsOptions {
                volume_id: format!("READ{index:02}"),
                block_size: if import_seed && index == 0 {
                    512 << 10
                } else {
                    64 << 10
                },
                ..Default::default()
            },
        )
        .unwrap();
        if import_seed && index == 0 {
            let mut volume = LtfsVolume::mount(&tape).unwrap();
            volume
                .append_file("/imported", &mut b"imported payload".as_slice())
                .unwrap();
            volume.commit().unwrap();
        }
        TapeDrive::new(&tape).unload().unwrap();
        library
            .insert_cartridge(medium.cartridge(barcode).unwrap(), index)
            .unwrap();
        volumes.push(id);
    }

    // Seed through a different initiator before the three real Raft actors
    // take over. Each scope has its own round sequence.
    let node = SEED_NODE;
    let setup_round = 1;
    let (events, receive) = channel();
    let changer = spawn_changer_actor(
        control.clone(),
        drive_serials.iter().map(ToString::to_string).collect(),
        node,
        events,
        true,
        {
            let sim = library.clone();
            move || Ok(Box::new(sim.changer_as(u32::from(node))))
        },
    )
    .unwrap();
    start_native_actor(&changer, &receive, node, route.frozen_index, setup_round);
    let changers = [(serial.clone(), changer.status.clone())].into();
    let mut actors = vec![changer];
    let mut readers = Vec::new();
    for (index, drive) in drive_serials.iter().enumerate() {
        let (events, receive) = channel();
        let (runtime, reader) = spawn_drive_actor(
            control.clone(),
            (*drive).into(),
            node,
            FileService::new(root.join(format!("setup-{drive}"))).unwrap(),
            events,
            true,
            {
                let sim = library.clone();
                move || Ok(Box::new(sim.drive_as(index, u32::from(node))))
            },
        )
        .unwrap();
        start_native_actor(&runtime, &receive, node, route.frozen_index, setup_round);
        actors.push(runtime);
        readers.push(reader);
    }
    let server = TestHttpServer::start(
        tape_rs::daemon::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            [(serial.clone(), route)].into(),
            Default::default(),
            Default::default(),
            readers,
            changers,
        )
        .unwrap(),
    );
    let client = FdbClient::new([server.address.clone()]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while rt
        .block_on(catalog.active_library_inventory(&serial, route))
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "逐驱夹具未发布库存");
        std::thread::sleep(Duration::from_millis(50));
    }
    for (index, pool) in pools.iter().enumerate() {
        client
            .create_pool(
                &serial,
                namespace,
                *pool,
                &format!("read-pool-{index}"),
                1_000_000,
                1,
            )
            .unwrap();
    }
    for (index, (barcode, volume)) in BARCODES.iter().zip(volumes).enumerate() {
        let pool = pools[if index == 2 { third_tape_pool } else { 0 }];
        let request = root.join(format!("seed-import-{barcode}.json"));
        client.prepare_control(&serial, namespace, json!({
            "kind":"media-import","barcode":barcode,"volume":volume,"pool":pool,"path":"/","merge_tapes":true
        })).unwrap().save_new(&request).unwrap();
        client.submit_management(&request).unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let status = client.management_request_status(&request, false).unwrap();
            if status["status"] == "succeeded" {
                break;
            }
            assert_ne!(status["status"], "failed", "{status}");
            assert!(Instant::now() < deadline, "逐驱夹具导入未结清：{status}");
            std::thread::sleep(Duration::from_millis(50));
        }
        {
            let mut files = vec![(
                format!("file-{index}"),
                format!("content-{index}").into_bytes(),
            )];
            if import_seed && index == 0 {
                files.push(("batched".into(), batched_payload()));
            }
            for (name, bytes) in files {
                let parent = client.stat(&serial, pool, "/").unwrap().unwrap();
                let condition = UploadCondition::Create {
                    namespace,
                    parent: parent["id"].as_str().unwrap().parse().unwrap(),
                };
                let source = root.join(format!("seed-body-{name}"));
                let journal = root.join(format!("seed-upload-{name}"));
                fs::write(&source, bytes).unwrap();
                client
                    .prepare_file(
                        &serial,
                        pool,
                        &format!("/{name}"),
                        &source,
                        condition,
                        Some(barcode),
                        &journal,
                    )
                    .unwrap();
                client.upload_saved(&journal).unwrap();
            }
            let pool_text = pool.to_string();
            let tape = client
                .tape(&serial, &namespace.to_string(), Some(&pool_text), barcode)
                .unwrap();
            let assignment = &tape["tape"]["assignment"];
            let home = root.join(format!("seed-home-{index}.json"));
            client
                .prepare_control(
                    &serial,
                    namespace,
                    json!({
                        "kind":"media-move","barcode":barcode,"destination":"homeslot",
                        "pool":pool,"volume":volume,"revision":assignment["revision"],
                    }),
                )
                .unwrap()
                .save_new(&home)
                .unwrap();
            client.submit_management(&home).unwrap();
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                let task = client.management_request_status(&home, false).unwrap();
                if task["status"] == "succeeded" {
                    break;
                }
                assert_ne!(task["status"], "failed", "{task}");
                assert!(Instant::now() < deadline, "夹具归槽未结清：{task}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    if mount_limit {
        let request = root.join("mount-limit.json");
        client
            .prepare_control(
                &serial,
                namespace,
                json!({"kind":"pool","id":pools[0],"revision":1,"patch":{"mount_limit":1}}),
            )
            .unwrap()
            .save_new(&request)
            .unwrap();
        client.submit_management(&request).unwrap();
        assert_eq!(
            client.management_request_status(&request, false).unwrap()["status"],
            "succeeded"
        );
    }

    drop(server);
    stop_native_actors(actors);
    let changer = library.changer_as(u32::from(node));
    let mut robot = tape_rs::changer::commands::MediumChanger::new(&changer);
    let map = robot.load_address_map().unwrap().clone();
    for index in 0..drive_serials.len() {
        let tape = library.drive_as(index, u32::from(node));
        if let Some(barcode) = library.loaded_barcode(index) {
            let home = BARCODES.iter().position(|entry| *entry == barcode).unwrap();
            TapeDrive::new(&tape).unload().unwrap();
            robot
                .move_medium(map.dt_start + index as u16, map.storage_start + home as u16)
                .unwrap();
        }
    }
    // Stopping an actor leaves its original PR for the next owner to fence.
    // Removing it here would make the FDB claim disagree with the device.
    Fixture {
        root,
        library,
        catalog,
        serial,
        route,
        pools,
    }
}

fn run_drive_reads(scenario: Scenario) {
    exercise_drive_reads(scenario, None);
}

#[derive(Clone, Copy)]
enum ReadFault {
    Whole,
    Range,
}

fn exercise_drive_reads(scenario: Scenario, read_fdb_fault: Option<ReadFault>) {
    let _ = env_logger::builder().is_test(true).try_init();
    let write_yield = matches!(
        scenario,
        Scenario::WriteYield | Scenario::WriteYieldFault | Scenario::WriteYieldTakeover
    );
    let cold = write_yield
        || matches!(
            scenario,
            Scenario::Cold
                | Scenario::CatalogCold
                | Scenario::ColdMountLimit
                | Scenario::ChangerFailover
                | Scenario::MovedDriveFailover
                | Scenario::WriteCold
        );
    let cluster = std::env::var("FDB_TEST_CLUSTER").expect("需要隔离 FDB");
    let isolated_fdb = (scenario == Scenario::WriteFdbFault || read_fdb_fault.is_some())
        .then(|| ResumeIsolatedFdb::from_fixture(&cluster));
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = drive_fixture(
        &rt,
        &cluster,
        usize::from(!write_yield),
        scenario == Scenario::ColdMountLimit,
        scenario == Scenario::CatalogCold,
    );
    if cold {
        for drive in 0..2 {
            f.library.set_drive_densities(drive, vec![(0x5e, true)]);
        }
    }
    if scenario == Scenario::ColdMountLimit {
        f.library.set_drive_densities(1, vec![(0x60, true)]);
    }
    if !cold {
        for (drive, barcode) in BARCODES[..2].iter().enumerate() {
            f.library.load_into_drive(barcode, drive).unwrap();
        }
        if scenario == Scenario::Loaded {
            assert_fdb_unavailable_keeps_reservation(&f);
        }
    } else if scenario == Scenario::ChangerFailover {
        f.library.load_into_drive(BARCODES[1], 1).unwrap();
    } else if scenario == Scenario::WriteCold {
        f.library.load_into_drive(BARCODES[0], 0).unwrap();
    } else if write_yield {
        use tape_rs::changer::commands::MediumChanger;
        let changer = f.library.changer_as(u32::from(SEED_NODE));
        let mut changer = MediumChanger::new(&changer);
        let map = changer.load_address_map().unwrap().clone();
        for index in 0..2 {
            changer
                .move_medium(map.storage_start + index, map.dt_start + index)
                .unwrap();
            TapeDrive::new(&f.library.drive_as(index as usize, u32::from(SEED_NODE)))
                .load()
                .unwrap();
        }
    }

    let serials = ["SIMDRV0000", "SIMDRV0001"];
    let config = LibrariesConfig::parse(&json!({
        "default_library": f.serial,
        "libraries": [{"changer_serial": f.serial, "drive_serials": serials}],
    }))
    .unwrap()
    .with_loaded_drive_readers(&f.serial)
    .unwrap();
    let config = if cold {
        config.with_drive_recalls(&f.serial).unwrap()
    } else {
        config
    };
    let voters = [71, 72, 73];
    let mut listeners = HashMap::new();
    let mut addresses = HashMap::new();
    for id in voters {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        addresses.insert(id, listener.local_addr().unwrap().to_string());
        listeners.insert(id, listener);
    }
    let peers = Arc::new(Mutex::new(HashMap::new()));
    let routes = BTreeMap::from([(f.serial.clone(), f.route)]);
    let reads = Arc::new(Reads::default());
    let writes = Arc::new(Writes {
        fdb: isolated_fdb.as_ref().map(|guard| guard.0),
        ..Default::default()
    });
    let mut paths = HashMap::new();
    for id in voters {
        for index in 0..serials.len() {
            paths.insert(
                (id, index),
                Arc::new(AtomicBool::new(id == 71 + index as u64)),
            );
        }
    }
    let changer_paths: HashMap<_, _> = voters
        .into_iter()
        .map(|node| (node, Arc::new(AtomicBool::new(node == 73))))
        .collect();
    let changer = Arc::new(ChangerTrace::default());
    let mut servers = HashMap::new();
    let mut joins = HashMap::new();
    let mut management = HashMap::new();
    let start = |id: u64, listener: Option<std::net::TcpListener>| {
        let (sender, inbox) = mpsc::channel();
        peers.lock().unwrap().insert(id, sender.clone());
        let dir = f.root.join(format!("drive-node-{id}"));
        fs::create_dir_all(&dir).unwrap();
        let mut workers = Vec::new();
        let mut runtimes = Vec::new();
        for (index, serial) in serials.into_iter().enumerate() {
            let enabled = paths[&(id, index)].clone();
            let library = f.library.clone();
            let reads = reads.clone();
            let writes = writes.clone();
            let (runtime, handle) = spawn_drive_actor(
                DeviceCatalog {
                    catalog: f.catalog.clone(),
                    serial: f.serial.clone(),
                    route: f.route,
                    storage: Default::default(),
                },
                serial.into(),
                id as u8,
                FileService::new(dir.join(serial)).unwrap(),
                sender.clone(),
                true,
                move || {
                    let drive = ObservedDrive {
                        inner: Box::new(library.drive_as(index, id as u32)),
                        reads: reads.clone(),
                        enabled: enabled.clone(),
                        body: [b"content-0", b"content-1"][index],
                        bit: 1 << index,
                        require_overlap: scenario == Scenario::Loaded,
                        trace_ranges: matches!(
                            scenario,
                            Scenario::WriteLoaded | Scenario::CatalogCold
                        ) && index == 0,
                        writes: (scenario.writes() || scenario == Scenario::NativeWrite)
                            .then(|| (writes.clone(), id, index)),
                    };
                    drive.check_path()?;
                    Ok(Box::new(drive))
                },
            )
            .unwrap();
            runtimes.push(runtime);
            workers.push(handle);
        }
        if cold {
            let library = f.library.clone();
            let trace = changer.clone();
            let enabled = changer_paths[&id].clone();
            runtimes.push(
                tape_rs::daemon::changer::spawn_changer_actor(
                    DeviceCatalog {
                        catalog: f.catalog.clone(),
                        serial: f.serial.clone(),
                        route: f.route,
                        storage: Default::default(),
                    },
                    serials.iter().map(ToString::to_string).collect(),
                    id as u8,
                    sender.clone(),
                    true,
                    move || {
                        if enabled.load(Ordering::SeqCst) {
                            Ok(Box::new(ObservedChanger {
                                inner: Box::new(library.changer_as(id as u32)),
                                trace: trace.clone(),
                                enabled: enabled.clone(),
                                node: id,
                            }))
                        } else {
                            Err(TapeError::NotReady("节点未配置模拟机械手路径".into()))
                        }
                    },
                )
                .unwrap(),
            );
        }
        let files = FileService::new(dir.join("gateway")).unwrap();
        let status = Arc::new(Mutex::new(RaftNodeStatus::default()));
        let (exec, requests) = mpsc::channel();
        let (events, event_rx) = mpsc::channel();
        std::thread::spawn({
            let files = files.clone();
            move || {
                multilib::run_gateway(Box::new(multilib::GatewayProvider), requests, events, files)
            }
        });
        std::thread::spawn({
            let tx = sender.clone();
            move || {
                for event in event_rx {
                    if tx.send(NodeInput::Exec(event)).is_err() {
                        break;
                    }
                }
            }
        });
        let gateway = Arc::new(RuntimeContext {
            files: files.clone(),
            status: status.clone(),
            exec: Mutex::new(exec.clone()),
            node: Mutex::new(sender.clone()),
            client_addrs: addresses.clone(),
            wait_timeout: Duration::from_secs(if write_yield {
                YIELD_WAIT_SECS
            } else if matches!(scenario, Scenario::WriteFdbFault | Scenario::WriteLoaded) {
                // Allow the isolated FDB timeout or large upload to finish before forwarding expires.
                35
            } else if cold {
                12
            } else {
                10
            }),
        });
        runtimes.push(LibraryRuntime {
            id: GATEWAY.into(),
            group: "drive-owner-gateway".into(),
            drives: 0,
            directory_file: None,
            exec,
            status,
        });
        let monitor = listener.is_some().then(|| {
            TestHttpServer::start(catalog_http::loaded_drive_status_router(
                f.catalog.clone(),
                routes.clone(),
                workers.clone(),
            ))
        });
        let server = listener.map(|listener| {
            let native = matches!(
                scenario,
                Scenario::Cold
                    | Scenario::CatalogCold
                    | Scenario::ChangerFailover
                    | Scenario::NativeWrite
            )
            .then(|| {
                catalog_http::drive_ha_writer_router(
                    f.catalog.clone(),
                    routes.clone(),
                    addresses.clone(),
                    Default::default(),
                    workers.clone(),
                    Default::default(),
                )
                .unwrap()
            });
            let router = if scenario.writes() {
                s3::drive_write_router(
                    f.catalog.clone(),
                    routes.clone(),
                    gateway,
                    addresses.clone(),
                    workers,
                    if cold {
                        [f.serial.clone()].into_iter().collect()
                    } else {
                        Default::default()
                    },
                )
            } else if cold {
                s3::drive_recall_router(
                    f.catalog.clone(),
                    routes.clone(),
                    gateway,
                    addresses.clone(),
                    workers,
                    [f.serial.clone()].into_iter().collect(),
                )
            } else {
                s3::loaded_drive_router(
                    f.catalog.clone(),
                    routes.clone(),
                    gateway,
                    addresses.clone(),
                    workers,
                )
            };
            let router = if id == 73 && scenario == Scenario::WriteRecovery {
                let writes = writes.clone();
                router.layer(axum::middleware::from_fn(
                    move |request: axum::extract::Request, next: axum::middleware::Next| {
                        let writes = writes.clone();
                        async move {
                            let drop_reply = request.method() == "PUT"
                                && request.uri().path().ends_with("/lost-http");
                            let response = next.run(request).await;
                            if drop_reply && response.status() == 200 {
                                let wire =
                                    response.headers()["x-tapers-fdb-write"].to_str().unwrap();
                                *writes.lost_http_ack.lock().unwrap() = Some(wire.into());
                                return std::future::pending().await;
                            }
                            response
                        }
                    },
                ))
            } else {
                router
            };
            let router = match native {
                Some(native) => router.merge(native),
                None => router,
            };
            TestHttpServer::start_on(listener, router)
        });

        let cfg = NodeConfig {
            id,
            peers: voters.to_vec(),
            tick: Duration::from_millis(25),
            election_ticks: 30,
            heartbeat_ticks: 3,
            status_file: Some(dir.join("status.json")),
            directory_file: None,
            cooldown: Duration::from_millis(200),
            snapshot: SnapshotPolicy {
                entries: 1000,
                bytes: 8 << 20,
            },
            shutdown_grace: Duration::from_secs(3),
            drives: 0,
            coordination: Some(CoordinationConfig {
                group: "drive-owner".into(),
                validity: Duration::from_secs(4),
            }),
        };
        let store = RaftStore::open(&dir.join("raft.db"), &voters).unwrap();
        let config = config.clone();
        let net = Box::new(RestartableNetwork(peers.clone()));
        let join = std::thread::spawn(move || {
            multilib::run(cfg, config, store, net, None, sender, inbox, runtimes)
        });
        (join, server, monitor)
    };
    for id in voters {
        let (join, server, monitor) = start(id, listeners.remove(&id));
        joins.insert(id, join);
        servers.insert(id, server.unwrap());
        management.insert(id, monitor.unwrap());
    }
    let drive_status = |node: u64, index: usize| {
        let path = format!("/libraries/{}/admin/drives/{}", f.serial, serials[index]);
        let namespace = format!(
            "x-tapers-catalog-namespace: {}\r\n",
            f.route.route.namespace
        );
        let response = management[&node].request("GET", &path, Some(&namespace));
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
        let payload: serde_json::Value = serde_json::from_slice(&response.2).unwrap();
        payload["item"].clone()
    };
    let wait_status = |node, index, predicate: &dyn Fn(&serde_json::Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = drive_status(node, index);
            if predicate(&state) {
                break state;
            }
            assert!(
                Instant::now() < deadline,
                "驱动器 {index} 未取得所需状态: {state}\n{}",
                fs::read_to_string(f.root.join(format!("drive-node-{node}/status.json")))
                    .unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let get = |index: usize, headers: Option<&str>| {
        let bucket = s3::bucket_name(
            &f.serial,
            &f.pools[usize::from(index == 2 && !write_yield)].to_string(),
        );
        let path = format!("/{bucket}/file-{index}");
        if write_yield {
            servers[&73].request_body_with_timeout("GET", &path, headers, &[], SLOW_HTTP_TIMEOUT)
        } else {
            servers[&73].request("GET", &path, headers)
        }
    };
    let expect_body = |index| {
        let response = get(index, None);
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
        assert_eq!(response.2, format!("content-{index}").as_bytes());
    };
    let native_path = format!(
        "/v1/fdb/files/{}?pool={}&path=L2ZpbGUtMA",
        f.serial, f.pools[0]
    );
    let native_get = |headers| servers[&73].request("GET", &native_path, headers);
    let expect_native_body = || {
        let response = native_get(None);
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
        assert_eq!(response.2, b"content-0");
    };
    if scenario == Scenario::NativeWrite {
        use tape_rs::client::fdb::FdbClient;
        wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 71);
        let client = FdbClient::new([addresses[&73].clone()]).unwrap();
        let pool = f.pools[0];
        let parent = client.stat(&f.serial, pool, "/").unwrap().unwrap();
        let condition = UploadCondition::Create {
            namespace: f.route.route.namespace,
            parent: parent["id"].as_str().unwrap().parse().unwrap(),
        };
        let source = f.root.join("native-upload-source");
        let journal = f.root.join("native-upload-journal");
        let path = "/native-drive-write";
        let body = b"native-drive-body";
        fs::write(&source, body).unwrap();
        let prepared = client
            .prepare_file(
                &f.serial,
                pool,
                path,
                &source,
                condition,
                Some(BARCODES[0]),
                &journal,
            )
            .unwrap();
        assert!(writes.arrival.lock().unwrap().is_empty());
        let until = Instant::now() + Duration::from_secs(15);
        let committed = loop {
            match client.upload_saved(&journal) {
                Ok(done) => break done,
                Err(error) if Instant::now() < until => {
                    assert!(
                        matches!(error, tape_rs::client::ClientError::Indeterminate(_)),
                        "{error}"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => panic!("原上传未能完成：{error}"),
            }
        };
        assert_eq!(committed.details()["barcode"], BARCODES[0]);
        assert_eq!(committed.details()["version"], 1);
        assert_eq!(
            client.upload_receipt(&prepared).unwrap().unwrap(),
            committed.details().clone()
        );
        assert_eq!(
            client.upload_saved(&journal).unwrap().operation(),
            committed.operation()
        );
        let target = f.root.join("verified-native-download");
        client.download_new(&f.serial, pool, path, &target).unwrap();
        assert_eq!(fs::read(target).unwrap(), body);
        assert_eq!(
            writes
                .arrival
                .lock()
                .unwrap()
                .iter()
                .filter(|(node, drive, data)| { *node == 71 && *drive == 0 && data == body })
                .count(),
            1
        );
    } else if scenario.writes() {
        wait_status(71, 0, &|s| s["state"] == "ready" && s["owner"] == 71);
        wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 71);
        let bucket = s3::bucket_name(&f.serial, &f.pools[0].to_string());
        let path = format!("/{bucket}/drive-put");
        let reply = servers[&73].request_body_raw_headers(
            "PUT",
            &path,
            Some("Content-Length: 7\r\nIf-None-Match: *\r\n"),
            b"archive",
        );
        assert_eq!(reply.0, 200, "{}", String::from_utf8_lossy(&reply.2));
        let readback = servers[&73].request("GET", &path, None);
        assert_eq!(readback.0, 200, "{}", String::from_utf8_lossy(&readback.2));
        assert_eq!(readback.2, b"archive");
        let original_receipt = |key: &str, headers: &str| {
            let wire = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("x-tapers-fdb-write")
                        .then(|| value.trim())
                })
                .expect("原上传身份");
            let request = format!("x-tapers-fdb-write: {wire}\r\n");
            let encoded = base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                format!("/{key}"),
            );
            management[&73].request(
                "GET",
                &format!(
                    "/v1/fdb/upload-receipts/{}?pool={}&path={encoded}",
                    f.serial, f.pools[0]
                ),
                Some(&request),
            )
        };
        let original = original_receipt("drive-put", &reply.1);
        assert_eq!(original.0, 200, "{}", String::from_utf8_lossy(&original.2));
        let original: serde_json::Value = serde_json::from_slice(&original.2).unwrap();
        assert_eq!(original["barcode"], BARCODES[0]);
        assert_eq!(original["generation"], 3);
        assert_eq!(original["version"], 1);
        if scenario == Scenario::WriteLoaded {
            let path = format!("/{bucket}/drive-ranges");
            let body = vec![71; 6 << 20];
            let headers = format!("Content-Length: {}\r\n", body.len());
            let put = servers[&73].request_body_with_timeout(
                "PUT",
                &path,
                Some(&headers),
                &body,
                SLOW_HTTP_TIMEOUT,
            );
            assert_eq!(put.0, 200, "{}", String::from_utf8_lossy(&put.2));
            let complete = servers[&73].request("GET", &path, None);
            assert_eq!(complete.2, body);
            let first = servers[&73].request("GET", &path, Some("Range: bytes=0-2097151\r\n"));
            assert_eq!(first.0, 206);
            assert_eq!(first.2, body[..2 << 20]);
            let start = reads.range_commands.lock().unwrap().len();
            let second =
                servers[&73].request("GET", &path, Some("Range: bytes=2097152-4194303\r\n"));
            assert_eq!(second.0, 206);
            assert_eq!(second.2, body[2 << 20..4 << 20]);
            let trace = reads.range_commands.lock().unwrap()[start..].to_vec();
            assert_eq!(trace.iter().filter(|op| **op == 0x08).count(), 32);
            assert!(trace.contains(&0x34));
            assert!(
                trace
                    .iter()
                    .all(|op| !matches!(op, 0x01 | 0x11 | 0x1b | 0x92 | 0xa5))
            );
        }
        if let Some(fdb) = isolated_fdb.as_ref() {
            let response = servers[&73].request_body_with_timeout(
                "PUT",
                &format!("/{bucket}/fdb-fault"),
                Some("Content-Length: 9\r\n"),
                b"fdb-fault",
                SLOW_HTTP_TIMEOUT,
            );
            assert_eq!(response.0, 503, "{}", String::from_utf8_lossy(&response.2));
            assert!(writes.fdb_paused.load(Ordering::SeqCst));
            assert_eq!(writes.mutations_while_paused.load(Ordering::SeqCst), 0);
            assert!(
                writes
                    .arrival
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, body)| body == b"fdb-fault")
            );
            kill(fdb.0, Signal::SIGCONT).unwrap();
            writes.fdb_paused.store(false, Ordering::SeqCst);
            let receipt = original_receipt("fdb-fault", &response.1);
            assert_eq!(receipt.0, 202, "{}", String::from_utf8_lossy(&receipt.2));
            let spool = f.root.join("drive-node-71/SIMDRV0000.fdb-uploads");
            assert!(
                fs::read_dir(spool)
                    .unwrap()
                    .filter_map(std::result::Result::ok)
                    .any(|entry| fs::read(entry.path().join("body")).as_deref().ok()
                        == Some(b"fdb-fault"))
            );
        }
        if scenario == Scenario::WriteRecovery {
            let old = drive_status(71, 0);
            wait_status(72, 1, &|s| s["state"] == "ready");
            paths[&(73, 0)].store(true, Ordering::SeqCst);
            writes.lose_s4_reply.store(true, Ordering::SeqCst);
            let reply = servers[&73].request_body_raw_headers(
                "PUT",
                &format!("/{bucket}/original"),
                Some("Content-Length: 13\r\nIf-None-Match: *\r\n"),
                b"original-body",
            );
            assert_eq!(reply.0, 503, "{}", String::from_utf8_lossy(&reply.2));
            expect_body(1);
            let next = wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 73);
            assert_ne!(next["owner_epoch"], old["owner_epoch"]);
            let receipt = original_receipt("original", &reply.1);
            assert_eq!(receipt.0, 200, "{}", String::from_utf8_lossy(&receipt.2));
            let body: serde_json::Value = serde_json::from_slice(&receipt.2).unwrap();
            assert_eq!(body["version"], 1);
            assert_eq!(body["generation"], 4);
            assert_eq!(body["barcode"], BARCODES[0]);
            assert_eq!(original_receipt("original", &reply.1).2, receipt.2);
            let get = servers[&73].request("GET", &format!("/{bucket}/original"), None);
            assert_eq!(get.0, 200, "{}", String::from_utf8_lossy(&get.2));
            assert_eq!(get.2, b"original-body");
            let stale = format!(
                "x-tapers-forwarded: 1\r\nx-tapers-write-drive: {}\r\nx-tapers-write-drive-round: {}\r\nx-tapers-write-volume: {}\r\nContent-Length: 13\r\n",
                serials[0],
                old["owner_epoch"].as_u64().unwrap(),
                old["volume"].as_str().unwrap(),
            );
            let rejected = servers[&73].request_body(
                "PUT",
                &format!("/{bucket}/original"),
                Some(&stale),
                b"original-body",
            );
            assert_eq!(rejected.0, 503);
            assert_eq!(
                writes
                    .arrival
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, _, body)| body == b"original-body")
                    .count(),
                1
            );
        }
        if scenario == Scenario::WriteRecovery {
            let mut client = std::net::TcpStream::connect(&servers[&73].address).unwrap();
            write!(client, "PUT /{bucket}/lost-http HTTP/1.1\r\nHost: test\r\nContent-Length: 14\r\n\r\npublished-body").unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            let wire = loop {
                if let Some(wire) = writes.lost_http_ack.lock().unwrap().take() {
                    break wire;
                }
                assert!(Instant::now() < deadline, "S3 上传未到达已发布回执阶段");
                std::thread::sleep(Duration::from_millis(25));
            };
            client.set_nonblocking(true).unwrap();
            assert_eq!(
                client.read(&mut [0; 1]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            drop(client);
            let headers = format!("x-tapers-fdb-write: {wire}");
            let receipt = original_receipt("lost-http", &headers);
            assert_eq!(receipt.0, 200, "{}", String::from_utf8_lossy(&receipt.2));
            assert_eq!(receipt.2, original_receipt("lost-http", &headers).2);
            let get = servers[&73].request("GET", &format!("/{bucket}/lost-http"), None);
            assert_eq!(get.0, 200);
            assert_eq!(get.2, b"published-body");
            assert_eq!(
                writes
                    .arrival
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, _, body)| body == b"published-body")
                    .count(),
                1
            );
        }
        if write_yield {
            let faults = scenario == Scenario::WriteYieldFault;
            let takeover = scenario == Scenario::WriteYieldTakeover;
            wait_status(73, 1, &|s| s["state"] == "ready" && s["owner"] == 72);
            let send = |key: &str, body: &[u8]| {
                servers[&73].request_body_with_timeout(
                    "PUT",
                    &format!("/{bucket}/{key}"),
                    Some(&format!("Content-Length: {}\r\n", body.len())),
                    body,
                    SLOW_HTTP_TIMEOUT,
                )
            };
            let seen = |body: &[u8]| {
                let (_arrival, timeout) = writes
                    .progress
                    .wait_timeout_while(
                        writes.arrival.lock().unwrap(),
                        Duration::from_secs(6),
                        |events| !events.iter().any(|(_, _, data)| data == body),
                    )
                    .unwrap();
                assert!(!timeout.timed_out(), "写带未开始 {body:?}");
            };
            let release = |drive: usize| {
                *writes.released.lock().unwrap() |= 1 << drive;
                writes.release.notify_all();
            };
            let receipt = std::thread::scope(|scope| {
                let left = scope.spawn(|| send("inflight-left", b"yield-a"));
                seen(b"yield-a");
                let right = scope.spawn(|| send("inflight-right", b"yield-b"));
                seen(b"yield-b");
                assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[1]));
                let queued = (!faults).then(|| scope.spawn(|| send("postponed", b"postponed")));
                if queued.is_some() {
                    let path = f.root.join("drive-node-71/SIMDRV0000.fdb-uploads");
                    let deadline = Instant::now() + Duration::from_secs(4);
                    loop {
                        if fs::read_dir(&path)
                            .unwrap()
                            .filter_map(std::result::Result::ok)
                            .any(|e| {
                                e.path().join("request.json").is_file()
                                    && fs::read(e.path().join("body"))
                                        .is_ok_and(|body| body == b"postponed")
                            })
                        {
                            break;
                        }
                        assert!(Instant::now() < deadline, "等待上传暂存完成");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                let waited = Instant::now();
                let get1 = scope.spawn(|| get(2, None));
                let get2 = (!faults).then(|| scope.spawn(|| get(2, None)));
                let waiting = wait_status(73, 0, &|s| s["recall"]["state"] == "waiting");
                assert!(waited.elapsed() >= Duration::from_millis(4900));
                assert!(changer.moves.lock().unwrap().is_empty());
                assert!(!left.is_finished() && !right.is_finished());
                if takeover {
                    changer_paths[&73].store(false, Ordering::SeqCst);
                    changer_paths[&72].store(true, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(6);
                    while !reservation::read_status(&f.library.changer())
                        .unwrap()
                        .holder
                        .is_some_and(|(key, _)| ReservationKey(key).node() == 72)
                    {
                        assert!(Instant::now() < deadline, "新机械手 owner 未接管");
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    assert_eq!(drive_status(73, 0)["recall"], waiting["recall"]);
                    assert!(changer.moves.lock().unwrap().is_empty());
                }
                if faults {
                    writes.lose_s4_reply.store(true, Ordering::SeqCst);
                } else {
                    release(1);
                    let right = right.join().unwrap();
                    assert_eq!(right.0, 200, "{}", String::from_utf8_lossy(&right.2));
                    let receipt = original_receipt("inflight-right", &right.1);
                    assert_eq!(receipt.0, 200);
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&receipt.2).unwrap()["barcode"],
                        BARCODES[1]
                    );
                    assert!(changer.moves.lock().unwrap().is_empty());
                    assert!(!left.is_finished());
                    release(0);
                    let left = left.join().unwrap();
                    assert_eq!(left.0, 200, "{}", String::from_utf8_lossy(&left.2));
                    assert_eq!(original_receipt("inflight-left", &left.1).0, 200);
                    let queued = queued.unwrap().join().unwrap();
                    assert_eq!(queued.0, 503, "{}", String::from_utf8_lossy(&queued.2));
                    for reply in [get1.join().unwrap(), get2.unwrap().join().unwrap()] {
                        assert_eq!(reply.0, 200, "{}", String::from_utf8_lossy(&reply.2));
                        assert_eq!(reply.2, b"content-2");
                    }
                    return Some(queued.1);
                }
                release(0);
                let left = left.join().unwrap();
                assert_eq!(left.0, 503);
                assert_eq!(original_receipt("inflight-left", &left.1).0, 202);
                assert!(changer.moves.lock().unwrap().is_empty());
                release(1);
                let right = right.join().unwrap();
                assert_eq!(right.0, 200, "{}", String::from_utf8_lossy(&right.2));
                paths[&(73, 0)].store(true, Ordering::SeqCst);
                wait_status(73, 0, &|s| s["owner"] == 73 && s["state"] == "ready");
                assert_eq!(original_receipt("inflight-left", &left.1).0, 200);
                let reply = get1.join().unwrap();
                assert_eq!(reply.0, 200, "{}", String::from_utf8_lossy(&reply.2));
                assert_eq!(reply.2, b"content-2");
                assert_eq!(
                    writes
                        .arrival
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(_, _, body)| body == b"yield-a")
                        .count(),
                    1
                );
                None
            });
            if let Some(headers) = receipt {
                let deadline = Instant::now() + Duration::from_secs(18);
                loop {
                    let receipt = original_receipt("postponed", &headers);
                    if receipt.0 == 200 {
                        let receipt: serde_json::Value =
                            serde_json::from_slice(&receipt.2).unwrap();
                        assert_eq!(receipt["barcode"], BARCODES[0]);
                        break;
                    }
                    assert_eq!(receipt.0, 202, "{receipt:?}");
                    assert!(Instant::now() < deadline, "原上传尚未在原卷继续");
                    std::thread::sleep(Duration::from_millis(30));
                }
                assert_eq!(changer.moves.lock().unwrap().len(), 4);
                if takeover {
                    assert!(
                        changer
                            .moves
                            .lock()
                            .unwrap()
                            .iter()
                            .all(|(node, _, _)| *node == 72)
                    );
                }
                assert_eq!(f.library.loaded_barcode(0).as_deref(), Some(BARCODES[0]));
                assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[1]));
                let again = servers[&73].request("GET", &format!("/{bucket}/postponed"), None);
                assert_eq!(again.0, 200);
                assert_eq!(again.2, b"postponed");
                let original =
                    servers[&73].request("GET", &format!("/{bucket}/inflight-left"), None);
                assert_eq!(original.0, 200);
                assert_eq!(original.2, b"yield-a");
                assert_eq!(
                    writes
                        .arrival
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(_, _, body)| body == b"postponed")
                        .count(),
                    1
                );
            }
        }
        if matches!(scenario, Scenario::WriteParallel | Scenario::WriteCold) {
            let ready = if cold { "idle" } else { "ready" };
            wait_status(72, 1, &|s| s["state"] == ready && s["owner"] == 72);
            wait_status(73, 1, &|s| s["state"] == ready && s["owner"] == 72);
            let put = |key: &str, body: &[u8]| {
                let response = servers[&73].request_body(
                    "PUT",
                    &format!("/{bucket}/{key}"),
                    Some(&format!(
                        "Content-Length: {}\r\nIf-None-Match: *\r\n",
                        body.len()
                    )),
                    body,
                );
                assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
            };
            put("low", b"low-load");
            assert_eq!(
                writes.arrival.lock().unwrap().as_slice(),
                &[(71, 0, b"archive".to_vec()), (71, 0, b"low-load".to_vec()),]
            );
            let left = if cold { "left" } else { "shared/left" };
            std::thread::scope(|scope| {
                let primary = scope.spawn(|| put(left, b"parallel-a"));
                let arrival = writes.arrival.lock().unwrap();
                let (arrival, timeout) = writes
                    .progress
                    .wait_timeout_while(arrival, Duration::from_secs(6), |events| {
                        !events.iter().any(|(_, _, body)| body == b"parallel-a")
                    })
                    .unwrap();
                assert!(!timeout.timed_out(), "原写带未开始");
                drop(arrival);
                if !cold {
                    let competing = servers[&73].request_body(
                        "PUT",
                        &format!("/{bucket}/{left}"),
                        Some("Content-Length: 9\r\nIf-None-Match: *\r\n"),
                        b"name-race",
                    );
                    assert!(
                        matches!(competing.0, 409 | 412 | 503),
                        "同键原请求预约被绕过：{competing:?}"
                    );
                    let competing_parent = servers[&73].request_body(
                        "PUT",
                        &format!("/{bucket}/shared/child"),
                        Some("Content-Length: 9\r\nIf-None-Match: *\r\n"),
                        b"name-race",
                    );
                    assert!(
                        matches!(competing_parent.0, 409 | 503),
                        "跨驱共享父目录预约被绕过：{competing_parent:?}"
                    );
                }
                put("right", b"parallel-b");
                primary.join().unwrap();
            });
            assert_eq!(
                &writes.arrival.lock().unwrap()[2..],
                &[
                    (71, 0, b"parallel-a".to_vec()),
                    (72, 1, b"parallel-b".to_vec()),
                ]
            );
            if cold {
                let moves = changer.moves.lock().unwrap();
                assert_eq!(moves.len(), 1);
                assert_eq!(moves[0].0, 73);
                assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[1]));
            }
            if !cold {
                put("shared/child", b"after-parent");
                let reply = servers[&73].request("GET", &format!("/{bucket}/shared/child"), None);
                assert_eq!(reply.0, 200);
                assert_eq!(reply.2, b"after-parent");
            }
            for (key, body) in [(left, b"parallel-a"), ("right", b"parallel-b")] {
                let reply = servers[&73].request("GET", &format!("/{bucket}/{key}"), None);
                assert_eq!(reply.0, 200, "{}", String::from_utf8_lossy(&reply.2));
                assert_eq!(reply.2, body);
            }
        }
    } else if scenario == Scenario::MovedDriveFailover {
        wait_status(73, 0, &|s| s["state"] == "idle" && s["owner"] == 71);
        *changer.drive_handoff.lock().unwrap() = Some(DrivePathHandoff {
            original: paths[&(71, 0)].clone(),
            successor: paths[&(73, 0)].clone(),
        });
        expect_body(0);
        wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 73);
        assert_eq!(changer.moves.lock().unwrap().len(), 1);
        assert_eq!(f.library.loaded_barcode(0).as_deref(), Some(BARCODES[0]));
    } else if scenario == Scenario::CatalogCold {
        wait_status(73, 0, &|s| s["state"] == "idle" && s["owner"] == 71);
        wait_status(73, 1, &|s| s["state"] == "idle" && s["owner"] == 72);
        assert!(changer.moves.lock().unwrap().is_empty());
        let before = reads.index_reads.load(Ordering::Relaxed);
        expect_body(0);
        assert_eq!(changer.moves.lock().unwrap().len(), 1);
        assert_eq!(
            reads.index_reads.load(Ordering::Relaxed),
            before,
            "从槽位召回后的 S3 GET 必须直接读取正文，不能扫描 LTFS 索引"
        );
        let bucket = s3::bucket_name(&f.serial, &f.pools[0].to_string());
        let imported = servers[&73].request("GET", &format!("/{bucket}/imported"), None);
        assert_eq!(imported.0, 200);
        assert_eq!(imported.2, b"imported payload");
        let window_enabled = std::env::var("TAPE_RS_WHOLE_READ_PR_WINDOW").as_deref() == Ok("4");
        let batches_between_checks = |start: usize| {
            reads.range_commands.lock().unwrap()[start..]
                .iter()
                .copied()
                .filter(|op| matches!(op, 0x08 | 0x5e))
                .collect::<Vec<_>>()
                .split(|op| *op == 0x5e)
                .map(<[_]>::len)
                .max()
                .unwrap_or_default()
        };
        let fixed = reads.fixed_reads.load(Ordering::Relaxed);
        let trace_start = reads.range_commands.lock().unwrap().len();
        let path = format!("/{bucket}/batched");
        let batched = servers[&73].request("GET", &path, None);
        assert_eq!(batched.0, 200);
        assert_eq!(batched.2, batched_payload());
        if window_enabled {
            assert!(
                batches_between_checks(trace_start) > 1,
                "整对象正文读取窗口必须有相邻 READ"
            );
        }
        let whole_batches = match std::env::var("TAPE_RS_WHOLE_READ_BATCH_MIB").as_deref() {
            Ok("4" | "8") => 3,
            _ => 6,
        };
        assert_eq!(
            reads.fixed_reads.load(Ordering::Relaxed) - fixed,
            whole_batches
        );

        let start = 2 << 20;
        let end = 12 << 20;
        let etag = batched
            .1
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .expect("原对象响应缺少 ETag");
        let headers = |tag| format!("Range: bytes={start}-{}\r\nIf-Match: {tag}\r\n", end - 1);
        let resumed = || servers[&72].request("GET", &path, Some(&headers(etag)));
        let fixed = reads.fixed_reads.load(Ordering::Relaxed);
        let rejected = servers[&72].request("GET", &path, Some(&headers("\"stale\"")));
        assert_eq!(rejected.0, 412);
        assert_eq!(reads.fixed_reads.load(Ordering::Relaxed), fixed);

        let trace_start = reads.range_commands.lock().unwrap().len();
        let range = resumed();
        assert_eq!(range.0, 206);
        assert_eq!(range.2, batched.2[start..end]);
        assert_eq!(reads.fixed_reads.load(Ordering::Relaxed) - fixed, 5);
        let batches = batches_between_checks(trace_start);
        if window_enabled {
            assert!(
                (2..=4).contains(&batches),
                "Range READ 的 PR 窗口无效：{batches}"
            );
        } else {
            assert_eq!(batches, 1, "默认逐条复核 Range READ");
        }
        let native_batched = format!(
            "/v1/fdb/files/{}?pool={}&path=L2JhdGNoZWQ",
            f.serial, f.pools[0]
        );
        let trace_start = reads.range_commands.lock().unwrap().len();
        let native_range = servers[&72].request(
            "GET",
            &native_batched,
            Some(&format!("Range: bytes={start}-{}\r\n", end - 1)),
        );
        assert_eq!(native_range.0, 206);
        assert_eq!(native_range.2, batched.2[start..end]);
        assert_eq!(batches_between_checks(trace_start), 1);
        reads.short_fixed_after.store(2, Ordering::Relaxed);
        let fixed = reads.fixed_reads.load(Ordering::Relaxed);
        let range = resumed();
        assert_eq!(range.0, 206);
        assert_eq!(range.2, batched.2[start..end]);
        assert_eq!(reads.fixed_reads.load(Ordering::Relaxed) - fixed, 2);
        reads.short_fixed_after.store(2, Ordering::Relaxed);
        let fixed = reads.fixed_reads.load(Ordering::Relaxed);
        let recovered = servers[&73].request("GET", &format!("/{bucket}/batched"), None);
        assert_eq!(
            recovered.0,
            200,
            "{}",
            String::from_utf8_lossy(&recovered.2)
        );
        assert_eq!(recovered.2, batched.2);
        assert_eq!(reads.fixed_reads.load(Ordering::Relaxed) - fixed, 2);
        assert_eq!(reads.index_reads.load(Ordering::Relaxed), before);
        reads.corrupt_body.store(true, Ordering::Relaxed);
        let corrupt = get(0, None);
        assert_eq!(corrupt.0, 503, "摘要不符时不能返回成功正文");
        assert_eq!(reads.index_reads.load(Ordering::Relaxed), before);
        reads.corrupt_body.store(false, Ordering::Relaxed);
        let read_attempts = reads.body_reads.load(Ordering::Relaxed);
        assert_eq!(get(0, None).0, 503, "已经隔离的原副本不能再次读取");
        assert_eq!(reads.body_reads.load(Ordering::Relaxed), read_attempts);
        expect_body(1);
        if let Some(read_fdb_fault) = read_fdb_fault {
            let fd = isolated_fdb.as_ref().unwrap().0;
            let path = format!("/{bucket}/batched");
            let fixed = reads.fixed_reads.load(Ordering::Relaxed);
            let (reached, reading) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            *reads.fixed_read_gate.lock().unwrap() = Some(FixedReadGate {
                at: fixed + 3,
                reached,
                resume,
            });

            use std::io::{BufRead, BufReader};
            let mut client = std::net::TcpStream::connect(&servers[&73].address).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            let (extra, expected, status) = match read_fdb_fault {
                ReadFault::Whole => (String::new(), batched.2.as_slice(), 200),
                ReadFault::Range => (headers(etag), &batched.2[start..end], 206),
            };
            write!(
                client,
                "GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{extra}\r\n"
            )
            .unwrap();
            let mut wire = BufReader::new(client);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert_ne!(wire.read_line(&mut header).unwrap(), 0);
            }
            assert!(
                header.starts_with(&format!("HTTP/1.1 {status} ")),
                "{header}"
            );
            assert!(
                header
                    .to_ascii_lowercase()
                    .contains(&format!("content-length: {}", expected.len()))
            );
            let mut prefix = [0u8; 32];
            wire.read_exact(&mut prefix).unwrap();
            assert_eq!(prefix, expected[..prefix.len()]);
            reading.recv_timeout(Duration::from_secs(5)).unwrap();

            kill(fd, Signal::SIGSTOP).unwrap();
            std::thread::sleep(Duration::from_millis(1_200));
            let returned = Instant::now();
            release.send(()).unwrap();
            let mut suffix = Vec::new();
            if let Err(error) = wire.read_to_end(&mut suffix) {
                assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
            }
            assert!(returned.elapsed() < Duration::from_secs(3));
            assert!(prefix.len() + suffix.len() < expected.len());
            assert_eq!(reads.fixed_reads.load(Ordering::Relaxed), fixed + 3);
            kill(fd, Signal::SIGCONT).unwrap();
        } else if window_enabled {
            reads.lose_fixed_owner.store(true, Ordering::Relaxed);
            let lost = resumed();
            assert_eq!(lost.0, 503);
            let after_loss = reads.loss_trace_end.lock().unwrap().unwrap();
            let trace = reads.range_commands.lock().unwrap();
            let before_new_fence = trace[after_loss..].iter().take_while(|&&op| op != 0x5f);
            assert!(
                !before_new_fence.into_iter().any(|&op| op == 0x55),
                "旧执行者在正文 READ 失权后不得恢复块模式: {:x?}",
                &trace[after_loss..]
            );
        }
    } else if scenario == Scenario::Cold {
        wait_status(73, 0, &|s| s["state"] == "idle" && s["owner"] == 71);
        wait_status(73, 1, &|s| s["state"] == "idle" && s["owner"] == 72);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let buckets = servers[&73].request("GET", "/", None);
            let xml = String::from_utf8_lossy(&buckets.2);
            if buckets.0 == 200 {
                for pool in f.pools {
                    let bucket = s3::bucket_name(&f.serial, &pool.to_string());
                    assert!(xml.contains(&format!("<Name>{bucket}</Name>")), "{xml}");
                }
                break;
            }
            assert!(buckets.0 == 503 && Instant::now() < deadline, "{xml}");
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(get(0, Some("If-Match: \"stale\"\r\n")).0, 412);
        assert_eq!(get(0, Some("Range: bytes=200-\r\n")).0, 416);
        assert_eq!(native_get(Some("Range: bytes=200-\r\n")).0, 416);
        assert_eq!(native_get(Some("X-Tapers-Forwarded: 1\r\n")).0, 503);
        assert!(changer.moves.lock().unwrap().is_empty());
        expect_native_body();
        let range = native_get(Some("Range: bytes=2-5\r\n"));
        assert_eq!((range.0, range.2.as_slice()), (206, b"nten".as_slice()));
        std::thread::scope(|scope| {
            scope.spawn(|| expect_body(0));
            scope.spawn(|| expect_body(1));
        });
        let loaded = [
            f.library.loaded_barcode(0).unwrap(),
            f.library.loaded_barcode(1).unwrap(),
        ];
        assert!(loaded.contains(&BARCODES[0].to_string()));
        assert!(loaded.contains(&BARCODES[1].to_string()));
        let moves = changer.moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 2);
        assert!(moves.iter().all(|(node, _, _)| *node == 73));
        assert_ne!(moves[0].1, moves[1].1);
        assert_ne!(moves[0].2, moves[1].2);

        // A third tape requires closing one read session before returning its cartridge.
        expect_body(0);
        expect_body(2);
        let moves = changer.moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 4);
        assert_eq!(moves[2].1, moves[3].2);
        assert!(moves.iter().all(|(node, _, _)| *node == 73));
        assert_eq!(f.library.loaded_barcode(0).as_deref(), Some(BARCODES[0]));
        assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[2]));
        let status = get(3, None);
        assert_eq!(status.0, 503);
        assert_eq!(
            changer.moves.lock().unwrap().len(),
            4,
            "LTO-9 不应进入 LTO-8 驱动器"
        );
    } else if scenario == Scenario::ColdMountLimit {
        wait_status(73, 0, &|s| s["state"] == "idle" && s["owner"] == 71);
        wait_status(73, 1, &|s| s["state"] == "idle" && s["owner"] == 72);
        expect_body(0);
        expect_body(3);
        assert!(f.library.loaded_barcode(0).is_none());
        assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[3]));
        let moves = changer.moves.lock().unwrap();
        assert_eq!(moves.len(), 3);
        assert_eq!(moves[0], (73, moves[1].2, moves[1].1));
        assert_ne!(moves[0].2, moves[2].2);
    } else if scenario == Scenario::ChangerFailover {
        wait_status(72, 1, &|s| s["state"] == "ready");
        changer.hide_postcondition.store(true, Ordering::SeqCst);
        changer.lose_owner.store(true, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let cold_get = scope.spawn(expect_native_body);
            let deadline = Instant::now() + Duration::from_secs(7);
            while changer.moves.lock().unwrap().is_empty() {
                assert!(Instant::now() < deadline, "原机械手没有发出移动");
                std::thread::sleep(Duration::from_millis(25));
            }
            let original = drive_status(73, 0)["recall"].clone();
            assert_eq!(original["state"], "unconfirmed");
            assert!(Uuid::parse_str(original["operation"].as_str().unwrap()).is_ok());
            changer_paths[&71].store(true, Ordering::SeqCst);
            expect_body(1);
            assert_eq!(drive_status(73, 1)["state"], "ready");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !reservation::read_status(&f.library.changer())
                .unwrap()
                .holder
                .is_some_and(|(key, _)| ReservationKey(key).node() == 71)
            {
                assert!(
                    Instant::now() < deadline,
                    "新机械手 owner 未隔离原 initiator"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(changer.moves.lock().unwrap().len(), 1);
            assert_eq!(drive_status(73, 0)["recall"], original);
            assert!(!cold_get.is_finished(), "库存不明时不得返回成功");
            changer.hide_postcondition.store(false, Ordering::SeqCst);
            cold_get.join().unwrap();
        });
        assert_eq!(changer.moves.lock().unwrap().as_slice().len(), 1);
        assert_eq!(f.library.loaded_barcode(0).as_deref(), Some(BARCODES[0]));
        assert_eq!(f.library.loaded_barcode(1).as_deref(), Some(BARCODES[1]));
        expect_body(0);
    } else {
        let left = wait_status(71, 0, &|s| s["state"] == "ready" && s["owner"] == 71);
        let right = wait_status(72, 1, &|s| s["state"] == "ready" && s["owner"] == 72);
        wait_status(73, 0, &|s| s == &left);
        wait_status(73, 1, &|s| s == &right);
        let old_round = left["owner_epoch"].as_u64().unwrap();
        let right_round = right["owner_epoch"].as_u64().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| expect_body(0));
            scope.spawn(|| expect_body(1));
        });
        assert_eq!(*reads.arrived.lock().unwrap(), 3);

        paths[&(71, 0)].store(false, Ordering::SeqCst);
        wait_status(73, 0, &|s| s["state"] != "ready");
        expect_body(1);
        assert_eq!(get(0, None).0, 503);

        // Restart on the same persistent Raft store and initiator, with no durable
        // proof that its earlier device commands were drained.
        peers.lock().unwrap()[&71]
            .send(NodeInput::Shutdown)
            .unwrap();
        joins.remove(&71).unwrap().join().unwrap().unwrap();
        paths[&(71, 0)].store(true, Ordering::SeqCst);
        let (join, _, _) = start(71, None);
        joins.insert(71, join);
        wait_status(73, 0, &|s| {
            s["owner"] == 71 && s["owner_epoch"].as_u64().is_some_and(|e| e > old_round)
        });
        assert_eq!(get(0, None).0, 503);
        reservation::verify_holder(&f.library.drive(0), ReservationKey::new(71, old_round))
            .unwrap();

        paths[&(71, 0)].store(false, Ordering::SeqCst);
        paths[&(73, 0)].store(true, Ordering::SeqCst);
        let next = wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 73);
        let new_round = next["owner_epoch"].as_u64().unwrap();
        assert!(new_round > old_round);
        reservation::verify_holder(&f.library.drive(0), ReservationKey::new(73, new_round))
            .unwrap();
        reservation::verify_holder(&f.library.drive(1), ReservationKey::new(72, right_round))
            .unwrap();
        assert_eq!(drive_status(73, 1), right);
        let stale =
            format!("x-tapers-forwarded: s3-fdb\r\nx-tapers-loaded-drive-round: {old_round}\r\n");
        assert_eq!(get(0, Some(&stale)).0, 503);
        expect_body(0);
        expect_body(1);
    }

    drop(servers);
    drop(management);
    for sender in peers.lock().unwrap().values() {
        sender.send(NodeInput::Shutdown).unwrap();
    }
    for join in joins.into_values() {
        join.join().unwrap().unwrap();
    }
    fs::remove_dir_all(f.root).unwrap();
}
