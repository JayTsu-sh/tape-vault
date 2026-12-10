//! 设备执行线程。只有它接触磁带设备；Raft 循环通过消息驱动它，它把结论发回去。
//!
//! 纪律：抢占预留只发生在收到 `Takeover` 时；持有期间一旦发现失去资格就停下并上报，
//! 绝不自行重新预留。是否再次接管由 Raft 层在重新当选、取得新轮次之后决定。

use std::io::{Cursor, Write};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use sha2::{Digest, Sha256};

#[path = "executor_management.rs"]
mod management;

use super::files::{FileService, TapeIdent, TapeLimits, catalog_of, is_directory};
use super::node::SharedStatus;
use super::permission::{GuardedTransport, Permission};
use super::state::FileRec;
use super::state::tape_state;
use crate::changer::commands::MediumChanger;
use crate::changer::element::ElementType;
use crate::error::{Result, TapeError};
use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
use crate::ltfs::recovery::TailKind;
use crate::ltfs::volume::{
    FormatProbe, LtfsVolume, ReadView, TailPolicy, VolumeSession, XATTR_DELETED_PATH,
    XATTR_POOL_NAME, XATTR_POOL_UUID, XATTR_VERSION, is_tombstone_path, probe_format,
    tombstone_path,
};
use crate::scsi::device::ScsiDevice;
use crate::scsi::inquiry::{enumerate_sg_nodes, read_unit_serial};
use crate::scsi::reservation::{self, FenceOutcome, ReservationKey, ownership_lost};
use crate::scsi::transport::TapeTransport;
use crate::tape::commands::TapeDrive;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Changer,
    Drive,
}

pub struct ManagedDevice {
    pub name: String,
    /// VPD 0x80 序列号。换带器用它把驱动器元素和设备对应起来
    pub serial: String,
    pub kind: DeviceKind,
    pub dev: Box<dyn TapeTransport + Send>,
}

/// 打开受管逻辑库的全部设备。每次接管重新打开一遍。
pub trait DeviceProvider: Send + Sync {
    fn open_all(&self) -> Result<Vec<ManagedDevice>>;

    /// 只发现配置的完整设备组，不注册 PR、不移动介质。不满足完整组时立即撤销准入。
    fn probe(&self) -> Result<usize> {
        let devices = self.open_all()?;
        let drives = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Drive)
            .count();
        if drives == 0 || !devices.iter().any(|d| d.kind == DeviceKind::Changer) {
            return Err(TapeError::NotReady(
                "执行候选需要完整的换带器和驱动器设备组".into(),
            ));
        }
        Ok(drives)
    }
}

/// 真实设备：按 VPD 0x80 序列号在 `/dev/sg*` 里定位，不依赖会变化的设备名。
pub struct SgProvider {
    pub changer_serial: Option<String>,
    pub changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
}

impl DeviceProvider for SgProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        self.open_paths(enumerate_sg_nodes()?)
    }
}

impl SgProvider {
    fn open_paths(&self, paths: Vec<std::path::PathBuf>) -> Result<Vec<ManagedDevice>> {
        let mut wanted: Vec<(String, DeviceKind)> = self
            .drive_serials
            .iter()
            .map(|s| (s.clone(), DeviceKind::Drive))
            .collect();
        if let Some(c) = &self.changer_serial {
            wanted.push((c.clone(), DeviceKind::Changer));
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let changer_port = self
            .changer_target_port
            .as_deref()
            .map(crate::scsi::inquiry::normalize_fc_target_port)
            .transpose()?;
        let mut found = Vec::new();
        for path in paths {
            let Some(p) = path.to_str() else { continue };
            // 被别的进程独占的设备（例如 IBM LTFS 自己的驱动器）会立即返回忙，跳过
            let Ok(dev) = ScsiDevice::open(p) else {
                continue;
            };
            let Some(serial) = read_unit_serial(&dev) else {
                continue;
            };
            if self.changer_serial.as_deref() == Some(serial.as_str()) && changer_port.is_none() {
                if crate::scsi::inquiry::fc_target_port(&path)?.is_some() {
                    return Err(TapeError::NotReady(
                        "FC 换带器必须配置 changer_target_port，禁止按 sg 顺序选择预留域".into(),
                    ));
                }
                if found
                    .iter()
                    .any(|d: &ManagedDevice| d.kind == DeviceKind::Changer)
                {
                    return Err(TapeError::NotReady(
                        "非 FC 换带器存在多个路径，无法确认统一预留域".into(),
                    ));
                }
            }
            if let Some(i) = wanted.iter().position(|(s, _)| *s == serial) {
                if wanted[i].1 == DeviceKind::Changer
                    && crate::scsi::inquiry::fc_target_port(&path)?.as_ref()
                        != changer_port.as_ref()
                {
                    continue;
                }
                let (s, kind) = wanted.remove(i);
                found.push(ManagedDevice {
                    name: format!("{} ({})", s, p),
                    serial: s,
                    kind,
                    dev: Box::new(dev),
                });
            }
        }
        if let Some((s, _)) = wanted.first() {
            return Err(TapeError::NotReady(format!(
                "找不到序列号为 {} 的设备（换带器须匹配 FC 目标端口 {:?}）",
                s, changer_port
            )));
        }
        Ok(found)
    }
}

/// Offline handoff runs outside the owner's service device allowlist.
/// Consult sysfs before opening any SG path, then still confirm VPD on the handle.
#[cfg(feature = "fdb")]
pub struct OfflineSgProvider(pub SgProvider);

#[cfg(feature = "fdb")]
impl DeviceProvider for OfflineSgProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        self.0.open_paths(self.selected_paths()?)
    }
}

#[cfg(feature = "fdb")]
impl OfflineSgProvider {
    fn selected_paths(&self) -> Result<Vec<std::path::PathBuf>> {
        let provider = &self.0;
        let expected_port = provider
            .changer_target_port
            .as_deref()
            .map(crate::scsi::inquiry::normalize_fc_target_port)
            .transpose()?;
        let mut selected = Vec::new();
        for path in enumerate_sg_nodes()? {
            let Some(serial) = crate::scsi::inquiry::sysfs_unit_serial(&path) else {
                continue;
            };
            if provider.changer_serial.as_deref() == Some(serial.as_str()) {
                if crate::scsi::inquiry::fc_target_port(&path)? == expected_port {
                    selected.push(path);
                }
            } else if provider.drive_serials.contains(&serial) {
                selected.push(path);
            }
        }
        Ok(selected)
    }

    /// Select only a single verified local path for a scoped runtime.
    pub fn open_scoped(&self) -> Result<Box<dyn TapeTransport + Send>> {
        let paths = self.selected_paths()?;
        if paths.len() != 1 {
            return Err(TapeError::NotReady("设备缺少唯一 FC/SCSI 路径".into()));
        }
        let mut found = self.0.open_paths(paths)?;
        if found.len() != 1 {
            return Err(TapeError::NotReady("驱动器级运行时须绑定单一设备".into()));
        }
        Ok(found.pop().expect("已验证唯一设备").dev)
    }
}

#[derive(Debug)]
pub enum ExecRequest {
    /// 由 Raft 循环安装本进程许可；必须在任何接管之前发送。
    AttachPermission { permission: Arc<Permission> },
    /// 本节点成为第 `round` 轮的执行者：隔离全部设备并回读确认。
    Takeover { round: u64 },
    /// `Fenced` 已被多数派确认：恢复卷、需要时收尾，然后开始服务。
    Recover { round: u64 },
    /// 不再是执行者（换届、作废）：立即停手，不做任何设备操作。
    /// `round` 指明要停的是哪一轮；执行线程若已在处理更新的一轮则忽略。`None` 表示无条件停。
    Stop { round: Option<u64>, reason: String },
    /// 文件服务有已完成的上传等待落带。
    Work,
    #[cfg(feature = "fdb")]
    ClaimLoadedWriter {
        round: u64,
        volume: uuid::Uuid,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    WriteLoadedDrive {
        round: u64,
        epoch: u64,
        intent: Box<crate::managed_catalog::ActiveFileRequest>,
        file: std::fs::File,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    /// 只读准备稳定上传身份；自动选池内卷，条码仅为可选约束。
    #[cfg(feature = "fdb")]
    FdbPrepare {
        spec: Box<crate::managed_catalog::ActiveUploadSpec>,
        barcode: Option<String>,
        reply: Sender<std::result::Result<crate::managed_catalog::ActiveFileIntent, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    LibraryHandoff {
        round: u64,
        operation: uuid::Uuid,
        deadline: Instant,
        reply: Sender<std::result::Result<crate::managed_catalog::LibraryHandoff, ReadError>>,
    },
    /// 显式 FDB 上传，身份由调用方保留用于结果未定重试。只有 FDB writer 接受。
    #[cfg(feature = "fdb")]
    FdbWrite {
        intent: Box<crate::managed_catalog::ActiveFileRequest>,
        file: std::fs::File,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    FdbReplicaRead {
        selection: Box<crate::managed_catalog::ReplicaRead>,
        reply: Sender<std::result::Result<std::fs::File, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    ReadLoadedDrive {
        round: u64,
        volume: uuid::Uuid,
        target: LoadedRead,
        reply: Sender<std::result::Result<std::fs::File, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    FdbReadRange {
        path: String,
        pool: uuid::Uuid,
        owner: Option<(u64, uuid::Uuid)>,
        request: super::fdb_read::range::RangeRequest,
        output: super::fdb_read::range::RangeOutput,
    },
    /// 已解析的池/驱动作用域，内部请求只能是 Read、ReadTo 或 Sync。
    Scoped {
        pool: String,
        lane: usize,
        request: Box<ExecRequest>,
    },
    /// 读出一个已提交文件的内容。
    Read {
        path: String,
        reply: Sender<std::result::Result<Vec<u8>, ReadError>>,
    },
    /// 分块写入调用方提供的临时文件；成功后交还句柄，慢客户端不阻塞设备线程。
    ReadTo {
        path: String,
        file: std::fs::File,
        reply: Sender<std::result::Result<std::fs::File, ReadError>>,
    },
    /// 显式同步：提交当前已完成批次并收束索引；轮次改变不能冒充成功。
    Sync {
        round: u64,
        reply: Sender<std::result::Result<(), String>>,
    },
    /// 计划停机：落带、退带、释放预留，然后经 `done` 回执。见 `shut_down`。
    Shutdown { done: Option<Sender<()>> },
}

#[cfg(feature = "fdb")]
#[derive(Debug)]
pub enum LoadedRead {
    File { path: String, pool: uuid::Uuid },
    Replica(Box<crate::managed_catalog::ReplicaRead>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// 此刻读不了，稍后重试即可：只有一个驱动器且写入侧正忙，或换带尚未完成。
    Busy(String),
    /// This upload is staged and will resume on its original volume.
    Deferred,
    Failed(String),
    /// 读取期间失去设备所有权，必须先终止本轮再交给客户端换节点。
    Lost(String),
}

impl ReadError {
    fn device(e: TapeError, context: &str) -> Self {
        let reason = format!("{}: {}", context, e);
        if ownership_lost(&e) {
            Self::Lost(reason)
        } else {
            Self::Failed(reason)
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Busy(s) => write!(f, "稍后重试: {}", s),
            ReadError::Deferred => write!(f, "原上传等待目标卷重新装载"),
            ReadError::Failed(s) | ReadError::Lost(s) => write!(f, "{}", s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Management {
        round: u64,
        command: super::state::Command,
    },
    FileTask {
        task: u64,
        round: u64,
        pool: String,
        path: String,
        status: String,
        generation: Option<u64>,
        reason: String,
    },
    Capability {
        drives: usize,
        eligible: bool,
    },
    Fenced {
        round: u64,
    },
    FenceFailed {
        round: u64,
        reason: String,
    },
    Serving {
        round: u64,
        summary: String,
    },
    /// 磁带状态变化（写满、到文件数上限、池标记不符、装载或格式化失败）。
    TapeState {
        round: u64,
        barcode: String,
        state: String,
    },
    /// 一次卷提交已经落带（或接管时读到了该带的完整列表，`full` 为真）。
    /// Raft 层据此把目录记录写进日志。
    Committed {
        round: u64,
        barcode: String,
        volume_uuid: String,
        generation: u64,
        files_total: u64,
        /// 索引里活着的字节
        bytes_used: u64,
        /// 带上实际写掉的字节（容量读数）；读不到时为 0
        bytes_written: u64,
        files: Vec<FileRec>,
        full: bool,
    },
    /// 持有期间失去资格（预留被抢占、设备复位、自检失败）。执行线程已停手。
    Lost {
        round: u64,
        reason: String,
    },
    /// 一盘带回收完毕：内容已全部搬到同池的其他带上，源带已重新格式化并写好池标记。
    Reclaimed {
        round: u64,
        barcode: String,
        volume_uuid: String,
        files: u64,
        bytes: u64,
    },
    /// 一次回收没做完就放弃了。`state` 是带该回到的状态：资源不够（驱动器数、装不上、
    /// 路径一直被占）退回 `appendable`；数据对不上、读不出来这类问题标成 `check`。
    /// 带绝不能留在 `reclaiming` 上——那个状态没有别的出口，而且带还会被继续写。
    ReclaimAbandoned {
        round: u64,
        barcode: String,
        reason: String,
        state: String,
    },
}

#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub node_id: u8,
    /// 服务期间每隔多久做一次工作：演示写入，或只做持有者自检。
    pub interval: Duration,
    /// 为真时周期性向卷里追加一个小文件，用来在故障切换时制造真实的写入活动。
    pub demo_write: bool,
    pub salvage: bool,
    /// 自动格式化空白带时用的块大小
    pub block_size: u32,
    /// 为读请求装载的带空闲这么久后卸回槽位
    pub read_idle: Duration,
}

struct Writer {
    drive: Option<usize>,
    session: Option<VolumeSession>,
    files: Arc<FileService>,
}

#[cfg(feature = "fdb")]
#[path = "executor_fdb_operation_guard.rs"]
pub(super) mod fdb_operation_guard;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_intake.rs"]
mod fdb_intake;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_inventory.rs"]
mod fdb_inventory;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_lifecycle.rs"]
mod fdb_lifecycle;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_loading.rs"]
mod fdb_loading;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_monitor.rs"]
pub(super) mod fdb_monitor;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_nodes.rs"]
mod fdb_nodes;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_reclaim.rs"]
mod fdb_reclaim;
#[cfg(feature = "fdb")]
pub(in crate::daemon) use fdb_reclaim::{
    FreshReclaimGroupIo, ObserveReclaimGroupIo, OriginalAttemptProbeIo,
};
#[cfg(all(test, feature = "fdb"))]
#[path = "executor_fdb_reclaim_spool_test_hook.rs"]
mod fdb_reclaim_spool_test_hook;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_rename.rs"]
mod fdb_rename;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_writing.rs"]
pub(super) mod fdb_writing;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_write_queue.rs"]
pub(super) mod fdb_write_queue;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_observations.rs"]
mod fdb_observations;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_rescan.rs"]
mod fdb_rescan;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_move.rs"]
mod fdb_move;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_assign.rs"]
mod fdb_assign;
#[cfg(feature = "fdb")]
#[path = "executor_fdb_initialize.rs"]
mod fdb_initialize;

#[cfg(all(test, feature = "fdb"))]
#[path = "executor_fdb_observations_fixture.rs"]
mod fdb_observations_fixture;

#[cfg(feature = "fdb")]
#[path = "executor_fdb_preflight.rs"]
mod fdb_preflight;
#[cfg(feature = "fdb")]
#[path = "executor_library_handoff.rs"]
mod library_handoff;
#[cfg(feature = "fdb")]
pub(crate) use library_handoff::OfflineLogicalLibraryInventory;
#[cfg(feature = "fdb")]
pub(super) use library_handoff::require_handoff_released;
#[cfg(feature = "fdb")]
pub use library_handoff::{
    activate_drive_ha_offline, activate_logical_library_offline, verify_library_release_offline,
};

struct Active {
    #[cfg(feature = "fdb")]
    fdb_monitor: fdb_monitor::Schedule,
    #[cfg(feature = "fdb")]
    fdb_reads: std::collections::BTreeMap<usize, fdb_loading::Mount>,
    #[cfg(feature = "fdb")]
    fdb_read_session: Option<super::fdb_read::ReadSession>,
    #[cfg(feature = "fdb")]
    fdb_reclaim_source_session: Option<Box<super::fdb_read::ReclaimSourceSession>>,
    #[cfg(feature = "fdb")]
    fdb_reclaim_format_source: Option<Box<fdb_reclaim::PreparedReclaimFormatSource>>,
    #[cfg(feature = "fdb")]
    fdb_pending_import: std::collections::BTreeSet<String>,
    files: Arc<FileService>,
    writers: Vec<Writer>,
    next_seq: Arc<std::sync::atomic::AtomicU64>,
    density_support: std::collections::BTreeMap<usize, std::collections::BTreeMap<u8, bool>>,
    deferred: std::collections::BTreeMap<String, Instant>,
    management: Option<(u64, bool)>,
    round: u64,
    key: ReservationKey,
    devices: Vec<ManagedDevice>,
    serving: bool,
    /// 正在服务的驱动器在 `devices` 里的下标
    drive: Option<usize>,
    write_session: Option<VolumeSession>,
    /// 为读请求装载的带：驱动器下标、条码、最近一次使用
    read: Option<(usize, String, Instant, Option<ReadView>)>,
    /// 本轮已写下的文件数，同时是版本号里的序号
    seq: u64,
    reclaim: Option<Reclaim>,
    /// 连续几个周期没能开始回收（装不上、没有空驱动器）
    reclaim_failures: u32,
    /// 刚放弃回收的带和放弃后过了几个周期：状态里的 `reclaiming` 要等 TapeState 应用后才消失，
    /// 这期间不要再拿它开工
    reclaim_given_up: Option<(String, u32)>,
    /// FDB media-reclaim：原 operation、汇总检查点摘要及连续未变轮数。
    #[cfg(feature = "fdb")]
    reclaim_copy_stall: Option<(String, [u8; 32], u32)>,
}

/// 正在进行的回收。状态在 Raft 里（磁带状态 `reclaiming`），这里只是本轮的工作现场：
/// 中途换届的话新执行者从状态里看到那盘带仍在回收，重新建一份工作现场接着干。
struct Reclaim {
    barcode: String,
    /// Physical completion reported; keep the job until TapeReclaimed is applied.
    completed: bool,
    /// 源带所在驱动器在 `devices` 里的下标
    drive: usize,
    /// 还没处理的路径，从末尾取
    todo: Vec<String>,
    /// 这一遍先跳过的（客户端正在重写同一个路径）
    retry: Vec<String>,
    passes: u32,
    /// 等目录把搬迁记录应用上来的周期数
    waits: u32,
    copied: u64,
    bytes: u64,
    /// 当前版本已经不在源带上、不用搬的
    superseded: u64,
}

/// 同一个路径反复被客户端重写时，回收最多让路这么多遍。
const RECLAIM_MAX_PASSES: u32 = 20;
/// 开始回收（装源带）连续失败这么多个周期就放弃，把带退回可写。
const RECLAIM_START_ATTEMPTS: u32 = 5;
/// 放弃之后最多等这么多个周期让 TapeState 应用；超过了就当提案丢了，重新来过。
const RECLAIM_GIVE_UP_GRACE: u32 = 10;
/// 搬完之后最多等目录应用这么多个工作周期（默认 3 秒一个，约 5 分钟）。
const RECLAIM_MAX_WAITS: u32 = 100;
/// FDB media-reclaim：连续这么多轮汇总检查点未变时记录诊断，不终止任务。
#[cfg(feature = "fdb")]
const RECLAIM_COPY_STALL_ROUNDS: u32 = 200;

pub fn run(
    provider: Box<dyn DeviceProvider>,
    opts: ExecOptions,
    rx: Receiver<ExecRequest>,
    tx: Sender<ExecEvent>,
    files: Arc<FileService>,
    status: SharedStatus,
) {
    let root_files = files.clone();
    let provider: Arc<dyn DeviceProvider> = Arc::from(provider);
    let mut permission: Option<Arc<Permission>> = None;
    struct ProbeStop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for ProbeStop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let probe_stop = ProbeStop(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let mut active: Option<Active> = None;
    let mut next_work = Instant::now() + opts.interval;
    loop {
        if let Some(a) = active.as_mut() {
            activate_writer(a, &root_files);
        }
        if let Some(a) = active.as_mut().filter(|a| a.serving)
            && let Err(reason) = management::drive(a, &opts, &files, &status, &tx)
        {
            let round = a.round;
            root_files.close_all(&reason);
            active = None;
            let _ = tx.send(ExecEvent::Lost { round, reason });
        }
        let mut wait = next_work.saturating_duration_since(Instant::now());
        // 有一批上传快到期时提前醒来
        if let Some(due) = active.as_ref().filter(|a| a.serving).and_then(|a| {
            root_files
                .lanes()
                .iter()
                .filter_map(|f| f.due_in(a.round))
                .min()
        }) {
            wait = wait.min(due);
        }
        let received = rx.recv_timeout(wait);
        let mut files = root_files.clone();
        let received = match received {
            Ok(ExecRequest::Scoped {
                pool,
                lane,
                request,
            }) => {
                if let Some(target) = root_files
                    .lanes()
                    .into_iter()
                    .find(|p| p.target_pool().as_deref() == Some(&pool) && p.lane_id() == lane)
                {
                    if let Some(a) = active.as_mut() {
                        activate_writer(a, &target);
                    }
                    files = target;
                } else {
                    match *request {
                        ExecRequest::Read { reply, .. } => {
                            let _ = reply.send(Err(ReadError::Busy("目标池已失效".into())));
                        }
                        ExecRequest::ReadTo { reply, .. } => {
                            let _ = reply.send(Err(ReadError::Busy("目标池已失效".into())));
                        }
                        ExecRequest::Sync { reply, .. } => {
                            let _ = reply.send(Err("目标池已失效".into()));
                        }
                        _ => {}
                    }
                    continue;
                }
                Ok(*request)
            }
            other => other,
        };
        if let Ok(ExecRequest::Read { path, .. } | ExecRequest::ReadTo { path, .. }) = &received
            && let Some(pool) = files.target_pool()
            && let Some(target) = root_files.select_pool(&pool, Some(path), true, false)
        {
            if let Some(a) = active.as_mut() {
                activate_writer(a, &target);
            }
            files = target;
        }
        match received {
            #[cfg(feature = "fdb")]
            Ok(
                ExecRequest::ClaimLoadedWriter { reply, .. }
                | ExecRequest::WriteLoadedDrive { reply, .. },
            ) => {
                let _ = reply.send(Err(ReadError::Busy("需要驱动器级写入执行器".into())));
            }
            #[cfg(feature = "fdb")]
            Ok(ExecRequest::FdbReadRange { output, .. }) => {
                output.complete(Err(ReadError::Failed("范围读取需要 FDB 执行器".into())));
            }
            #[cfg(feature = "fdb")]
            Ok(ExecRequest::LibraryHandoff { reply, .. }) => {
                let _ = reply.send(Err(ReadError::Failed("带库交还需要 FDB 执行器".into())));
            }
            #[cfg(feature = "fdb")]
            Ok(ExecRequest::FdbWrite { reply, .. }) => {
                let _ = reply.send(Err(ReadError::Failed("旧目录执行器禁止 FDB 上传".into())));
            }
            #[cfg(feature = "fdb")]
            Ok(ExecRequest::FdbPrepare { reply, .. }) => {
                let _ = reply.send(Err(ReadError::Failed(
                    "旧目录执行器禁止准备 FDB 上传".into(),
                )));
            }
            #[cfg(feature = "fdb")]
            Ok(
                ExecRequest::FdbReplicaRead { reply, .. }
                | ExecRequest::ReadLoadedDrive { reply, .. },
            ) => {
                let _ = reply.send(Err(ReadError::Failed("副本读取需要 FDB 执行器".into())));
            }
            Ok(ExecRequest::Scoped { .. }) => unreachable!("HTTP 不生成嵌套作用域"),
            Ok(ExecRequest::AttachPermission {
                permission: attached,
            }) => {
                if permission.is_some() || active.is_some() {
                    continue;
                }
                files.set_permission(attached.clone());
                permission = Some(attached);
                let (provider, tx, stop) = (provider.clone(), tx.clone(), probe_stop.0.clone());
                let interval = opts.interval.min(Duration::from_secs(1));
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        let event = match provider.probe() {
                            Ok(drives) => ExecEvent::Capability {
                                drives,
                                eligible: true,
                            },
                            Err(_) => ExecEvent::Capability {
                                drives: 0,
                                eligible: false,
                            },
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                        std::thread::sleep(interval);
                    }
                });
            }
            Ok(ExecRequest::Shutdown { done }) => {
                if let Some(a) = active.take() {
                    shut_down(a, &files, &tx);
                }
                if let Some(d) = done {
                    let _ = d.send(());
                }
                return;
            }
            // Raft 循环没了：不能再证明自己还有资格，立刻停手，也不去动设备
            Err(RecvTimeoutError::Disconnected) => return,
            Ok(ExecRequest::Stop { round, reason }) => {
                // 停手请求可能晚于更新一轮的接管请求到达：只停它指明的那一轮
                if round.is_some() && active.as_ref().map(|a| a.round) != round {
                    continue;
                }
                root_files.close_all(&reason);
                if let Some(a) = active.take() {
                    info!("执行线程: 停手（轮次 {}）: {}", a.round, reason);
                }
            }
            Ok(ExecRequest::Takeover { round }) => {
                root_files.close_all("正在接管");
                active = None;
                if status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .catalog_frozen_index
                    .is_some()
                {
                    let _ = tx.send(ExecEvent::FenceFailed {
                        round,
                        reason: "旧目录已冻结，必须使用 FDB owner 执行器".into(),
                    });
                    continue;
                }
                match takeover(
                    provider.as_ref(),
                    &opts,
                    round,
                    permission.as_ref(),
                    files.clone(),
                ) {
                    Ok(a) => {
                        active = Some(a);
                        let _ = tx.send(ExecEvent::Fenced { round });
                    }
                    Err(e) => {
                        warn!("执行线程: 轮次 {} 隔离失败: {}", round, e);
                        let _ = tx.send(ExecEvent::FenceFailed {
                            round,
                            reason: e.to_string(),
                        });
                    }
                }
            }
            Ok(ExecRequest::Recover { round }) => {
                let Some(a) = active.as_mut().filter(|a| a.round == round) else {
                    // 不能悄悄忽略：Raft 层正等着这一轮的结论
                    let reason = "执行线程没有该轮次的隔离状态".to_string();
                    warn!("执行线程: 轮次 {} 的恢复请求无法执行: {}", round, reason);
                    let _ = tx.send(ExecEvent::Lost { round, reason });
                    continue;
                };
                match ensure_writers(a, &opts, &root_files, &status, &tx) {
                    Ok(summary) => {
                        a.serving = true;
                        next_work = Instant::now() + opts.interval;
                        let _ = tx.send(ExecEvent::Serving { round, summary });
                    }
                    Err(e) => {
                        let reason = format!("恢复失败: {}", e);
                        root_files.close_all(&reason);
                        active = None;
                        let _ = tx.send(ExecEvent::Lost { round, reason });
                    }
                }
            }
            Ok(ExecRequest::Work) => {
                if active.as_ref().is_some_and(|a| a.management.is_some()) {
                    continue;
                }
                let Some(a) = active.as_mut().filter(|a| a.serving) else {
                    continue;
                };
                let mut worked = if root_files.lanes().iter().any(|f| f.requested()) {
                    ensure_writers(a, &opts, &root_files, &status, &tx)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                } else {
                    Ok(())
                };
                if worked.is_ok() {
                    worked = process_all_uploads(a, &tx, false, usize::MAX, None);
                }
                if worked.is_ok() {
                    worked = switch_writers(a, &opts, &root_files, &status, &tx);
                }
                if let Err(reason) = worked {
                    let round = a.round;
                    error!("执行线程: 轮次 {} 落带失败，放弃本轮: {}", round, reason);
                    root_files.close_all(&reason);
                    active = None;
                    let _ = tx.send(ExecEvent::Lost { round, reason });
                }
            }
            Ok(ExecRequest::Sync { round, reply }) => {
                if active.as_ref().is_some_and(|a| a.management.is_some()) {
                    let _ = reply.send(Err("管理维护期间同步未执行，请稍后重试".into()));
                    continue;
                }
                let result = match active.as_mut().filter(|a| a.serving && a.round == round) {
                    Some(a) if a.drive.is_some() && files.serving_round() == Some(round) => {
                        process_all_uploads(a, &tx, true, 1, files.target_pool().as_deref())
                            .and_then(|()| {
                                if files.serving_round() == Some(round) {
                                    Ok(())
                                } else {
                                    Err("同步期间执行轮次已失效".into())
                                }
                            })
                    }
                    _ => Err("同步目标未就绪或执行轮次已失效".into()),
                };
                if let Err(reason) = &result {
                    // 不继续使用可能部分提交的卷，也不把换届后的空队列当作旧同步成功。
                    if active.as_ref().is_some_and(|a| a.round == round) {
                        root_files.close_all(reason);
                        active = None;
                        let _ = tx.send(ExecEvent::Lost {
                            round,
                            reason: reason.clone(),
                        });
                    }
                }
                let _ = reply.send(result);
            }
            Ok(ExecRequest::Read { path, reply }) => {
                let was_serving = active.as_ref().is_some_and(|a| a.serving);
                let res = match active.as_mut().filter(|a| a.serving) {
                    Some(a) if a.management.is_none() => {
                        let mut out = Vec::new();
                        prepare_read(a, &opts, &files, &status, &tx, &path)
                            .and_then(|()| {
                                read_any(a, &opts, &files, &status, &tx, &path, &mut out)
                            })
                            .map(|_| out)
                    }
                    _ => Err(ReadError::Busy(
                        "本节点不在服务或正在执行管理维护".to_string(),
                    )),
                };
                if let Err(ReadError::Lost(reason)) = &res {
                    if let Some(a) = active.take() {
                        root_files.close_all(reason);
                        let _ = tx.send(ExecEvent::Lost {
                            round: a.round,
                            reason: reason.clone(),
                        });
                    }
                } else if was_serving && active.as_ref().is_some_and(|a| !a.serving) {
                    root_files.close_all("读取期间写入卷失效");
                    active = None;
                }
                let _ = reply.send(res);
            }
            Ok(ExecRequest::ReadTo {
                path,
                mut file,
                reply,
            }) => {
                let was_serving = active.as_ref().is_some_and(|a| a.serving);
                let res = match active.as_mut().filter(|a| a.serving) {
                    Some(a) if a.management.is_none() => {
                        prepare_read(a, &opts, &files, &status, &tx, &path)
                            .and_then(|()| {
                                read_any(a, &opts, &files, &status, &tx, &path, &mut file)
                            })
                            .map(|_| file)
                    }
                    _ => Err(ReadError::Busy(
                        "本节点不在服务或正在执行管理维护".to_string(),
                    )),
                };
                if let Err(ReadError::Lost(reason)) = &res {
                    if let Some(a) = active.take() {
                        root_files.close_all(reason);
                        let _ = tx.send(ExecEvent::Lost {
                            round: a.round,
                            reason: reason.clone(),
                        });
                    }
                } else if was_serving && active.as_ref().is_some_and(|a| !a.serving) {
                    root_files.close_all("读取期间写入卷失效");
                    active = None;
                }
                let _ = reply.send(res);
            }
            Err(RecvTimeoutError::Timeout) => {
                if active.as_ref().is_some_and(|a| a.management.is_some()) {
                    next_work = Instant::now() + opts.interval;
                    continue;
                }
                let Some(a) = active.as_mut().filter(|a| a.serving) else {
                    next_work = Instant::now() + opts.interval;
                    continue;
                };
                // 提前醒来只为落带；周期工作（自检、演示写入、重试选带）仍按原节奏
                let periodic_due = Instant::now() >= next_work;
                if periodic_due {
                    next_work = Instant::now() + opts.interval;
                }
                let mut worked = process_all_uploads(a, &tx, false, usize::MAX, None);
                if worked.is_ok() {
                    worked = switch_writers(a, &opts, &root_files, &status, &tx);
                }
                if periodic_due && worked.is_ok() {
                    match ensure_writers(a, &opts, &root_files, &status, &tx) {
                        Ok(_) => {}
                        Err(e) => worked = Err(e.to_string()),
                    }
                    // 重新选带失败说明已经不能再服务了，这时不该再去做周期自检把结论盖掉
                    if worked.is_ok() {
                        worked = periodic(a, &opts, permission.is_some(), &files, &tx);
                    }
                }
                // 回收：一次搬一个批次就回到这里，读请求和客户端上传不会被长时间的回收饿死
                if worked.is_ok() && (a.reclaim.is_some() || periodic_due) {
                    let reclaim_barcode = a
                        .reclaim
                        .as_ref()
                        .map(|r| r.barcode.clone())
                        .or_else(|| pending_reclaim(&status));
                    let reclaim_files = reclaim_barcode
                        .as_deref()
                        .and_then(|barcode| pool_of(&status, barcode))
                        .and_then(|(pool, _)| root_files.select_pool(&pool, None, false, false))
                        .unwrap_or_else(|| root_files.clone());
                    if a.reclaim.is_none()
                        && reclaim_barcode.is_some()
                        && let Some(victim) = root_files
                            .lanes()
                            .into_iter()
                            .find(|f| !Arc::ptr_eq(f, &reclaim_files) && f.write_side_idle(a.round))
                    {
                        victim.pause_admission();
                        if victim.write_side_idle(a.round) {
                            activate_writer(a, &victim);
                            if let Err(e) = management::quiesce(a, &victim, &tx) {
                                worked = Err(e.to_string());
                            }
                        } else {
                            victim.resume_admission(a.round);
                        }
                    }
                    activate_writer(a, &reclaim_files);
                    match drive_reclaim(a, &opts, &reclaim_files, &status, &tx) {
                        Ok(true) => next_work = Instant::now(),
                        Ok(false) => {}
                        Err(e) => worked = Err(e),
                    }
                }
                if let Err(reason) = worked {
                    let round = a.round;
                    error!("执行线程: 轮次 {} 失去执行资格: {}", round, reason);
                    root_files.close_all(&reason);
                    active = None;
                    let _ = tx.send(ExecEvent::Lost { round, reason });
                }
            }
        }
    }
}

/// Read-only FDB owner. It participates in the normal Raft takeover and
/// fences every device. Reads may load assigned media and retire verified
/// read mounts; the legacy SQLite writer and active FDB writer stay closed.
#[cfg(feature = "fdb")]
#[derive(Clone)]
pub struct FdbOwnerControl {
    pub catalog: Arc<crate::managed_catalog::ManagedCatalog>,
    pub serial: String,
    pub route: crate::managed_catalog::ActiveLibraryRoute,
    pub storage: super::fdb_read::ReadStorageBudget,
}

#[cfg(feature = "fdb")]
pub fn run_fdb_owner(
    provider: Box<dyn DeviceProvider>,
    opts: ExecOptions,
    rx: Receiver<ExecRequest>,
    tx: Sender<ExecEvent>,
    files: Arc<FileService>,
    status: SharedStatus,
    control: FdbOwnerControl,
) {
    run_fdb_owner_inner(provider, opts, rx, tx, files, status, control, false);
}

/// Explicit writable runtime; the readonly entry point never admits uploads.
#[cfg(feature = "fdb")]
pub fn run_fdb_writer(
    provider: Box<dyn DeviceProvider>,
    opts: ExecOptions,
    rx: Receiver<ExecRequest>,
    tx: Sender<ExecEvent>,
    files: Arc<FileService>,
    status: SharedStatus,
    control: FdbOwnerControl,
) {
    run_fdb_owner_inner(provider, opts, rx, tx, files, status, control, true);
}

#[cfg(feature = "fdb")]
#[allow(clippy::too_many_arguments)]
fn run_fdb_owner_inner(
    provider: Box<dyn DeviceProvider>,
    opts: ExecOptions,
    rx: Receiver<ExecRequest>,
    tx: Sender<ExecEvent>,
    files: Arc<FileService>,
    status: SharedStatus,
    control: FdbOwnerControl,
    writable: bool,
) {
    use crate::managed_catalog::{ActiveOwnerOutcome, LibraryHandoffPhase as HandoffPhase};

    let provider: Arc<dyn DeviceProvider> = Arc::from(provider);
    struct ProbeStop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for ProbeStop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let probe_stop = ProbeStop(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            warn!("FDB owner 运行时启动失败: {error}");
            return;
        }
    };
    let mut permission: Option<Arc<Permission>> = None;
    let mut active: Option<Active> = None;
    let mut next_fence_check = Instant::now();
    let mut observations = fdb_rescan::Observer::default();
    let mut management_after = None;
    let mut node_after = None;
    let mut next_node_check = Instant::now();
    let mut next_statistics_check = Instant::now();
    let mut deferred_request = None;
    let mut reload: Option<crate::managed_catalog::LibraryHandoff> = None;
    let mut previously_handed_off = false;
    let release_in_progress = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_checkpoint =
        library_handoff::ReleaseReceipt::checkpoint_path(&files, &control, opts.node_id);
    let mut release_receipt =
        match library_handoff::ReleaseReceipt::restore(&release_checkpoint, &control, opts.node_id)
        {
            Ok(receipt) => receipt,
            Err(error) => {
                warn!("带库 {} 交还检查点无法恢复: {error}", control.serial);
                None
            }
        };
    loop {
        if let Some(owner) = active.as_mut().filter(|owner| !owner.serving)
            && let Some(request) = reload.as_ref()
            && permission
                .as_ref()
                .is_some_and(|p| p.allows(owner.round, super::permission::Phase::Serving))
            && status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .executor_ready
        {
            let mut online = request.clone();
            online.phase = HandoffPhase::Online;
            match runtime.block_on(control.catalog.update_library_handoff(
                control.route,
                request,
                &online,
            )) {
                Ok(()) => {
                    reload = None;
                    owner.serving = true;
                }
                Err(error) => warn!("带库 {} 加载终态暂不能确认: {error}", control.serial),
            }
        }
        if writable
            && !observations.busy()
            && let Some(owner) = active.as_mut().filter(|owner| {
                owner.serving
                    && permission
                        .as_ref()
                        .is_some_and(|p| p.allows(owner.round, super::permission::Phase::Serving))
            })
        {
            let round = owner.round;
            let result = runtime.block_on(async {
                fdb_reclaim::cleanup(
                    owner,
                    permission.as_deref().expect("Serving permit checked"),
                    &control,
                    false,
                )
                .await?;
                if fdb_reclaim::advance(
                    owner,
                    permission.as_ref().expect("Serving permit checked"),
                    &control,
                    &status,
                )
                .await?
                {
                    return Ok(());
                }
                let pending = control
                    .catalog
                    .active_library_mechanical_task(&control.serial, control.route, round)
                    .await
                    .map_err(|e| ReadError::Lost(e.to_string()))?;
                if pending.is_none() {
                    match control
                        .catalog
                        .advance_selected_pool_create(&control.serial, control.route, round)
                        .await
                    {
                        Ok(()) => {}
                        Err(error)
                            if matches!(
                                error.domain(),
                                crate::managed_catalog::CatalogError::PoolBusy
                                    | crate::managed_catalog::CatalogError::PoolImporting
                                    | crate::managed_catalog::CatalogError::ManagementQueueFull
                            ) => {}
                        Err(error) => return Err(ReadError::Lost(error.to_string())),
                    }
                }
                let native_pending = pending.as_ref().is_some_and(|task| {
                    matches!(
                        task["request"]["change"]["kind"].as_str(),
                        Some("media-import" | "media-unassign" | "media-validate" | "media-online")
                    )
                });
                let selected = if let Some(task) = &pending {
                    if native_pending {
                        Some((
                            task["epoch"].as_u64().expect("validated epoch"),
                            uuid::Uuid::parse_str(task["operation"].as_str().expect("operation"))
                                .expect("validated UUID"),
                        ))
                    } else {
                        None
                    }
                } else {
                    control
                        .catalog
                        .next_management(&control.serial, control.route, round, management_after)
                        .await
                        .map_err(|e| ReadError::Lost(e.to_string()))?
                };
                if let Some((epoch, id)) = selected {
                    owner.write_session = None;
                    management_after = Some((epoch, id));
                    let task = control
                        .catalog
                        .management_task(&control.serial, control.route, epoch, id)
                        .await
                        .map_err(|e| ReadError::Lost(e.to_string()))?
                        .ok_or_else(|| ReadError::Lost("排队任务缺少回执".into()))?;
                    if matches!(
                        task["request"]["change"]["kind"].as_str(),
                        Some("media-import")
                    ) {
                        fdb_intake::apply(
                            owner,
                            permission.as_deref().expect("Serving permit checked"),
                            &control,
                            &opts,
                            &status,
                            epoch,
                            id,
                        )
                        .await?;
                        let task = control
                            .catalog
                            .management_task(&control.serial, control.route, epoch, id)
                            .await
                            .map_err(|e| ReadError::Lost(e.to_string()))?
                            .ok_or_else(|| ReadError::Lost("介质任务回执缺失".into()))?;
                        if matches!(
                            task["status"].as_str(),
                            Some("succeeded" | "failed" | "cancelled")
                        ) {
                            fdb_inventory::refresh(
                                owner,
                                permission.as_deref().expect("Serving permit checked"),
                                &control,
                                &opts,
                            )
                            .await?;
                        }
                    } else if task["request"]["change"]["kind"] == "media-reclaim" {
                        match control
                            .catalog
                            .start_reclaim_management(
                                &control.serial,
                                control.route,
                                round,
                                epoch,
                                id,
                            )
                            .await
                        {
                            Ok(_) => {}
                            Err(error)
                                if matches!(
                                    error.domain(),
                                    crate::managed_catalog::CatalogError::PoolBusy
                                        | crate::managed_catalog::CatalogError::PoolImporting
                                ) => {}
                            Err(error) => return Err(ReadError::Lost(error.to_string())),
                        }
                    } else if matches!(
                        task["request"]["change"]["kind"].as_str(),
                        Some("media-unassign" | "media-validate" | "media-online")
                    ) {
                        Box::pin(fdb_lifecycle::apply(
                            owner,
                            permission.as_deref().expect("Serving permit checked"),
                            &control,
                            &opts,
                            epoch,
                            id,
                        ))
                        .await?;
                    } else if !matches!(
                        task["request"]["change"]["kind"].as_str(),
                        Some(
                            "media-assign"
                                | "media-move"
                                | "library-rescan"
                                | "pool"
                                | "pool-delete"
                        )
                    ) {
                        match control
                            .catalog
                            .apply_management(&control.serial, control.route, round, epoch, id)
                            .await
                        {
                            Ok(result) => info!("FDB 管理操作完成: {} {}", id, result["status"]),
                            Err(
                                crate::managed_catalog::CatalogError::PoolImporting
                                | crate::managed_catalog::CatalogError::PoolBusy,
                            ) => log::debug!("FDB 管理操作 {id} 等待原池屏障解除"),
                            Err(error) => return Err(ReadError::Lost(error.to_string())),
                        }
                    }
                }
                // Starting an import above may have acquired Kl this turn.
                // Re-read it before admitting unrelated node work.
                if Instant::now() >= next_node_check
                    && control
                        .catalog
                        .active_library_mechanical_task(&control.serial, control.route, round)
                        .await
                        .map_err(|e| ReadError::Lost(e.to_string()))?
                        .is_none()
                {
                    let progress = Box::pin(fdb_nodes::advance(
                        owner,
                        permission.as_deref().expect("Serving permit checked"),
                        &control,
                        &status,
                        &mut node_after,
                    ))
                    .await?;
                    next_node_check = Instant::now()
                        + if progress {
                            Duration::ZERO
                        } else {
                            Duration::from_secs(1)
                        };
                }
                Ok::<_, ReadError>(())
            });
            if let Err(ReadError::Lost(error)) = result {
                let reason = format!("FDB 自动任务执行失败: {error}");
                if let Some(permit) = permission.as_ref() {
                    permit.close(round);
                }
                files.close_all(&reason);
                active = None;
                let _ = tx.send(ExecEvent::Lost { round, reason });
            }
        }
        if Instant::now() >= next_fence_check {
            next_fence_check = Instant::now() + Duration::from_secs(1);
            if let Some(receipt) = release_receipt.as_mut()
                && runtime.block_on(receipt.poll(&control, &release_checkpoint))
            {
                release_receipt = None;
            }
            let checked = active.as_ref().filter(|owner| owner.serving).map(|owner| {
                let result = (|| -> Result<()> {
                    let permit = permission.as_ref().ok_or_else(|| {
                        TapeError::NotReady("FDB owner 缺少 Raft 多数派许可".into())
                    })?;
                    if !(permit.allows(owner.round, super::permission::Phase::Execution)
                        || permit.allows(owner.round, super::permission::Phase::Serving))
                    {
                        return Err(TapeError::NotReady("FDB owner 多数派许可已失效".into()));
                    }
                    for device in &owner.devices {
                        reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                    }
                    let observed = runtime
                        .block_on(control.catalog.active_library_owner(&control.serial))
                        .map_err(|error| TapeError::Catalog(error.to_string()))?;
                    if observed != Some((control.route, owner.round)) {
                        return Err(TapeError::Catalog(
                            "FDB 活动路由或 owner epoch 已改变".into(),
                        ));
                    }
                    Ok(())
                })();
                (owner.round, result)
            });
            if let Some((round, Err(error))) = checked {
                let reason = format!("FDB owner 运行期栅栏失效: {error}");
                if let Some(permit) = permission.as_ref() {
                    permit.close(round);
                }
                files.close_all(&reason);
                active = None;
                let _ = tx.send(ExecEvent::Lost { round, reason });
            }
        }
        let observation_failure = active
            .as_mut()
            .filter(|owner| owner.serving)
            .and_then(|owner| {
                let permission = permission.as_deref()?;
                observations
                    .poll_device(owner, permission, &control, &status, opts.node_id, &runtime)
                    .err()
                    .map(|error| (owner.round, error))
            });
        if let Some((round, error)) = observation_failure {
            let reason = format!("FDB 库巡检执行权失效：{error}");
            if let Some(permission) = permission.as_ref() {
                permission.close(round);
            }
            files.close_all(&reason);
            active = None;
            let _ = tx.send(ExecEvent::Lost { round, reason });
        }
        if let Some(owner) = active.as_mut().filter(|owner| owner.serving)
            && let Some(permit) = permission.as_deref()
            && permit.allows(owner.round, super::permission::Phase::Serving)
            && let Err(ReadError::Lost(error)) =
                runtime.block_on(fdb_monitor::tick(owner, permit, &control, &opts))
        {
            let round = owner.round;
            let reason = error.to_string();
            permit.close(round);
            files.close_all(&reason);
            active = None;
            let _ = tx.send(ExecEvent::Lost { round, reason });
        }
        if Instant::now() >= next_statistics_check {
            next_statistics_check = Instant::now() + Duration::from_millis(250);
            if let Some(owner) = active.as_ref().filter(|owner| owner.serving)
                && permission.as_ref().is_some_and(|permit| {
                    permit.allows(owner.round, super::permission::Phase::Serving)
                })
                && let Err(error) =
                    runtime.block_on(control.catalog.advance_active_pool_statistics(
                        &control.serial,
                        control.route,
                        owner.round,
                    ))
            {
                // Derived accounting never authorizes media I/O. Its own
                // errors back off without replacing device recovery policy.
                warn!("FDB 磁带容量统计暂时不可用: {error}");
                next_statistics_check = Instant::now() + Duration::from_secs(5);
            }
        }
        if let Some(owner) = active.as_mut().filter(|owner| owner.serving)
            && let Some(permit) = permission.as_deref()
            && let Some(drive) = owner
                .fdb_reads
                .iter()
                .filter(|(_, mount)| mount.last_used.elapsed() >= opts.read_idle)
                .min_by_key(|(_, mount)| mount.last_used)
                .map(|(drive, _)| *drive)
        {
            match runtime.block_on(fdb_loading::unload(
                owner,
                permit,
                &control,
                drive,
                if writable { &['m', 'r'] } else { &['r'] },
            )) {
                Ok(()) => {}
                Err(ReadError::Busy(_)) => {
                    if let Some(mount) = owner.fdb_reads.get_mut(&drive) {
                        mount.last_used = Instant::now();
                    }
                }
                Err(error) => {
                    let round = owner.round;
                    let reason = error.to_string();
                    if let Some(permit) = permission.as_ref() {
                        permit.close(round);
                    }
                    files.close_all(&reason);
                    active = None;
                    let _ = tx.send(ExecEvent::Lost { round, reason });
                }
            }
        }
        let request = match deferred_request
            .take()
            .map(Ok)
            .unwrap_or_else(|| rx.recv_timeout(Duration::from_millis(250)))
        {
            Ok(request) => request,
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(owner) = &active
                    && let Some(permit) = permission.as_ref()
                {
                    permit.close(owner.round);
                }
                files.close_all("FDB owner 控制通道已关闭");
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                if active.as_ref().is_some_and(|a| {
                    a.serving
                        && !permission.as_ref().is_some_and(|p| {
                            p.allows(a.round, super::permission::Phase::Execution)
                                || p.allows(a.round, super::permission::Phase::Serving)
                        })
                }) {
                    let round = active.take().unwrap().round;
                    files.close_all("FDB owner 多数派许可已失效");
                    let _ = tx.send(ExecEvent::Lost {
                        round,
                        reason: "FDB owner 多数派许可已失效".into(),
                    });
                }
                continue;
            }
        };
        // Pool IDs come from FDB placement, independently of legacy SQLite
        // lanes. FDB owner serializes reads across its entire device group.
        let (pool, request) = match request {
            ExecRequest::Scoped { pool, request, .. } => (Some(pool), *request),
            request => (None, request),
        };
        // One bounded write session per library. Other foreground operations
        // release its index before mounting or changing any other medium.
        if !matches!(
            request,
            ExecRequest::FdbWrite { .. } | ExecRequest::FdbPrepare { .. } | ExecRequest::Work
        ) && let Some(owner) = active.as_mut()
        {
            owner.write_session = None;
        }
        if !matches!(
            request,
            ExecRequest::Read { .. }
                | ExecRequest::ReadTo { .. }
                | ExecRequest::FdbReadRange { .. }
                | ExecRequest::Work
        ) && let Some(owner) = active.as_mut()
        {
            owner.fdb_read_session = None;
        }
        match request {
            ExecRequest::ClaimLoadedWriter { reply, .. }
            | ExecRequest::WriteLoadedDrive { reply, .. } => {
                let _ = reply.send(Err(ReadError::Busy("需要驱动器级写入执行器".into())));
            }
            ExecRequest::FdbReadRange {
                path,
                pool,
                owner: None,
                request,
                output,
            } => {
                let mut read = (request, output);
                let mut previous_activity = None;
                loop {
                    let (request, output) = read;
                    let result = match active.as_mut().filter(|owner| owner.serving) {
                        Some(owner) => runtime.block_on(read_fdb_result(
                            owner,
                            permission.as_deref(),
                            &control,
                            &status,
                            fdb_loading::ReadSelection::Path(&path),
                            Some(pool),
                            Some((request, &output)),
                        )),
                        None => Err(ReadError::Busy("FDB owner 当前不在服务".into())),
                    };
                    let first = previous_activity.take().is_none();
                    let (body, activity) = match result {
                        Ok((FdbReadBody::Range(bytes), activity)) => (bytes, activity),
                        Ok((FdbReadBody::File(_), _)) => {
                            unreachable!("range request returned whole file")
                        }
                        Err(error) => {
                            if let ReadError::Lost(reason) = &error {
                                files.close_all(reason);
                                if let Some(owner) = active.take() {
                                    if let Some(permit) = permission.as_ref() {
                                        permit.close(owner.round);
                                    }
                                    let _ = tx.send(ExecEvent::Lost {
                                        round: owner.round,
                                        reason: reason.clone(),
                                    });
                                }
                            }
                            output.complete(Err(error));
                            break;
                        }
                    };
                    let can_continue = first
                        && body.is_some()
                        && output.can_complete_without_waiting()
                        && request
                            .end
                            .is_multiple_of(crate::managed_catalog::RANGE_CHUNK_BYTES);
                    if !can_continue {
                        drop(activity);
                        output.complete(Ok(body));
                        break;
                    }
                    output.complete(Ok(body));
                    // Keep the acknowledged busy claim for at most one adjacent
                    // GET. The next read still enters its own activity guard.
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(ExecRequest::FdbReadRange {
                            path: next_path,
                            pool: next_pool,
                            owner: None,
                            request: next,
                            output,
                        }) if next_path == path && next_pool == pool && next.continues(request) => {
                            previous_activity = Some(activity);
                            read = (next, output);
                        }
                        Ok(other) => {
                            deferred_request = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            ExecRequest::FdbReadRange { output, .. } => {
                output.complete(Err(ReadError::Failed(
                    "范围读取的驱动器执行模式已变化".into(),
                )));
            }
            ExecRequest::ReadLoadedDrive { reply, .. } => {
                let _ = reply.send(Err(ReadError::Failed(
                    "整库 owner 禁止驱动器级读取请求".into(),
                )));
            }
            ExecRequest::AttachPermission {
                permission: attached,
            } => {
                if permission.is_none() && active.is_none() {
                    files.set_permission(attached.clone());
                    permission = Some(attached);
                    let (provider, tx, stop) = (provider.clone(), tx.clone(), probe_stop.0.clone());
                    let (catalog, serial, route) = (
                        control.catalog.clone(),
                        control.serial.clone(),
                        control.route,
                    );
                    let releasing = release_in_progress.clone();
                    let node = opts.node_id;
                    let interval = opts.interval.min(Duration::from_secs(1));
                    std::thread::spawn(move || {
                        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            return;
                        };
                        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                            if releasing.load(std::sync::atomic::Ordering::Acquire) {
                                std::thread::sleep(interval);
                                continue;
                            }
                            let probe = rt.block_on(async {
                                tokio::time::timeout(
                                    Duration::from_secs(2),
                                    catalog.library_handoff(&serial, route, None),
                                )
                                .await
                            });
                            let enabled = matches!(probe, Ok(Ok(row)) if row.as_ref().is_none_or(|row| match row.phase {
                                HandoffPhase::Online => true,
                                HandoffPhase::Loading => row.attempt_key.is_none_or(|key| ReservationKey(key).node() == node),
                                _ => false,
                            }));
                            let event = match enabled.then(|| provider.probe()).transpose() {
                                Ok(Some(drives)) => ExecEvent::Capability {
                                    drives,
                                    eligible: true,
                                },
                                _ => ExecEvent::Capability {
                                    drives: 0,
                                    eligible: false,
                                },
                            };
                            if !releasing.load(std::sync::atomic::Ordering::Acquire)
                                && tx.send(event).is_err()
                            {
                                break;
                            }
                            std::thread::sleep(interval);
                        }
                    });
                }
            }
            ExecRequest::Takeover { round } => {
                files.close_all("FDB owner 正在接管");
                active = None;
                reload = None;
                previously_handed_off = false;
                if permission.is_none() {
                    let _ = tx.send(ExecEvent::FenceFailed {
                        round,
                        reason: "FDB owner 尚未安装 Raft 多数派许可".into(),
                    });
                    continue;
                }
                let mut reload_cleanup_confirmed = false;
                let result = runtime
                    .block_on(fdb_preflight::check(
                        &control,
                        permission.as_deref().expect("已检查多数派许可存在"),
                        &status,
                        round,
                    ))
                    .and_then(|()| {
                        let record = runtime
                            .block_on(control.catalog.library_handoff(
                                &control.serial,
                                control.route,
                                None,
                            ))
                            .map_err(|e| TapeError::Catalog(e.to_string()))?;
                        previously_handed_off = record
                            .as_ref()
                            .is_some_and(|row| row.phase == HandoffPhase::Online);
                        if record.as_ref().is_some_and(|row| match row.phase {
                            HandoffPhase::Online => false,
                            HandoffPhase::Loading => row.attempt_key.is_some(),
                            _ => true,
                        }) {
                            return Err(TapeError::NotReady(
                                "带库已交还或原尝试须由发起节点续接".into(),
                            ));
                        }
                        takeover_with(
                            provider.as_ref(),
                            &opts,
                            round,
                            permission.as_ref(),
                            files.clone(),
                            |devices, key| match record {
                                Some(original) if original.phase == HandoffPhase::Loading => {
                                    reload = Some(original.clone());
                                    library_handoff::preflight_reload(devices, &original)?;
                                    let mut attempt = original.clone();
                                    attempt.owner_epoch = round;
                                    attempt.attempt_key = Some(key.0);
                                    attempt.detail = None;
                                    runtime
                                        .block_on(control.catalog.update_library_handoff(
                                            control.route,
                                            &original,
                                            &attempt,
                                        ))
                                        .map_err(|e| TapeError::Catalog(e.to_string()))?;
                                    reload = Some(attempt);
                                    let result = library_handoff::isolate_reload(devices, key);
                                    if result
                                        .as_ref()
                                        .is_err_and(library_handoff::reload_can_clear)
                                    {
                                        reload_cleanup_confirmed =
                                            library_handoff::clear_reload(devices, key).is_ok();
                                    }
                                    result
                                }
                                Some(row) if row.phase != HandoffPhase::Online => {
                                    Err(TapeError::NotReady("库已交还或交还尚未结清".into()))
                                }
                                _ => {
                                    let attempt = uuid::Uuid::new_v4();
                                    let protected = runtime
                                        .block_on(control.catalog.begin_handoff_fence(
                                            &control.serial,
                                            control.route,
                                            round,
                                            attempt,
                                        ))
                                        .map_err(|error| TapeError::Catalog(error.to_string()))?;
                                    let result = isolate_devices(devices, key, false);
                                    if protected
                                        && (result.is_ok()
                                            || result
                                                .as_ref()
                                                .is_err_and(library_handoff::reload_can_clear))
                                    {
                                        runtime
                                            .block_on(control.catalog.finish_handoff_fence(
                                                &control.serial,
                                                control.route,
                                                round,
                                                attempt,
                                                result.is_ok(),
                                            ))
                                            .map_err(|error| {
                                                TapeError::Catalog(error.to_string())
                                            })?;
                                    }
                                    result
                                }
                            },
                        )
                    });
                match result {
                    Ok(owner) => {
                        active = Some(owner);
                        let _ = tx.send(ExecEvent::Fenced { round });
                    }
                    Err(error) => {
                        if let Some(request) = reload.take() {
                            runtime.block_on(library_handoff::record_reload_failure(
                                &control,
                                &request,
                                &error,
                                reload_cleanup_confirmed,
                            ));
                        }
                        if let Some(permit) = permission.as_ref() {
                            permit.close(round);
                        }
                        let reason = format!(
                            "库{} 节点{} 轮次{round} 接管未完成：{error}",
                            control.serial, opts.node_id
                        );
                        warn!("{reason}");
                        let _ = tx.send(ExecEvent::FenceFailed { round, reason });
                    }
                }
            }
            ExecRequest::Recover { round } => {
                let Some(owner) = active.as_mut().filter(|owner| owner.round == round) else {
                    if let Some(permit) = permission.as_ref() {
                        permit.close(round);
                    }
                    let _ = tx.send(ExecEvent::Lost {
                        round,
                        reason: "FDB owner 没有该轮次的已隔离设备".into(),
                    });
                    continue;
                };
                let result = (|| -> Result<usize> {
                    let permit = permission.as_ref().ok_or_else(|| {
                        TapeError::NotReady("FDB owner 缺少 Raft 多数派许可".into())
                    })?;
                    if !permit.allows(round, super::permission::Phase::Execution)
                        || status
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .catalog_frozen_index
                            != Some(control.route.frozen_index)
                    {
                        return Err(TapeError::NotReady(
                            "FDB 路由与 Raft 冻结索引或执行许可不一致".into(),
                        ));
                    }
                    if !owner.devices.iter().any(|d| d.kind == DeviceKind::Drive)
                        || !owner.devices.iter().any(|d| d.kind == DeviceKind::Changer)
                    {
                        return Err(TapeError::NotReady("FDB owner 设备组不完整".into()));
                    }
                    for device in &owner.devices {
                        reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                    }
                    if runtime
                        .block_on(control.catalog.active_library_route(&control.serial))
                        .map_err(|error| TapeError::Catalog(error.to_string()))?
                        != Some(control.route)
                    {
                        return Err(TapeError::Catalog("FDB 活动路由已改变".into()));
                    }
                    match runtime
                        .block_on(
                            control
                                .catalog
                                .claim_active_owner_epoch(&control.serial, round),
                        )
                        .map_err(|error| TapeError::Catalog(error.to_string()))?
                    {
                        ActiveOwnerOutcome::Advanced | ActiveOwnerOutcome::AlreadyCurrent => {}
                        ActiveOwnerOutcome::Stale => {
                            return Err(TapeError::Catalog("FDB owner 已由更新轮次持有".into()));
                        }
                    }
                    for device in owner.devices.iter().filter(|d| d.kind == DeviceKind::Drive) {
                        reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                        TapeDrive::new(device.dev.as_ref()).restore_variable_blocks()?;
                        reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                    }
                    if reload.is_some() {
                        // 外部应用可能改写了卷。此轮仅发布库存，卷读写按既有索引证明逐个核验。
                        library_handoff::health(&owner.devices)?;
                        runtime
                            .block_on(fdb_inventory::refresh(owner, permit, &control, &opts))
                            .map_err(|error| match error {
                                ReadError::Busy(reason) => TapeError::NotReady(reason),
                                error => TapeError::Catalog(error.to_string()),
                            })?;
                        return Ok(0);
                    }
                    // Unknown originals are fenced before cleanup, mechanical
                    // observation, cache access or generic media recovery.
                    if runtime
                        .block_on(fdb_reclaim::recovery_barrier(owner, &control))
                        .map_err(|e| TapeError::Catalog(e.to_string()))?
                    {
                        if writable {
                            match runtime.block_on(Box::pin(fdb_reclaim::advance(
                                owner, permit, &control, &status,
                            ))) {
                                Ok(_) | Err(ReadError::Busy(_)) => {}
                                Err(error) => return Err(TapeError::Catalog(error.to_string())),
                            }
                        }
                        return Ok(0);
                    }
                    if writable {
                        runtime
                            .block_on(fdb_reclaim::cleanup(owner, permit, &control, true))
                            .map_err(|e| TapeError::Catalog(e.to_string()))?;
                    }
                    // A takeover first settles the original mechanical task.
                    // Ordinary recovery must not LOAD an unknown UNLOAD/MOVE.
                    if runtime
                        .block_on(control.catalog.active_library_mechanical_task(
                            &control.serial,
                            control.route,
                            round,
                        ))
                        .map_err(|error| TapeError::Catalog(error.to_string()))?
                        .is_some()
                    {
                        return Ok(0);
                    }
                    // A loaded destination may contain an interrupted reclaim
                    // child. Claim its durable parent while still in Execution,
                    // before Q/I/S4 recovery asks the pool gate for permission.
                    let mut reclaim_after = None;
                    loop {
                        if !permit.allows(round, super::permission::Phase::Execution) {
                            return Err(TapeError::NotReady("回收任务接任期间执行许可失效".into()));
                        }
                        for device in &owner.devices {
                            reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                        }
                        let page = runtime
                            .block_on(control.catalog.claim_reclaim_reservations_page(
                                &control.serial,
                                control.route,
                                round,
                                reclaim_after.as_deref(),
                                16,
                            ))
                            .map_err(|error| {
                                TapeError::Catalog(format!("回收父任务接任失败: {error}"))
                            })?;
                        let Some(next) = page.next else {
                            break;
                        };
                        reclaim_after = Some(next);
                    }
                    // Original reclaim mechanics/metadata/initialization are
                    // continued before ordinary media recovery. Its fixed Kg
                    // keeps normal data access closed while management remains
                    // available to observe the asynchronous parent.
                    if writable {
                        match runtime.block_on(Box::pin(fdb_reclaim::advance(
                            owner, permit, &control, &status,
                        ))) {
                            Ok(true) | Err(ReadError::Busy(_)) => return Ok(0),
                            Ok(false) => {}
                            Err(error) => return Err(TapeError::Catalog(error.to_string())),
                        }
                    }
                    if runtime
                        .block_on(fdb_reclaim::recovery_barrier(owner, &control))
                        .map_err(|e| TapeError::Catalog(e.to_string()))?
                    {
                        return Ok(0);
                    }
                    let cache_dir = files.extent_cache_dir();
                    if cache_dir.exists() {
                        crate::local_read_storage::CacheBuild::new(&cache_dir, control.storage)?
                            .trim_to_budget()?;
                    }
                    match runtime.block_on(fdb_loading::guard(owner, permit, &control)) {
                        Ok(()) => {}
                        // Preserve this fenced owner while the original automatic
                        // command remains unknown. FDB readiness rejects data I/O;
                        // the sole observer only checks its physical postcondition.
                        Err(ReadError::Busy(_)) => return Ok(0),
                        Err(error) => return Err(TapeError::Catalog(error.to_string())),
                    }
                    let loaded = fdb_loading::recovery_inventory(owner, permit, &control)
                        .map_err(|error| TapeError::Catalog(error.to_string()))?;
                    let configured_drives = owner
                        .devices
                        .iter()
                        .filter(|device| device.kind == DeviceKind::Drive)
                        .count();
                    let matched_drives = loaded
                        .drives
                        .iter()
                        .map(|slot| slot.dev)
                        .collect::<std::collections::BTreeSet<_>>();
                    if matched_drives.len() != configured_drives
                        || loaded.drives.len() != configured_drives
                    {
                        return Err(TapeError::NotReady(
                            "FDB owner 库存无法唯一映射全部配置驱动器".into(),
                        ));
                    }
                    let mut verified_volumes = 0usize;
                    for slot in &loaded.drives {
                        let Some((barcode, _)) = &slot.loaded else {
                            continue;
                        };
                        let head = runtime
                            .block_on(control.catalog.active_loaded_volume_head(
                                &control.serial,
                                barcode,
                                control.route,
                                round,
                            ))
                            .map_err(|error| TapeError::Catalog(error.to_string()))?;
                        if let Some(mut head) = head {
                            let management = runtime
                                .block_on(fdb_loading::policy(
                                    owner,
                                    &control,
                                    &[head.pool_id],
                                    Some(barcode),
                                ))
                                .map_err(|e| TapeError::Catalog(e.to_string()))?;
                            let can_write = writable
                                && super::management::drive_allowed(
                                    &management,
                                    &owner.devices[slot.dev].serial,
                                    'm',
                                );
                            // Recovery may write a close-tail or MAM. A known
                            // unhealthy/read-only tape must not bypass the
                            // same write gate merely because the owner changed.
                            let can_write = can_write
                                && runtime
                                    .block_on(control.catalog.active_tape_monitor(
                                        &control.serial,
                                        control.route,
                                        barcode,
                                    ))
                                    .map_err(|error| TapeError::Catalog(error.to_string()))?
                                    .is_none_or(|record| record.recovery_write_allowed());
                            if loaded.cleaning.contains(barcode)
                                || !fdb_loading::tape_allowed(&management, barcode)
                                || !(can_write
                                    || super::management::drive_allowed(
                                        &management,
                                        &owner.devices[slot.dev].serial,
                                        'r',
                                    ))
                            {
                                continue;
                            }
                            let placement = crate::managed_catalog::VolumePlacement {
                                volume_id: head.volume_id,
                                namespace: control.route.route.namespace,
                                pool_id: head.pool_id,
                                library_serial: control.serial.clone(),
                                barcode: barcode.clone(),
                            };
                            runtime
                                .block_on(fdb_loading::recovery_load(
                                    owner, permit, &control, &placement, head.index, can_write,
                                    slot,
                                ))
                                .map_err(|error| TapeError::Catalog(error.to_string()))?;
                            let checked = fdb_loading::operation_guard(
                                owner,
                                permit,
                                owner.devices[slot.dev].dev.as_ref(),
                                || {
                                    futures_executor::block_on(async {
                                        fdb_loading::guard(owner, permit, &control).await?;
                                        let current = control
                                            .catalog
                                            .active_loaded_volume_head(
                                                &control.serial,
                                                barcode,
                                                control.route,
                                                owner.round,
                                            )
                                            .await
                                            .map_err(|error| ReadError::Lost(error.to_string()))?
                                            .ok_or_else(|| {
                                                ReadError::Lost("恢复原卷归属缺失".into())
                                            })?;
                                        let policy = fdb_loading::policy(
                                            owner,
                                            &control,
                                            &[placement.pool_id],
                                            Some(barcode),
                                        )
                                        .await?;
                                        if current.volume_id != placement.volume_id
                                            || current.pool_id != placement.pool_id
                                            || !fdb_loading::tape_allowed(&policy, barcode)
                                            || !super::management::drive_allowed(
                                                &policy,
                                                &owner.devices[slot.dev].serial,
                                                if can_write { 'm' } else { 'r' },
                                            )
                                        {
                                            return Err(ReadError::Lost(
                                                "恢复原卷、磁带或驱动器策略改变".into(),
                                            ));
                                        }
                                        Ok(())
                                    })
                                    .map_err(
                                        |error: ReadError| TapeError::Catalog(error.to_string()),
                                    )
                                },
                            );
                            let device: &dyn TapeTransport = &checked;
                            let drive = TapeDrive::new(device);
                            let label =
                                crate::ltfs::volume::read_label_only(device).and_then(|label| {
                                    if label.volume_uuid != head.volume_id
                                        || head.index.volume_uuid != head.volume_id
                                    {
                                        return Err(TapeError::Catalog(format!(
                                            "已装载磁带 {barcode} 的标签、FDB 卷和索引身份不一致"
                                        )));
                                    }
                                    Ok(label)
                                });
                            let label = match label {
                                Ok(label) => label,
                                Err(error) if previously_handed_off && !ownership_lost(&error) => {
                                    checked.verify_proof()?;
                                    drop(checked);
                                    owner.fdb_pending_import.insert(barcode.clone());
                                    warn!("带库交还后，磁带 {barcode} 暂停读写: {error}");
                                    continue;
                                }
                                Err(error) => return Err(error),
                            };
                            if runtime
                                .block_on(control.catalog.loaded_native_refresh_pending(
                                    &control.serial,
                                    barcode,
                                    control.route,
                                    round,
                                ))
                                .map_err(|error| TapeError::Catalog(error.to_string()))?
                            {
                                runtime
                                    .block_on(fdb_monitor::index_state(
                                        owner, &control, barcode, head.index, true,
                                    ))
                                    .map_err(|e| TapeError::Catalog(e.to_string()))?;
                                checked.verify_proof()?;
                                drop(checked);
                                owner.fdb_pending_import.insert(barcode.clone());
                                warn!(
                                    "已装载磁带 {barcode} 保留原刷新任务，暂停普通读写，等待接续"
                                );
                                continue;
                            }
                            if can_write {
                                let volume = LtfsVolume::mount(device)?;
                                let pending = runtime
                                    .block_on(control.catalog.pending_node_rename_task(
                                        &control.serial,
                                        control.route,
                                        round,
                                        head.volume_id,
                                    ))
                                    .map_err(|error| TapeError::Catalog(error.to_string()))?;
                                let recovered = if let Some(task) = pending {
                                    runtime.block_on(Box::pin(fdb_rename::recover_loaded(
                                        &control, permit, owner.key, volume, &task,
                                    )))?
                                } else {
                                    let result = runtime.block_on(Box::pin(
                                        super::fdb_media::establish_active_media_owner(
                                            &control.catalog,
                                            volume,
                                            &control.serial,
                                            owner.key,
                                            permit,
                                            usize::try_from(control.storage.index_bytes).map_err(
                                                |_| {
                                                    TapeError::Catalog(
                                                        "节点恢复预算超出平台范围".into(),
                                                    )
                                                },
                                            )?,
                                        ),
                                    ));
                                    match result {
                                        Ok(recovered) => recovered.into_volume(),
                                        Err(error @ TapeError::MediaImportRequired { .. }) => {
                                            runtime
                                                .block_on(fdb_monitor::index_state(
                                                    owner, &control, barcode, head.index, true,
                                                ))
                                                .map_err(|e| TapeError::Catalog(e.to_string()))?;
                                            checked.verify_proof()?;
                                            drop(checked);
                                            owner.fdb_pending_import.insert(barcode.clone());
                                            warn!(
                                                "已装载磁带 {barcode} 暂停普通读写，管理接口保持可用：{error}"
                                            );
                                            continue;
                                        }
                                        Err(error) => return Err(error),
                                    }
                                };
                                drop(recovered);
                                head = runtime
                                    .block_on(control.catalog.active_loaded_volume_head(
                                        &control.serial,
                                        barcode,
                                        control.route,
                                        round,
                                    ))
                                    .map_err(|error| TapeError::Catalog(error.to_string()))?
                                    .ok_or_else(|| {
                                        TapeError::Catalog("FDB 恢复后卷归属消失".into())
                                    })?;
                            }
                            let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
                            budget.index_scratch.directory = files.spool_dir().to_path_buf();
                            budget.index_scratch.max_bytes = control.storage.index_bytes;
                            budget.index_scratch.headroom_bytes = control.storage.headroom_bytes;
                            let proof = crate::local_read_storage::retry_after_space_reclaim(
                                || {
                                    crate::ltfs::recovery::verify_dp_ip_head_with_evidence(
                                        &drive,
                                        &label,
                                        crate::ltfs::volume::CommittedIndexConstruct {
                                            volume_uuid: head.index.volume_uuid,
                                            generation: head.index.generation,
                                            location: head.index.location,
                                            sha256: head.index.sha256,
                                            incremental: head.index.incremental,
                                        },
                                        &budget,
                                    )
                                },
                                || {
                                    if cache_dir.exists() {
                                        crate::local_read_storage::CacheBuild::new(
                                            &cache_dir,
                                            control.storage,
                                        )?
                                        .reclaim_unpinned()
                                    } else {
                                        Ok(false)
                                    }
                                },
                            )?;
                            runtime
                                .block_on(
                                    control.catalog.verify_active_index_predecessors(
                                        &control.serial,
                                        control.route,
                                        round,
                                        head.index,
                                        &proof
                                            .predecessors
                                            .into_iter()
                                            .map(crate::managed_catalog::ActiveIndexIdentity::from)
                                            .collect::<Vec<_>>(),
                                    ),
                                )
                                .map_err(|error| TapeError::Catalog(error.to_string()))?;
                            let ip_generation = proof
                                .ip_generation
                                .map(|generation| generation.to_string())
                                .unwrap_or_else(|| "缺失（待维护）".into());
                            checked.verify_proof()?;
                            drop(checked);
                            owner.fdb_reads.insert(
                                slot.dev,
                                fdb_loading::Mount {
                                    barcode: barcode.clone(),
                                    volume: head.volume_id,
                                    pool: head.pool_id,
                                    last_used: Instant::now(),
                                },
                            );
                            runtime
                                .block_on(fdb_monitor::index_state(
                                    owner, &control, barcode, head.index, false,
                                ))
                                .map_err(|e| TapeError::Catalog(e.to_string()))?;
                            verified_volumes += 1;
                            info!(
                                "FDB owner 已核对装载介质 DP/IP 索引: 库={} 条码={} 卷={} DP代数={} IP代数={}",
                                control.serial,
                                barcode,
                                head.volume_id,
                                head.index.generation,
                                ip_generation
                            );
                        }
                    }
                    if writable {
                        runtime
                            .block_on(Box::pin(fdb_rename::recover(
                                owner, permit, &control, &status,
                            )))
                            .map_err(|error| {
                                TapeError::NotReady(format!(
                                    "FDB 原 rename 接任尚未完成: {error:?}"
                                ))
                            })?;
                    }
                    if !permit.allows(round, super::permission::Phase::Execution) {
                        return Err(TapeError::NotReady("FDB owner 执行许可已失效".into()));
                    }
                    for device in &owner.devices {
                        reservation::verify_holder(device.dev.as_ref(), owner.key)?;
                    }
                    let current_owner = runtime
                        .block_on(control.catalog.active_library_owner(&control.serial))
                        .map_err(|error| TapeError::Catalog(error.to_string()))?;
                    if current_owner != Some((control.route, round)) {
                        return Err(TapeError::Catalog(
                            "FDB owner 在库存核对期间已被更新轮次接管".into(),
                        ));
                    }
                    runtime
                        .block_on(fdb_inventory::refresh(owner, permit, &control, &opts))
                        .map_err(|e| TapeError::Catalog(e.to_string()))?;
                    Ok(verified_volumes)
                })();
                match result {
                    Ok(verified_volumes) => {
                        owner.serving = reload.is_none();
                        let _ = tx.send(ExecEvent::Serving {
                            round,
                            summary: format!(
                                "FDB owner {}模式，已核对 {} 卷 DP/IP 索引，支持按需装卸读取",
                                if writable { "可写" } else { "只读" },
                                verified_volumes
                            ),
                        });
                    }
                    Err(error) => {
                        if let Some(request) = reload.take() {
                            let cleared = library_handoff::reload_can_clear(&error)
                                && library_handoff::clear_reload(&owner.devices, owner.key).is_ok();
                            runtime.block_on(library_handoff::record_reload_failure(
                                &control, &request, &error, cleared,
                            ));
                        }
                        let reason = format!("FDB owner 恢复失败: {error}");
                        if let Some(permit) = permission.as_ref() {
                            permit.close(round);
                        }
                        files.close_all(&reason);
                        active = None;
                        let _ = tx.send(ExecEvent::Lost { round, reason });
                    }
                }
            }
            ExecRequest::Stop { round, reason } => {
                if round.is_none() || active.as_ref().map(|a| a.round) == round {
                    if let Some(owner) = &active
                        && let Some(permit) = permission.as_ref()
                    {
                        permit.close(owner.round);
                    }
                    files.close_all(&reason);
                    active = None;
                }
            }
            ExecRequest::LibraryHandoff {
                round,
                operation,
                deadline,
                reply,
            } => {
                let activity = permission
                    .as_ref()
                    .filter(|_| {
                        active
                            .as_ref()
                            .is_some_and(|owner| owner.serving && owner.round == round)
                            && !observations.busy()
                            && Instant::now() < deadline
                    })
                    .and_then(|permit| permit.begin_device_activity(round).ok());
                if activity.is_none() {
                    let _ = reply.send(Err(ReadError::Busy("带库 owner 或设备巡检尚忙".into())));
                    continue;
                }
                release_in_progress.store(true, std::sync::atomic::Ordering::Release);
                let result = match (active.as_ref(), permission.as_deref()) {
                    (Some(owner), Some(permit))
                        if owner.serving && owner.round == round && !observations.busy() =>
                    {
                        runtime
                            .block_on(library_handoff::prepare(owner, permit, &control, operation))
                    }
                    _ => Err(ReadError::Busy("带库 owner 或设备巡检尚忙".into())),
                };
                let releasing = result
                    .as_ref()
                    .ok()
                    .filter(|r| {
                        r.phase == HandoffPhase::Releasing
                            && r.owner_epoch == round
                            && r.detail.is_none()
                    })
                    .cloned();
                let lost = match &result {
                    Err(ReadError::Lost(reason)) => Some(reason.clone()),
                    _ => None,
                };
                let _ = reply.send(result);
                if let Some(reason) = lost {
                    files.close_all(&reason);
                    active = None;
                    if let Some(permit) = permission.as_deref() {
                        permit.close(round);
                    }
                    let _ = tx.send(ExecEvent::Lost { round, reason });
                }
                if let Some(request) = releasing {
                    files.close_all("带库正在交还");
                    let owner = active.take().expect("交还原执行器");
                    let result = library_handoff::release(&owner, &request);
                    drop(owner);
                    if let Some(permit) = permission.as_deref() {
                        permit.close(round);
                    }
                    let operation = request.operation;
                    let mut receipt = library_handoff::ReleaseReceipt::new(request, result);
                    if let Err(error) = receipt.persist(&release_checkpoint, &control) {
                        warn!(
                            "带库 {} 交还 {operation} 本地检查点保存失败: {error}",
                            control.serial
                        );
                    }
                    if !runtime.block_on(receipt.poll(&control, &release_checkpoint)) {
                        release_receipt = Some(receipt);
                    }
                    let _ = tx.send(ExecEvent::Lost {
                        round,
                        reason: "带库交还已停止设备服务".into(),
                    });
                }
                release_in_progress.store(false, std::sync::atomic::Ordering::Release);
            }
            ExecRequest::Shutdown { done } => {
                files.close_all("FDB owner 正在停机");
                if let Some(mut owner) = active.take() {
                    let mut release = false;
                    if let Some(permit) = permission.as_deref()
                        && (permit.allows(owner.round, super::permission::Phase::Serving)
                            || permit.allows(owner.round, super::permission::Phase::Execution))
                    {
                        match runtime.block_on(control.catalog.require_active_library_readable(
                            &control.serial,
                            control.route,
                            owner.round,
                        )) {
                            Ok(()) => release = true,
                            Err(error) => warn!("FDB 停机保留原机械检查点和设备预留: {error}"),
                        }
                    }
                    if release && let Some(permit) = permission.as_deref() {
                        while let Some(drive) = owner.fdb_reads.keys().next().copied() {
                            match runtime.block_on(fdb_loading::unload(
                                &mut owner,
                                permit,
                                &control,
                                drive,
                                if writable { &['m', 'r'] } else { &['r'] },
                            )) {
                                Ok(()) => {}
                                Err(ReadError::Busy(reason)) => {
                                    warn!("FDB 只读停机保留装载介质和设备预留: {reason}");
                                    release = false;
                                    break;
                                }
                                Err(error) => {
                                    warn!("FDB 只读停机中止设备操作: {error}");
                                    release = false;
                                    break;
                                }
                            }
                        }
                    } else {
                        release = false;
                    }
                    release &= runtime
                        .block_on(control.catalog.require_active_library_readable(
                            &control.serial,
                            control.route,
                            owner.round,
                        ))
                        .is_ok();
                    for device in owner.devices.iter().filter(|_| release) {
                        if let Err(error) =
                            reservation::release_and_unregister(device.dev.as_ref(), owner.key)
                        {
                            warn!("FDB owner {} 释放预留失败: {error}", device.name);
                        }
                    }
                    if let Some(permit) = permission.as_ref() {
                        permit.close(owner.round);
                    }
                }
                if let Some(done) = done {
                    let _ = done.send(());
                }
                return;
            }
            ExecRequest::Read { path, reply } => {
                let result = match active.as_mut().filter(|owner| owner.serving) {
                    Some(owner) => runtime.block_on(read_fdb(
                        owner,
                        permission.as_deref(),
                        &control,
                        &status,
                        &path,
                        pool.as_deref(),
                    )),
                    None => Err(ReadError::Busy("FDB owner 当前不在服务".into())),
                };
                if let Err(ReadError::Lost(reason)) = &result {
                    files.close_all(reason);
                    if let Some(owner) = active.take() {
                        if let Some(permit) = permission.as_ref() {
                            permit.close(owner.round);
                        }
                        let _ = tx.send(ExecEvent::Lost {
                            round: owner.round,
                            reason: reason.clone(),
                        });
                    }
                }
                let result = result.and_then(|mut file| {
                    if file
                        .metadata()
                        .map_err(|error| ReadError::Failed(error.to_string()))?
                        .len()
                        > 256 * 1024 * 1024
                    {
                        return Err(ReadError::Failed(
                            "FDB 内存读取上限为 256 MiB，请使用文件流读取".into(),
                        ));
                    }
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut file, &mut bytes)
                        .map_err(|error| ReadError::Failed(error.to_string()))?;
                    Ok(bytes)
                });
                let _ = reply.send(result);
            }
            ExecRequest::ReadTo { path, file, reply } => {
                // The caller consumes the returned handle; retain only the
                // fully verified anonymous file instead of copying it again.
                drop(file);
                let result = match active.as_mut().filter(|owner| owner.serving) {
                    Some(owner) => runtime.block_on(read_fdb(
                        owner,
                        permission.as_deref(),
                        &control,
                        &status,
                        &path,
                        pool.as_deref(),
                    )),
                    None => Err(ReadError::Busy("FDB owner 当前不在服务".into())),
                };
                if let Err(ReadError::Lost(reason)) = &result {
                    files.close_all(reason);
                    if let Some(owner) = active.take() {
                        if let Some(permit) = permission.as_ref() {
                            permit.close(owner.round);
                        }
                        let _ = tx.send(ExecEvent::Lost {
                            round: owner.round,
                            reason: reason.clone(),
                        });
                    }
                }
                let _ = reply.send(result);
            }
            ExecRequest::FdbReplicaRead { selection, reply } => {
                let result = match active.as_mut().filter(|owner| owner.serving) {
                    Some(owner) => runtime.block_on(read_fdb_selected(
                        owner,
                        permission.as_deref(),
                        &control,
                        &status,
                        fdb_loading::ReadSelection::Replica(&selection),
                        Some(selection.pool),
                    )),
                    None => Err(ReadError::Busy("FDB owner 当前不在服务".into())),
                };
                if let Err(ReadError::Lost(reason)) = &result {
                    files.close_all(reason);
                    if let Some(owner) = active.take() {
                        if let Some(permit) = permission.as_ref() {
                            permit.close(owner.round);
                        }
                        let _ = tx.send(ExecEvent::Lost {
                            round: owner.round,
                            reason: reason.clone(),
                        });
                    }
                }
                let _ = reply.send(result);
            }
            ExecRequest::FdbPrepare {
                spec,
                barcode,
                reply,
            } => {
                let result = if !writable {
                    Err(ReadError::Failed("FDB 只读模式禁止准备上传".into()))
                } else if pool
                    .as_ref()
                    .is_some_and(|pool| pool != &spec.pool_id.to_string())
                {
                    Err(ReadError::Failed("准备上传与池作用域不一致".into()))
                } else {
                    match (
                        active.as_ref().filter(|owner| owner.serving),
                        permission.as_deref(),
                    ) {
                        (Some(owner), Some(permit)) => runtime.block_on(fdb_writing::prepare(
                            owner,
                            permit,
                            &control,
                            &spec,
                            barcode.as_deref(),
                        )),
                        _ => Err(ReadError::Busy("FDB owner 当前不在服务".into())),
                    }
                };
                if let Err(ReadError::Lost(reason)) = &result {
                    files.close_all(reason);
                    if let Some(owner) = active.take() {
                        if let Some(permit) = permission.as_ref() {
                            permit.close(owner.round);
                        }
                        let _ = tx.send(ExecEvent::Lost {
                            round: owner.round,
                            reason: reason.clone(),
                        });
                    }
                }
                let _ = reply.send(result);
            }
            ExecRequest::FdbWrite {
                intent,
                file,
                reply,
            } => {
                let first = fdb_write_queue::QueuedWrite {
                    request: *intent,
                    file,
                    reply,
                };
                let queued = if writable && pool.is_none() {
                    fdb_write_queue::collect(first, &rx, &mut deferred_request, files.policy())
                } else {
                    vec![first]
                };
                let count = queued.len();
                let (requests, replies): (Vec<_>, Vec<_>) = queued
                    .into_iter()
                    .map(|queued| ((queued.request, queued.file), queued.reply))
                    .unzip();
                let results = if !writable {
                    vec![Err(ReadError::Failed("FDB owner 只读模式禁止上传".into())); count]
                } else if pool.as_ref().is_some_and(|pool| {
                    Some(pool.as_str())
                        != requests[0]
                            .0
                            .pool_id
                            .as_ref()
                            .map(|id| id.to_string())
                            .as_deref()
                }) {
                    vec![Err(ReadError::Failed("上传与池作用域不一致".into())); count]
                } else {
                    match (
                        active.as_mut().filter(|owner| owner.serving),
                        permission.as_deref(),
                    ) {
                        (Some(owner), Some(permit)) => runtime.block_on(fdb_writing::write_batch(
                            owner, permit, &control, &status, requests,
                        )),
                        _ => {
                            vec![Err(ReadError::Busy("FDB owner 当前不在服务".into())); count]
                        }
                    }
                };
                if let Some(reason) = results.iter().find_map(|result| match result {
                    Err(ReadError::Lost(reason)) => Some(reason),
                    _ => None,
                }) {
                    files.close_all(reason);
                    if let Some(owner) = active.take() {
                        if let Some(permit) = permission.as_ref() {
                            permit.close(owner.round);
                        }
                        let _ = tx.send(ExecEvent::Lost {
                            round: owner.round,
                            reason: reason.clone(),
                        });
                    }
                }
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            ExecRequest::Sync { reply, .. } => {
                let _ = reply.send(Err("FDB owner 只读控制模式禁止旧文件同步".into()));
            }
            ExecRequest::Scoped { request, .. } => match *request {
                ExecRequest::Read { reply, .. } => {
                    let _ = reply.send(Err(ReadError::Busy("FDB owner 不接受嵌套池作用域".into())));
                }
                ExecRequest::ReadTo { reply, .. } => {
                    let _ = reply.send(Err(ReadError::Busy("FDB owner 不接受嵌套池作用域".into())));
                }
                ExecRequest::Sync { reply, .. } => {
                    let _ = reply.send(Err("FDB owner 只读控制模式禁止旧文件同步".into()));
                }
                _ => {}
            },
            ExecRequest::Work => {}
        }
    }
}

#[cfg(feature = "fdb")]
async fn read_fdb(
    owner: &mut Active,
    permission: Option<&Permission>,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    path: &str,
    pool: Option<&str>,
) -> std::result::Result<std::fs::File, ReadError> {
    let pool = pool
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| ReadError::Failed("FDB 池作用域必须是 UUID".into()))?;
    read_fdb_selected(
        owner,
        permission,
        control,
        status,
        fdb_loading::ReadSelection::Path(path),
        pool,
    )
    .await
}

#[cfg(feature = "fdb")]
async fn read_fdb_selected(
    owner: &mut Active,
    permission: Option<&Permission>,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    selection: fdb_loading::ReadSelection<'_>,
    pool: Option<uuid::Uuid>,
) -> std::result::Result<std::fs::File, ReadError> {
    let (body, _activity) =
        read_fdb_result(owner, permission, control, status, selection, pool, None).await?;
    match body {
        FdbReadBody::File(file) => Ok(file),
        FdbReadBody::Range(_) => unreachable!("whole read returned range"),
    }
}

#[cfg(feature = "fdb")]
enum FdbReadBody {
    File(std::fs::File),
    Range(Option<bytes::Bytes>),
}

#[cfg(feature = "fdb")]
async fn read_fdb_result<'p>(
    owner: &mut Active,
    permission: Option<&'p Permission>,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    selection: fdb_loading::ReadSelection<'_>,
    pool: Option<uuid::Uuid>,
    range: Option<(
        super::fdb_read::range::RangeRequest,
        &super::fdb_read::range::RangeOutput,
    )>,
) -> std::result::Result<(FdbReadBody, super::permission::DeviceActivityGuard<'p>), ReadError> {
    if let Some((_, output)) = range {
        output
            .check_live()
            .map_err(|error| ReadError::Failed(error.to_string()))?;
    }
    owner.write_session = None;
    let mut read_session = owner.fdb_read_session.take();
    let lost = |error: TapeError| ReadError::Lost(format!("FDB owner 读取失败: {error}"));
    let permit = permission.ok_or_else(|| ReadError::Lost("FDB owner 缺少多数派许可".into()))?;
    let activity = permit.begin_device_activity(owner.round).map_err(lost)?;
    let source = selection
        .resolve(control, owner.round)
        .await
        .map_err(|error| {
            let reason = format!("FDB 读取来源不可用: {error}");
            if matches!(
                error.domain(),
                crate::managed_catalog::CatalogError::PoolImporting
                    | crate::managed_catalog::CatalogError::PoolBusy
            ) || matches!(selection, fdb_loading::ReadSelection::Replica(_))
                && matches!(
                    error.domain(),
                    crate::managed_catalog::CatalogError::LogicalInventoryBlocked(_)
                        | crate::managed_catalog::CatalogError::MediaUnavailable
                )
            {
                ReadError::Busy(reason)
            } else if matches!(
                error.domain(),
                crate::managed_catalog::CatalogError::Invalid(_)
            ) || matches!(selection, fdb_loading::ReadSelection::Replica(_))
                && matches!(
                    error.domain(),
                    crate::managed_catalog::CatalogError::Corrupt(_)
                )
            {
                ReadError::Failed(reason)
            } else {
                ReadError::Lost(reason)
            }
        })?
        .ok_or_else(|| ReadError::Failed("FDB 路径不存在".into()))?;
    if pool.is_some_and(|pool| pool != source.placement().pool_id) {
        return Err(ReadError::Failed("FDB 文件不属于请求的池".into()));
    }
    if let Some((_, output)) = range {
        output
            .check_live()
            .map_err(|error| ReadError::Failed(error.to_string()))?;
    }
    let fdb_loading::SelectedDrive {
        drive,
        mounted_label,
    } = match selection {
        fdb_loading::ReadSelection::Path(path) => {
            fdb_loading::select(owner, permit, control, status, path, &source).await?
        }
        fdb_loading::ReadSelection::Replica(replica) => fdb_loading::SelectedDrive {
            drive: fdb_loading::select_replica(owner, permit, control, status, replica, &source)
                .await?,
            mounted_label: None,
        },
    };
    let tracked = fdb_monitor::Tracked::new(owner.devices[drive].dev.as_ref(), "read");
    let reader = super::fdb_read::ActiveMediaReader {
        catalog: &control.catalog,
        device: &tracked,
        serial: &control.serial,
        route: control.route,
        key: owner.key,
        permission: permit,
        storage: control.storage,
    };
    let result = match (selection, range) {
        (fdb_loading::ReadSelection::Path(path), Some((request, output))) => reader
            .read_range_with_session(
                path.as_bytes(),
                pool.expect("range pool"),
                None,
                owner.files.spool_dir(),
                (&mut read_session, mounted_label),
                (request, output),
            )
            .await
            .map(|result| result.map(|(head, bytes)| (head, FdbReadBody::Range(Some(bytes))))),
        (fdb_loading::ReadSelection::Path(path), None) => reader
            .read_with_session(
                path.as_bytes(),
                pool,
                &owner.files.extent_cache_dir(),
                owner.files.spool_dir(),
                (&mut read_session, mounted_label),
            )
            .await
            .map(|result| result.map(|read| (read.verified_head, FdbReadBody::File(read.file)))),
        (fdb_loading::ReadSelection::Replica(replica), None) => reader
            .read_replica(
                replica,
                &owner.files.extent_cache_dir(),
                owner.files.spool_dir(),
            )
            .await
            .map(|result| result.map(|read| (read.verified_head, FdbReadBody::File(read.file)))),
        _ => unreachable!("range request selected a replica"),
    };
    if result.is_err() {
        fdb_monitor::io_error(
            owner,
            permit,
            control,
            &source.placement().barcode,
            source.source.volume_uuid,
            tracked.error(),
        )
        .await;
    }
    let result = result
        .map_err(
            |error| match crate::local_read_storage::classify_error(error) {
                TapeError::LocalCapacity { reason } | TapeError::LocalSpace { reason } => {
                    ReadError::Busy(reason)
                }
                error @ TapeError::MaintenanceBusy { .. } => ReadError::Busy(error.to_string()),
                TapeError::MediaUnavailable { barcode } => {
                    ReadError::Busy(format!("磁带 {barcode} 离线或在黑名单中"))
                }
                error @ TapeError::Io(_) if matches!(&error, TapeError::Io(e) if e.kind() == std::io::ErrorKind::BrokenPipe) => {
                    ReadError::Failed(error.to_string())
                }
                error @ TapeError::ReadIntegrity(_) => ReadError::Failed(error.to_string()),
                error => lost(error),
            },
        )?;
    let Some((verified_head, body)) = result else {
        owner.fdb_read_session = read_session;
        if range.is_some() {
            return Ok((FdbReadBody::Range(None), activity));
        }
        return Err(ReadError::Failed("FDB 文件在读取前已消失".into()));
    };
    for (index, device) in owner.devices.iter().enumerate() {
        if index == drive && range.is_some() {
            reservation::verify_holder_without_ua_retry(device.dev.as_ref(), owner.key)
                .map_err(lost)?;
        } else {
            reservation::verify_holder(device.dev.as_ref(), owner.key).map_err(lost)?;
        }
    }
    if control
        .catalog
        .active_library_owner(&control.serial)
        .await
        .map_err(|error| ReadError::Lost(format!("FDB owner 读取后栅栏不可用: {error}")))?
        != Some((control.route, owner.round))
    {
        return Err(ReadError::Lost("FDB owner 在读取期间改变".into()));
    }
    if !(permit.allows(owner.round, super::permission::Phase::Execution)
        || permit.allows(owner.round, super::permission::Phase::Serving))
    {
        return Err(ReadError::Lost("FDB owner 读取后多数派许可失效".into()));
    }
    owner.fdb_reads.insert(
        drive,
        fdb_loading::Mount {
            barcode: source.placement().barcode.clone(),
            volume: source.source.volume_uuid,
            pool: source.placement().pool_id,
            last_used: Instant::now(),
        },
    );
    fdb_monitor::index_state(
        owner,
        control,
        &source.placement().barcode,
        verified_head,
        false,
    )
    .await?;
    owner.fdb_read_session = read_session;
    Ok((body, activity))
}

/// 只交换卷会话，设备句柄和机械手始终归本库 owner。
fn activate_writer(a: &mut Active, files: &Arc<FileService>) {
    if Arc::ptr_eq(&a.files, files) {
        return;
    }
    if let Some(w) = a.writers.iter_mut().find(|w| Arc::ptr_eq(&w.files, files)) {
        std::mem::swap(&mut a.drive, &mut w.drive);
        std::mem::swap(&mut a.write_session, &mut w.session);
        std::mem::swap(&mut a.files, &mut w.files);
    }
}

fn ensure_writers(
    a: &mut Active,
    opts: &ExecOptions,
    root: &Arc<FileService>,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> Result<String> {
    for (i, d) in a
        .devices
        .iter()
        .enumerate()
        .filter(|(_, d)| d.kind == DeviceKind::Drive)
    {
        if a.density_support.contains_key(&i) {
            continue;
        }
        match crate::scsi::transport::retry_unit_attention("调度密度能力查询", || {
            TapeDrive::new(d.dev.as_ref()).report_density_support(false)
        }) {
            Ok(raw) => {
                a.density_support
                    .insert(i, super::scheduling::densities(&raw).unwrap_or_default());
            }
            Err(e) if ownership_lost(&e) => return Err(e),
            Err(e) => {
                warn!("{} 无法确认密度能力，不调度该驱动器: {}", d.name, e);
                a.density_support.insert(i, Default::default());
            }
        }
    }
    root.set_parallelism(
        a.devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Drive)
            .count(),
    );
    let pools = status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pools
        .clone();
    if root.target_pool().is_none()
        && let Some(pool) = pools.first()
    {
        root.bind_pool(&pool.uuid);
    }
    for pool in &pools {
        if !root
            .lanes()
            .iter()
            .any(|p| p.target_pool().as_deref() == Some(&pool.uuid))
        {
            let files = root.add_lane(&pool.uuid);
            files.close_waiting(a.round, Some(pool.uuid.clone()), "等待可用的写入驱动器");
            a.writers.push(Writer {
                drive: None,
                session: None,
                files,
            });
        }
    }
    for lane in root.lanes() {
        if !Arc::ptr_eq(&a.files, &lane) && !a.writers.iter().any(|w| Arc::ptr_eq(&w.files, &lane))
        {
            a.writers.push(Writer {
                drive: None,
                session: None,
                files: lane,
            });
        }
    }
    let snapshot = status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for lane in root.lanes() {
        let Some(barcode) = lane.tape_barcode() else {
            continue;
        };
        let allowed = pools
            .iter()
            .any(|p| Some(&p.uuid) == lane.target_pool().as_ref() && p.tapes.contains(&barcode))
            && snapshot
                .tapes
                .get(&barcode)
                .is_none_or(|t| t.state == tape_state::APPENDABLE)
            && super::management::tape_allowed(&snapshot.management, &barcode);
        if !allowed {
            lane.pause_admission();
            activate_writer(a, &lane);
            process_uploads(a, &lane, tx, true).map_err(TapeError::Ltfs)?;
            if lane.write_side_idle(a.round) {
                management::quiesce(a, &lane, tx)?;
            }
        }
    }
    let requested: Vec<_> = root
        .lanes()
        .into_iter()
        .filter(|f| f.requested() && f.tape_barcode().is_none())
        .collect();
    for target in &requested {
        // 只有已排空的写入租约可以为另一个池让出驱动器。已装载的介质本身不占池配额。
        let victim = root.lanes().into_iter().find(|f| {
            f.target_pool() != target.target_pool() && f.write_side_idle(a.round) && !f.requested()
        });
        if let Some(victim) = victim {
            victim.pause_admission();
            if victim.write_side_idle(a.round) {
                activate_writer(a, &victim);
                management::quiesce(a, &victim, tx)?;
            } else {
                victim.resume_admission(a.round);
            }
        }
    }
    let mut summaries = Vec::new();
    // 先各池一台，再补同池并发；不让第一个池在初次恢复时占掉全部资源。
    let mut lanes = root.lanes();
    lanes.sort_by_key(|f| !f.requested());
    for files in lanes {
        activate_writer(a, &files);
        if files.needs_capacity()
            && let Some(i) = a.drive
        {
            let barcode = files.tape_barcode().unwrap();
            if a.deferred
                .get(&barcode)
                .is_none_or(|until| *until <= Instant::now())
            {
                a.deferred
                    .insert(barcode.clone(), Instant::now() + Duration::from_secs(60));
                let dev = a.devices[i].dev.as_ref();
                let vol = match a.write_session.take() {
                    Some(session) => session.resume(dev, a.key)?,
                    None => LtfsVolume::mount(dev)?,
                };
                let mut entries = vol.list().len() as u64 + 1;
                vol.index().walk_directories(|_, _| entries += 1);
                let capacity = management::refresh_capacity(dev, &vol, a.round, &barcode, tx)?;
                files.calibrate_capacity(
                    super::scheduling::write_budget(&capacity, entries).map(|(_, free)| free),
                );
                a.write_session = vol.into_session();
            }
        }
        if a.drive.is_none()
            && pools
                .iter()
                .any(|p| Some(&p.uuid) == files.target_pool().as_ref())
        {
            summaries.push(ensure_write_tape(a, opts, &files, status, tx)?);
        }
    }
    activate_writer(a, root);
    Ok(summaries.join("；"))
}

/// 驱动器 Transport 只要求 Send。每个作业独占一台驱动器，期间没有机械手操作；
/// 所有作业归还句柄后，owner 才能切带、维护、退带或释放整库 PR。
fn process_all_uploads(
    a: &mut Active,
    tx: &Sender<ExecEvent>,
    flush: bool,
    max_batches: usize,
    pool: Option<&str>,
) -> std::result::Result<(), String> {
    let primary = a.files.clone();
    let mut writers = std::mem::take(&mut a.writers);
    writers.push(Writer {
        drive: a.drive.take(),
        session: a.write_session.take(),
        files: primary.clone(),
    });
    // 一台驱动的批次到期时，同步启动其他驱动已收齐的队列，避免毫秒级到期差造成串行。
    // 普通工作每台只取一批，返回 owner 循环处理停手和维护请求。
    let group_due = !flush
        && writers.iter().any(|w| {
            w.drive.is_some()
                && pool.is_none_or(|p| w.files.target_pool().as_deref() == Some(p))
                && w.files.due_in(a.round) == Some(Duration::ZERO)
        });
    let flush = flush || group_due;
    let max_batches = if group_due { 1 } else { max_batches };
    let mut results = Vec::new();
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for mut writer in writers {
            let Some(di) = writer
                .drive
                .filter(|_| pool.is_none_or(|p| writer.files.target_pool().as_deref() == Some(p)))
            else {
                results.push((writer, Ok(())));
                continue;
            };
            let d = &mut a.devices[di];
            let device = ManagedDevice {
                name: d.name.clone(),
                serial: d.serial.clone(),
                kind: d.kind,
                dev: std::mem::replace(&mut d.dev, Box::new(ClosedTransport)),
            };
            let mut job = Active {
                #[cfg(feature = "fdb")]
                fdb_reads: Default::default(),
                #[cfg(feature = "fdb")]
                fdb_read_session: None,
                #[cfg(feature = "fdb")]
                fdb_reclaim_source_session: None,
                #[cfg(feature = "fdb")]
                fdb_reclaim_format_source: None,
                #[cfg(feature = "fdb")]
                fdb_pending_import: Default::default(),
                #[cfg(feature = "fdb")]
                fdb_monitor: Default::default(),
                files: writer.files.clone(),
                writers: Vec::new(),
                next_seq: a.next_seq.clone(),
                density_support: Default::default(),
                deferred: Default::default(),
                management: None,
                round: a.round,
                key: a.key,
                devices: vec![device],
                serving: true,
                drive: Some(0),
                write_session: writer.session.take(),
                read: None,
                seq: a.seq,
                reclaim: None,
                reclaim_failures: 0,
                reclaim_given_up: None,
                #[cfg(feature = "fdb")]
                reclaim_copy_stall: None,
            };
            jobs.push((
                di,
                scope.spawn(move || {
                    let result =
                        process_uploads_limited(&mut job, &writer.files, tx, flush, max_batches);
                    writer.session = job.write_session.take();
                    (writer, job.devices.remove(0), result)
                }),
            ));
        }
        for (di, job) in jobs {
            match job.join() {
                Ok((writer, device, result)) => {
                    a.devices[di] = device;
                    results.push((writer, result));
                }
                Err(_) => results.push((
                    Writer {
                        drive: Some(di),
                        session: None,
                        files: primary.clone(),
                    },
                    Err("驱动器写入作业异常退出，必须接管恢复".into()),
                )),
            }
        }
    });
    let mut error = None;
    for (writer, result) in results {
        if let Err(e) = result {
            error.get_or_insert(e);
        }
        if Arc::ptr_eq(&writer.files, &primary) {
            a.drive = writer.drive;
            a.write_session = writer.session;
        } else {
            a.writers.push(writer);
        }
    }
    error.map_or(Ok(()), Err)
}

fn switch_writers(
    a: &mut Active,
    opts: &ExecOptions,
    root: &Arc<FileService>,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> std::result::Result<(), String> {
    for files in root.lanes() {
        activate_writer(a, &files);
        if let Some(state) = files.switch_requested(a.round) {
            switch_tape(a, opts, &files, status, tx, state)?;
        }
    }
    activate_writer(a, root);
    Ok(())
}

fn checkpoint_all(a: &mut Active, tx: &Sender<ExecEvent>) -> Result<()> {
    let original = a.files.clone();
    let lanes: Vec<_> = a
        .writers
        .iter()
        .map(|w| w.files.clone())
        .chain([original.clone()])
        .collect();
    for files in lanes {
        activate_writer(a, &files);
        checkpoint_write_tape(a, &files, tx)?;
    }
    activate_writer(a, &original);
    Ok(())
}

/// 计划停机。顺序不能换：
///
/// 1. 关掉文件服务，不再收新的上传；
/// 2. 把队列里已完成的上传落带并提交，让卷停在一个完整的尾部（失败也继续——卷交给下一个
///    执行者按恢复协议收尾，那条路本来就存在）；
/// 3. 给驱动器发 UNLOAD。Holo 的 handler 不收到 UNLOAD 不落盘（P4 查出来的），真实驱动器上
///    这也是让介质回到可取走状态的一步；
/// 4. **最后**才释放预留。释放只是计划移交的优化：不释放同样是安全的（下一个执行者会抢占），
///    但会在设备上留下一个已经不存在的持有者，让下一轮多绕一次抢占。正因为它是优化，
///    绝不能提前做——只有确认本线程不会再碰设备之后，放掉这层保护才是对的。
fn shut_down(mut a: Active, files: &FileService, tx: &Sender<ExecEvent>) {
    let root = a.files.clone();
    info!("执行线程: 轮次 {} 计划停机", a.round);
    a.files.drain();
    for writer in &a.writers {
        writer.files.drain();
    }
    if a.serving
        && let Err(e) = process_all_uploads(&mut a, tx, true, usize::MAX, None)
    {
        warn!("执行线程: 停机前落带失败: {}；卷留给下一个执行者收尾", e);
        root.close_all("停机提交失败");
        return;
    }
    if a.serving
        && let Err(e) = checkpoint_all(&mut a, tx)
    {
        warn!("执行线程: 停机检查点失败: {}；保留介质和预留，等待恢复", e);
        root.close_all("停机检查点失败");
        return;
    }
    files.close("正在停机");
    for writer in &a.writers {
        writer.files.close("正在停机");
    }
    let mut drives: Vec<usize> = [
        a.drive,
        a.read.as_ref().map(|(i, ..)| *i),
        a.reclaim.as_ref().map(|r| r.drive),
    ]
    .into_iter()
    .flatten()
    .collect();
    drives.extend(a.writers.iter().filter_map(|w| w.drive));
    drives.sort_unstable();
    drives.dedup();
    for i in drives {
        if let Err(e) = TapeDrive::new(a.devices[i].dev.as_ref()).unload() {
            warn!("执行线程: {} 退带失败: {}", a.devices[i].name, e);
        }
    }
    for d in &a.devices {
        match reservation::release_and_unregister(d.dev.as_ref(), a.key) {
            Ok(()) => info!("执行线程: {} 的预留已释放", d.name),
            // 已经被抢占的设备本来就不归我们了，不是错误
            Err(e) => warn!("执行线程: {} 释放预留失败: {}", d.name, e),
        }
    }
}

fn takeover(
    provider: &dyn DeviceProvider,
    opts: &ExecOptions,
    round: u64,
    permission: Option<&Arc<Permission>>,
    files: Arc<FileService>,
) -> Result<Active> {
    takeover_with(provider, opts, round, permission, files, |devices, key| {
        isolate_devices(devices, key, permission.is_none())
    })
}

fn takeover_with(
    provider: &dyn DeviceProvider,
    opts: &ExecOptions,
    round: u64,
    permission: Option<&Arc<Permission>>,
    files: Arc<FileService>,
    isolate: impl FnOnce(&[ManagedDevice], ReservationKey) -> Result<()>,
) -> Result<Active> {
    let key = ReservationKey::new(opts.node_id, round);
    let mut devices = provider.open_all()?;
    if let Some(permission) = permission {
        for d in &mut devices {
            let inner = std::mem::replace(&mut d.dev, Box::new(ClosedTransport));
            d.dev = Box::new(GuardedTransport::new(inner, permission.clone(), round));
        }
    }
    isolate(&devices, key)?;
    Ok(Active {
        #[cfg(feature = "fdb")]
        fdb_reads: Default::default(),
        #[cfg(feature = "fdb")]
        fdb_read_session: None,
        #[cfg(feature = "fdb")]
        fdb_reclaim_source_session: None,
        #[cfg(feature = "fdb")]
        fdb_reclaim_format_source: None,
        #[cfg(feature = "fdb")]
        fdb_pending_import: Default::default(),
        #[cfg(feature = "fdb")]
        fdb_monitor: Default::default(),
        files,
        writers: Vec::new(),
        next_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        density_support: Default::default(),
        deferred: Default::default(),
        management: None,
        round,
        key,
        devices,
        serving: false,
        drive: None,
        write_session: None,
        read: None,
        seq: 0,
        reclaim: None,
        reclaim_failures: 0,
        reclaim_given_up: None,
        #[cfg(feature = "fdb")]
        reclaim_copy_stall: None,
    })
}

fn isolate_devices(
    devices: &[ManagedDevice],
    key: ReservationKey,
    allow_unsupported_changer: bool,
) -> Result<()> {
    for d in devices {
        match reservation::fence(d.dev.as_ref(), key)? {
            FenceOutcome::Fenced { before, .. } => {
                info!(
                    "执行线程: {} 已隔离（原持有者 {:x?}）",
                    d.name,
                    before.holder.map(|h| h.0)
                );
            }
            FenceOutcome::Unsupported
                if d.kind == DeviceKind::Changer && allow_unsupported_changer =>
            {
                warn!("执行线程: 换带器 {} 不支持持久预留，降级为库存核对", d.name);
            }
            FenceOutcome::Unsupported => {
                return Err(TapeError::NotReady(format!(
                    "驱动器 {} 不支持持久预留",
                    d.name
                )));
            }
            FenceOutcome::Superseded { holder } => {
                return Err(TapeError::NotReady(format!(
                    "{} 已被更新的轮次持有（节点 {} 轮次 {}）",
                    d.name,
                    holder.node(),
                    holder.round()
                )));
            }
            FenceOutcome::Unconfirmed { reason, .. } => {
                return Err(TapeError::NotReady(format!(
                    "{} 隔离未能确认: {}",
                    d.name, reason
                )));
            }
        }
    }
    Ok(())
}

// 仅用于转移 Box 所有权，不会执行设备命令。
struct ClosedTransport;
impl TapeTransport for ClosedTransport {
    fn identity(&self) -> &str {
        "已关闭"
    }
    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
        Err(TapeError::NotReady("设备句柄已关闭".into()))
    }
    fn execute_read(
        &self,
        _: &[u8],
        _: &mut [u8],
        _: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.execute_no_data(&[], 0)
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.execute_no_data(&[], 0)
    }
}

/// 带上实际写掉的字节：数据分区的最大容量减去剩余容量。读不到就返回 0。
/// 它与索引里活着的字节之差，就是被重写的旧副本和收尾放弃的块占的空间。
fn bytes_written_on(dev: &dyn TapeTransport) -> u64 {
    crate::ltfs::mam::Mam::with_partition(dev, 1)
        .read_partition_capacity()
        .ok()
        .flatten()
        .map(|pc| pc.maximum.saturating_sub(pc.remaining))
        .unwrap_or(0)
}

/// 本轮写下的下一个版本号。轮次全局单调，一轮之内只有这一个执行者在串行写入。
fn next_version(a: &mut Active) -> String {
    a.seq = a
        .next_seq
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    format!("{}.{}", a.round, a.seq)
}

/// 换带器视角下的一个驱动器。
struct DriveSlot {
    /// 在 `Active::devices` 里的下标
    dev: usize,
    /// 换带器里的元素地址
    addr: u16,
    /// 里面装着的磁带与它原来的槽位
    loaded: Option<(String, Option<u16>)>,
}

struct Inventory {
    drives: Vec<DriveSlot>,
    /// 条码 → 存储槽地址（不含已在驱动器里的）
    slots: std::collections::BTreeMap<String, u16>,
    empty_slots: Vec<u16>,
    cleaning: std::collections::BTreeSet<String>,
}

fn inventory(devices: &[ManagedDevice]) -> Result<Inventory> {
    inventory_inner(devices, false)
}

fn inventory_inner(devices: &[ManagedDevice], strict: bool) -> Result<Inventory> {
    let changer = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| TapeError::NotReady("逻辑库没有配置换带器".into()))?;
    let mut mc = MediumChanger::new(changer.dev.as_ref());
    mc.load_address_map()?;
    let elems = mc.read_all_status()?;
    inventory_elements(devices, &elems, strict)
}

fn inventory_elements(
    devices: &[ManagedDevice],
    elems: &[crate::changer::element::ElementStatus],
    strict: bool,
) -> Result<Inventory> {
    let tag = |e: &crate::changer::element::ElementStatus| {
        e.volume_tag
            .as_deref()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty())
    };
    let mut inv = Inventory {
        drives: Vec::new(),
        slots: Default::default(),
        empty_slots: Vec::new(),
        cleaning: Default::default(),
    };
    let mut barcodes = std::collections::BTreeSet::new();
    let mut addresses = std::collections::BTreeSet::new();
    for e in elems {
        if strict
            && (!addresses.insert(e.address)
                || e.full && tag(e).is_none_or(|barcode| !barcodes.insert(barcode)))
        {
            return Err(TapeError::NotReady(
                "FDB 库存存在重复地址/条码或无条码的占用元素".into(),
            ));
        }
        if e.is_cleaning()
            && let Some(b) = tag(e)
        {
            inv.cleaning.insert(b);
        }
        match e.element_type {
            ElementType::DataTransfer => {
                let Some(id) = e.drive_id.as_deref().map(str::trim) else {
                    continue;
                };
                let matches: Vec<_> = devices
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| {
                        d.kind == DeviceKind::Drive
                            && (id.contains(&d.serial) || d.serial.contains(id))
                    })
                    .map(|(i, _)| i)
                    .collect();
                if strict && (id.is_empty() || matches.len() > 1) {
                    return Err(TapeError::NotReady("FDB 库存驱动器身份含糊".into()));
                }
                let hit = matches.first().copied();
                if let Some(dev) = hit {
                    inv.drives.push(DriveSlot {
                        dev,
                        addr: e.address,
                        loaded: if e.full {
                            tag(e).map(|b| (b, e.source_address))
                        } else {
                            None
                        },
                    });
                }
            }
            ElementType::Storage if e.full => {
                if let Some(b) = tag(e) {
                    inv.slots.insert(b, e.address);
                }
            }
            ElementType::Storage => inv.empty_slots.push(e.address),
            _ => {}
        }
    }
    if strict {
        let expected = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Drive)
            .count();
        let unique: std::collections::BTreeSet<_> = inv.drives.iter().map(|d| d.dev).collect();
        if unique.len() != expected || inv.drives.len() != expected {
            return Err(TapeError::NotReady(
                "FDB 库存无法唯一映射全部配置驱动器".into(),
            ));
        }
    }
    Ok(inv)
}

fn migration_allowed(a: &Active, st: &super::node::NodeStatus, pool: &str) -> bool {
    let limit = st.management["pools"][pool]["mountlimit"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    limit == 0
        || a.writers
            .iter()
            .filter(|w| w.drive.is_some() && w.files.target_pool().as_deref() == Some(pool))
            .count()
            < limit
}

fn available_drive(a: &Active, i: usize) -> bool {
    !a.writers.iter().any(|w| w.drive == Some(i)) && a.reclaim.as_ref().is_none_or(|r| r.drive != i)
}

fn move_medium(devices: &[ManagedDevice], from: u16, to: u16) -> Result<()> {
    let changer = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| TapeError::NotReady("没有换带器".into()))?;
    let mut mc = MediumChanger::new(changer.dev.as_ref());
    mc.load_address_map()?;
    mc.move_medium(from, to)
}

/// 把驱动器里的带卸回原槽位（原槽位被占则用第一个空槽）。
fn unload_drive(devices: &[ManagedDevice], inv: &Inventory, drive: &DriveSlot) -> Result<()> {
    let Some((barcode, home)) = &drive.loaded else {
        return Ok(());
    };
    let dest = home
        .filter(|h| inv.empty_slots.contains(h))
        .or(inv.empty_slots.first().copied())
        .ok_or_else(|| TapeError::NotReady("没有空槽位可卸带".into()))?;
    // 先让驱动器退带；有的库要求这样，模拟设备上是空操作
    TapeDrive::new(devices[drive.dev].dev.as_ref()).unload()?;
    info!("执行线程: 卸带 {} -> 槽位 {:#06x}", barcode, dest);
    move_medium(devices, drive.addr, dest)
}

fn wait_ready(dev: &dyn TapeTransport) -> Result<()> {
    let drive = TapeDrive::new(dev);
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        match drive.test_unit_ready() {
            Ok(true) => return Ok(()),
            Ok(false)
            | Err(TapeError::ScsiCommand {
                sense_key: 0x02, ..
            }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(false) => return Err(TapeError::NotReady("装载后驱动器一直未就绪".into())),
            Err(e) => return Err(e),
        }
    }
}

struct Candidate {
    barcode: String,
    pool_uuid: String,
    pool_name: String,
    file_limit: u64,
    fill: Option<(u64, u64)>,
}

/// 选一盘可写的带并开始服务：优先已在驱动器里的，其次已用得最多的（写满一盘再开下一盘，
/// 而不是把数据摊到所有带上），再其次按条码。需要时装载；空白带首次使用时格式化并写池标记。
/// 未归属的磁带绝不触碰；带上是别的数据、或池标记不符的，标记后跳过，等人处理。
fn ensure_write_tape(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> Result<String> {
    a.write_session = None;
    a.drive = None;
    if files.target_pool().is_none()
        && let Some(pool) = status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pools
            .first()
    {
        files.bind_pool(&pool.uuid);
    }
    let target_pool = files.target_pool();
    let mut inv = inventory(&a.devices)?;
    let mut cands: Vec<Candidate> = {
        let st = status.lock().unwrap_or_else(|e| e.into_inner());
        st.pools
            .iter()
            .filter(|p| target_pool.as_ref().is_none_or(|target| target == &p.uuid))
            .flat_map(|p| p.tapes.iter().map(move |b| (p, b)))
            .filter(|(_, b)| {
                if a.deferred
                    .get(*b)
                    .is_some_and(|until| *until > Instant::now())
                    || inv.cleaning.contains(*b)
                    || !super::management::tape_allowed(&st.management, b)
                {
                    return false;
                }
                st.tapes
                    .get(*b)
                    .is_none_or(|t| t.state == tape_state::APPENDABLE)
            })
            .map(|(p, b)| Candidate {
                barcode: b.clone(),
                pool_uuid: p.uuid.clone(),
                pool_name: p.name.clone(),
                file_limit: p.file_limit,
                fill: st.management["tapes"][b]["capacity"]["maximum"]
                    .as_u64()
                    .zip(st.management["tapes"][b]["capacity"]["remaining"].as_u64())
                    .filter(|(total, remaining)| *total > 0 && remaining <= total)
                    .map(|(total, remaining)| (total - remaining, total)),
            })
            .collect()
    };
    let waiting = !cands.is_empty() && a.writers.iter().any(|w| w.drive.is_some());
    {
        let st = status.lock().unwrap_or_else(|e| e.into_inner());
        cands.retain(|c| {
            migration_allowed(a, &st, &c.pool_uuid)
                && super::management::check_media(
                    st.management["pools"][&c.pool_uuid]["mediarestriction"]
                        .as_str()
                        .unwrap_or("none"),
                    &c.barcode,
                )
                .is_ok()
                && inv.drives.iter().any(|d| {
                    available_drive(a, d.dev)
                        && a.density_support.get(&d.dev).is_some_and(|caps| {
                            super::scheduling::compatible(caps, &c.barcode, true)
                        })
                        && super::management::drive_allowed(
                            &st.management,
                            &a.devices[d.dev].serial,
                            'm',
                        )
                })
        });
    }
    let in_drive = |inv: &Inventory, b: &str| {
        inv.drives
            .iter()
            .any(|d| d.loaded.as_ref().is_some_and(|(x, _)| x == b))
    };
    cands.retain(|c| in_drive(&inv, &c.barcode) || inv.slots.contains_key(&c.barcode));
    cands.sort_by(|x, y| {
        in_drive(&inv, &y.barcode)
            .cmp(&in_drive(&inv, &x.barcode))
            .then(super::scheduling::fill_order(x.fill, y.fill))
            .then(x.barcode.cmp(&y.barcode))
    });
    let mut notes = Vec::new();
    let round = a.round;
    let mark = |barcode: &str, state: &str| {
        let _ = tx.send(ExecEvent::TapeState {
            round,
            barcode: barcode.to_string(),
            state: state.to_string(),
        });
    };

    for c in &cands {
        let eligible = |d: &DriveSlot| {
            let st = status.lock().unwrap_or_else(|e| e.into_inner());
            available_drive(a, d.dev)
                && a.density_support
                    .get(&d.dev)
                    .is_some_and(|caps| super::scheduling::compatible(caps, &c.barcode, true))
                && super::management::drive_allowed(&st.management, &a.devices[d.dev].serial, 'm')
        };
        // 1. 确保它在某个驱动器里
        let slot =
            match inv.drives.iter().position(|d| {
                eligible(d) && d.loaded.as_ref().is_some_and(|(b, _)| *b == c.barcode)
            }) {
                Some(i) => i,
                None => {
                    let Some(i) = inv
                        .drives
                        .iter()
                        .position(|d| eligible(d) && d.loaded.is_none())
                    else {
                        notes.push("没有空闲的驱动器".to_string());
                        break;
                    };
                    let Some(&from) = inv.slots.get(&c.barcode) else {
                        continue;
                    };
                    info!(
                        "执行线程: 装载 {} (槽位 {:#06x}) -> 驱动器 {}",
                        c.barcode, from, a.devices[inv.drives[i].dev].name
                    );
                    if let Err(e) = move_medium(&a.devices, from, inv.drives[i].addr)
                        .and_then(|_| wait_ready(a.devices[inv.drives[i].dev].dev.as_ref()))
                    {
                        notes.push(format!("{} 装载失败: {}", c.barcode, e));
                        mark(&c.barcode, tape_state::CHECK);
                        continue;
                    }
                    inv.drives[i].loaded = Some((c.barcode.clone(), Some(from)));
                    inv.slots.remove(&c.barcode);
                    inv.empty_slots.retain(|s| *s != from);
                    inv.empty_slots.insert(0, from);
                    i
                }
            };
        let di = inv.drives[slot].dev;
        // 驱动器转为写入用途，旧的只读索引及空闲卸带计时都不再适用。
        if a.read.as_ref().is_some_and(|(i, ..)| *i == di) {
            a.read = None;
        }
        match open_candidate(a, opts, files, tx, c, di)? {
            Ok(mut summary) => {
                a.drive = Some(di);
                if !notes.is_empty() {
                    summary.push_str(&format!("（跳过：{}）", notes.join("；")));
                }
                return Ok(summary);
            }
            Err((note, state)) => {
                // 这盘不能用：记下原因，把它卸回槽位，驱动器留给下一盘候选
                notes.push(note);
                if !state.is_empty() {
                    mark(&c.barcode, state);
                } else {
                    a.deferred
                        .insert(c.barcode.clone(), Instant::now() + Duration::from_secs(60));
                }
                if let Err(e) = unload_drive(&a.devices, &inv, &inv.drives[slot]) {
                    warn!("执行线程: 卸带 {} 失败: {}", c.barcode, e);
                } else if let Some((b, home)) = inv.drives[slot].loaded.take() {
                    let dest = home
                        .filter(|h| inv.empty_slots.contains(h))
                        .or(inv.empty_slots.first().copied());
                    if let Some(dest) = dest {
                        inv.empty_slots.retain(|s| *s != dest);
                        inv.slots.insert(b, dest);
                    }
                }
            }
        }
    }

    // 没有可写的带。报告驱动器里那些我们不会碰的带，便于运维判断
    for d in &inv.drives {
        if let Some((b, _)) = &d.loaded
            && !cands.iter().any(|c| c.barcode == *b)
        {
            notes.push(format!(
                "{} 里的 {} 未归属或不可写，不触碰",
                a.devices[d.dev].name, b
            ));
        }
    }
    let why = if notes.is_empty() {
        "池里没有已归属且可写的磁带".to_string()
    } else {
        notes.join("；")
    };
    let pool = files.target_pool();
    if waiting {
        files.close_waiting(a.round, pool, &why);
    } else {
        files.close_no_tape(a.round, pool, &why);
    }
    Ok(format!("仅持有预留：{}", why))
}

/// 识别、（需要时）格式化、挂载并开放一盘已在驱动器里的候选带。
/// 外层 `Err` 是失去执行资格之类必须中止的错误；内层 `Err` 是"这盘不能用"及应标记的状态。
#[allow(clippy::type_complexity)]
fn open_candidate(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    tx: &Sender<ExecEvent>,
    c: &Candidate,
    di: usize,
) -> Result<std::result::Result<String, (String, &'static str)>> {
    let dev = a.devices[di].dev.as_ref();
    // 盒带仍在驱动器里不代表介质已上带：计划停机会 UNLOAD 但不搬回槽位。
    // 在本轮设备隔离后显式 LOAD，再等待就绪，不能把 02/04/02 误记为坏带。
    TapeDrive::new(dev).load()?;
    wait_ready(dev)?;
    let media = crate::scsi::transport::retry_unit_attention("调度密度能力查询", || {
        TapeDrive::new(dev).report_density_support(true)
    })?;
    if !super::scheduling::densities(&media)
        .is_some_and(|caps| super::scheduling::compatible(&caps, &c.barcode, true))
    {
        return Ok(Err((
            format!("{} 当前介质格式不可写，不修改介质", c.barcode),
            "",
        )));
    }
    // 2. 带上是什么
    match probe_format(dev) {
        Ok(FormatProbe::Ltfs) => {}
        Ok(FormatProbe::Blank) => {
            let _ = tx.send(ExecEvent::Management {
                round: a.round,
                command: super::state::Command::ObserveTape {
                    barcode: c.barcode.clone(),
                    observation: serde_json::json!({"invalidate":true,"reason":"空白带即将格式化"}),
                },
            });
            info!(
                "执行线程: {} 是空白带，归属池 {}，首次使用前格式化",
                c.barcode, c.pool_name
            );
            let mk = MkltfsOptions {
                volume_id: c.barcode.chars().take(6).collect(),
                block_size: opts.block_size,
                ..Default::default()
            };
            if let Err(e) = mkltfs(dev, &mk) {
                if ownership_lost(&e) {
                    return Err(e);
                }
                return Ok(Err((
                    format!("{} 格式化失败: {}", c.barcode, e),
                    tape_state::CHECK,
                )));
            }
        }
        Ok(FormatProbe::Foreign(what)) => {
            return Ok(Err((
                format!("{} 上是别的数据（{}），不自动覆盖", c.barcode, what),
                tape_state::LABEL_MISMATCH,
            )));
        }
        Err(e) if ownership_lost(&e) => return Err(e),
        Err(e) => {
            return Ok(Err((
                format!("{} 无法识别: {}", c.barcode, e),
                tape_state::CHECK,
            )));
        }
    }

    // 3. 挂载（恢复协议），需要时收尾
    let mut vol = match LtfsVolume::mount(dev) {
        Ok(v) => v,
        Err(e) if ownership_lost(&e) => return Err(e),
        Err(e) => {
            return Ok(Err((
                format!("{} 无法挂载: {}", c.barcode, e),
                tape_state::CHECK,
            )));
        }
    };
    vol.set_reservation_guard(Some(a.key));
    let tail = vol.recovery().dp.tail;
    let mut summary = format!(
        "{} [{}]: gen={} 文件 {} 个 尾部 {:?}",
        a.devices[di].name,
        c.barcode,
        vol.index().generation,
        vol.list().len(),
        tail
    );
    if !vol.writable() && matches!(tail, TailKind::UnindexedData | TailKind::TruncatedIndex) {
        let policy = if opts.salvage {
            TailPolicy::Salvage
        } else {
            TailPolicy::Discard
        };
        let rep = vol.close_tail(policy)?;
        summary.push_str(&format!(
            "；已收尾：放弃块 {}..{}，新索引 gen={}",
            rep.abandoned_first_block,
            rep.abandoned_end_block.saturating_sub(1),
            rep.generation
        ));
    }
    if !vol.writable() {
        return Ok(Err((
            format!(
                "{} 只读: {}",
                c.barcode,
                vol.restricted_reason().unwrap_or("-")
            ),
            tape_state::CHECK,
        )));
    }

    // 4. 池标记（LTFS 2.5.1 F.4）：没有就写上，不符就不用
    match vol.root_xattr(XATTR_POOL_UUID).map(str::to_string) {
        Some(u) if u == c.pool_uuid => {}
        Some(u) => {
            return Ok(Err((
                format!(
                    "{} 的池标记是 {}，与归属 {} 不符",
                    c.barcode, u, c.pool_uuid
                ),
                tape_state::LABEL_MISMATCH,
            )));
        }
        None => {
            vol.set_root_xattr(XATTR_POOL_UUID, &c.pool_uuid)?;
            vol.set_root_xattr(XATTR_POOL_NAME, &c.pool_name)?;
            vol.commit()?;
            summary.push_str("；已写入池标记");
        }
    }

    let session_epoch = dev.session_epoch();
    // 5. 还写得下吗
    let (list, bytes_used) = catalog_of(vol.index());
    let files_now = list.iter().filter(|r| !is_directory(&r.metadata)).count() as u64;
    let mut index_entries = vol.list().len() as u64 + 1;
    vol.index().walk_directories(|_, _| index_entries += 1);
    let capacity = management::refresh_capacity(dev, &vol, a.round, &c.barcode, tx)?;
    // 把这盘带的完整列表交给 Raft 层：目录落后于磁带时据此对账（以磁带为准）
    let _ = tx.send(ExecEvent::Committed {
        round: a.round,
        barcode: c.barcode.clone(),
        volume_uuid: vol.label().volume_uuid.to_string(),
        generation: vol.index().generation,
        files_total: list.iter().filter(|r| !is_directory(&r.metadata)).count() as u64,
        bytes_used,
        bytes_written: capacity["maximum"]
            .as_u64()
            .zip(capacity["remaining"].as_u64())
            .map(|(m, r)| m.saturating_sub(r))
            .unwrap_or(0),
        files: list,
        full: true,
    });
    let Some((usable_capacity, free_bytes)) =
        super::scheduling::write_budget(&capacity, index_entries)
    else {
        return Ok(Err((
            format!("{} MAM 容量未知，暂停写入准入；保留读取能力", c.barcode),
            "",
        )));
    };
    let remaining = capacity["remaining"].as_u64().unwrap();
    if files_now >= c.file_limit {
        return Ok(Err((
            format!("{} 文件数 {} 已到上限", c.barcode, files_now),
            tape_state::DATA_FULL,
        )));
    }
    if free_bytes == 0 {
        return Ok(Err((
            format!("{} 已满（剩余 {} MiB）", c.barcode, remaining >> 20),
            tape_state::FULL,
        )));
    }

    files.open(
        a.round,
        TapeIdent {
            barcode: c.barcode.clone(),
            pool_uuid: c.pool_uuid.clone(),
        },
        TapeLimits {
            file_limit: c.file_limit,
            usable_capacity,
        },
        vol.index(),
        free_bytes,
        true,
    );
    if dev.session_epoch() == session_epoch {
        a.write_session = vol.into_session();
    }
    summary.push_str(&format!("；可用 {} MiB", free_bytes >> 20));
    Ok(Ok(summary))
}

/// 已接纳写入的卷在离开驱动器前收束增量；不触碰读带、拒绝候选或未分配介质。
fn checkpoint_write_tape(
    a: &mut Active,
    files: &FileService,
    tx: &Sender<ExecEvent>,
) -> Result<()> {
    let Some(i) = a.drive else { return Ok(()) };
    let tape = files
        .tape()
        .ok_or_else(|| TapeError::NotReady("缺少写入卷身份，不能生成卸载检查点".into()))?;
    reservation::verify_holder(a.devices[i].dev.as_ref(), a.key)?;
    let inv = inventory(&a.devices)?;
    if !inv
        .drives
        .iter()
        .any(|d| d.dev == i && d.loaded.as_ref().is_some_and(|(b, _)| *b == tape.barcode))
    {
        return Err(TapeError::NotReady("卸载检查点的介质与写入卷不符".into()));
    }
    let dev = a.devices[i].dev.as_ref();
    let mut vol = match a.write_session.take() {
        Some(session) => session.resume(dev, a.key)?,
        None => LtfsVolume::mount(dev)?,
    };
    if !vol.needs_checkpoint() {
        return Ok(());
    }
    vol.set_reservation_guard(Some(a.key));
    vol.commit()?;
    let (list, bytes_used) = catalog_of(vol.index());
    let capacity = management::refresh_capacity(dev, &vol, a.round, &tape.barcode, tx)?;
    let _ = tx.send(ExecEvent::Committed {
        round: a.round,
        barcode: tape.barcode,
        volume_uuid: vol.label().volume_uuid.to_string(),
        generation: vol.index().generation,
        files_total: list.iter().filter(|r| !is_directory(&r.metadata)).count() as u64,
        bytes_used,
        bytes_written: capacity["maximum"]
            .as_u64()
            .zip(capacity["remaining"].as_u64())
            .map(|(m, r)| m - r)
            .unwrap_or(0),
        files: list,
        full: true,
    });
    Ok(())
}

/// 当前带写满或到文件数上限：把队列里剩下的落带，标记状态，卸回槽位，换下一盘。
fn switch_tape(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
    new_state: &str,
) -> std::result::Result<String, String> {
    process_uploads(a, files, tx, true)?;
    checkpoint_write_tape(a, files, tx).map_err(|e| e.to_string())?;
    let barcode = files.tape().map(|t| t.barcode).unwrap_or_default();
    info!("执行线程: {} 转为 {}，换下一盘", barcode, new_state);
    files.close(&format!("{} 已 {}，正在换带", barcode, new_state));
    let _ = tx.send(ExecEvent::TapeState {
        round: a.round,
        barcode: barcode.clone(),
        state: new_state.to_string(),
    });
    // 状态经 Raft 应用有延迟；本地先记住，免得马上又选中它
    {
        let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
        st.tapes.entry(barcode.clone()).or_default().state = new_state.to_string();
    }
    if let Ok(inv) = inventory(&a.devices)
        && let Some(d) = inv
            .drives
            .iter()
            .find(|d| d.loaded.as_ref().is_some_and(|(b, _)| *b == barcode))
        && let Err(e) = unload_drive(&a.devices, &inv, d)
    {
        warn!("执行线程: 卸带 {} 失败: {}", barcode, e);
    }
    ensure_write_tape(a, opts, files, status, tx).map_err(|e| e.to_string())
}

fn prepare_parent_directories(
    vol: &mut LtfsVolume,
    path: &str,
    version: &str,
    files: &FileService,
    changed: &mut std::collections::BTreeSet<String>,
    touch_parent: bool,
) -> Result<()> {
    let parts: Vec<_> = path.trim_matches('/').split('/').collect();
    let mut parent = String::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        parent.push('/');
        parent.push_str(part);
        let mut metadata = match files
            .stat(&parent)
            .map_err(|e| TapeError::Ltfs(e.to_string()))?
        {
            Some(st) if is_directory(&st.metadata) => {
                super::files::directory_metadata(&st.metadata)
                    .map_err(|e| TapeError::Ltfs(e.to_string()))?
            }
            Some(_) => return Err(TapeError::Ltfs(format!("父路径 {} 不是目录", parent))),
            None => crate::ltfs::volume::FileMetadata::replacement(Vec::new()),
        };
        if touch_parent && path.rsplit_once('/').is_some_and(|(p, _)| p == parent) {
            let now = crate::ltfs::label::ltfs_time_now();
            metadata.meta.modify_time = now.clone();
            metadata.meta.change_time = now;
        }
        vol.remove_file(&tombstone_path(&parent))?;
        vol.put_catalog_directory(&parent, version, &metadata)?;
        changed.insert(parent.clone());
    }
    Ok(())
}

/// 把文件服务里已完成的上传成批落带：一次挂载、逐个追加、一次提交，然后发布。
/// 返回 `Err(原因)` 表示本轮不能再继续（失去资格，或提交结果未定需要重新恢复）。
fn process_uploads(
    a: &mut Active,
    files: &FileService,
    tx: &Sender<ExecEvent>,
    flush: bool,
) -> std::result::Result<(), String> {
    process_uploads_limited(a, files, tx, flush, usize::MAX)
}

fn process_uploads_limited(
    a: &mut Active,
    files: &FileService,
    tx: &Sender<ExecEvent>,
    flush: bool,
    max_batches: usize,
) -> std::result::Result<(), String> {
    let Some(i) = a.drive else {
        return Ok(());
    };
    let mut batches = 0;
    while let Some((batch, uploads)) = if flush {
        files.take_batch_now(a.round)
    } else {
        files.take_batch(a.round)
    } {
        info!(
            "执行线程: 开始批次 pool={} tape={} drive={} files={}",
            files.target_pool().unwrap_or_default(),
            files.tape_barcode().unwrap_or_default(),
            a.devices[i].serial,
            uploads.len()
        );
        let dev = a.devices[i].dev.as_ref();
        let (round, key) = (a.round, a.key);
        let mut seq = a.seq;
        let session = a.write_session.take();
        let mut sampled_budget = None;
        let result = (|| -> Result<ExecEvent> {
            let mut vol = match session {
                Some(session) => session.resume(dev, key)?,
                None => LtfsVolume::mount(dev)?,
            };
            vol.set_reservation_guard(Some(key));
            let mut changed = std::collections::BTreeSet::new();
            for u in &uploads {
                seq = a
                    .next_seq
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                let ver = format!("{}.{}", round, seq);
                if let Some(change) = &u.node_change {
                    vol.change_node_metadata(&u.path, change)?;
                    vol.set_catalog_version(&u.path, &ver)?;
                    changed.insert(u.path.clone());
                    continue;
                }
                if let Some((key, attr)) = &u.xattr_change {
                    if let Some(attr) = attr {
                        vol.set_node_xattr(&u.path, attr.clone(), false, false)?;
                    } else {
                        vol.remove_node_xattr(&u.path, key)?;
                    }
                    vol.set_catalog_version(&u.path, &ver)?;
                    changed.insert(u.path.clone());
                    continue;
                }
                if let Some((from, root)) = &u.rename_from {
                    if *root {
                        // 防止把当前池视图已删除或被别带替代的旧子项随目录搬过去。
                        let expected: std::collections::BTreeSet<_> = uploads
                            .iter()
                            .filter(|v| v.task == u.task)
                            .filter_map(|v| v.rename_from.as_ref().map(|(p, _)| p.clone()))
                            .collect();
                        let actual: std::collections::BTreeSet<_> = catalog_of(vol.index())
                            .0
                            .into_iter()
                            .filter(|r| {
                                !r.deleted
                                    && (r.path == *from || r.path.starts_with(&format!("{from}/")))
                            })
                            .map(|r| r.path)
                            .collect();
                        if actual != expected {
                            return Err(TapeError::Ltfs("改名源目录与当前卷不一致".into()));
                        }
                        prepare_parent_directories(
                            &mut vol,
                            from,
                            &ver,
                            files,
                            &mut changed,
                            true,
                        )?;
                        prepare_parent_directories(
                            &mut vol,
                            &u.path,
                            &ver,
                            files,
                            &mut changed,
                            true,
                        )?;
                        vol.discard_catalog_path(&u.path)?;
                        vol.rename_path(from, &u.path)?;
                    }
                    vol.remove_file(&tombstone_path(&u.path))?;
                    vol.set_catalog_version(&u.path, &ver)?;
                    changed.insert(u.path.clone());
                    continue;
                }
                // 同一盘带上一个路径只留一条记录：删除去掉本带上的文件，写入去掉本带上的墓碑。
                // 别的带上的旧副本不动，由版本比较让它们失效（见 `TOMBSTONE_DIR`）。
                changed.insert(u.path.clone());
                let current = files
                    .lookup(&u.path)
                    .map_err(|e| TapeError::Ltfs(e.to_string()))?;
                let existed = current.as_ref().is_some_and(|st| !st.deleted);
                if !u.delete || existed {
                    prepare_parent_directories(
                        &mut vol,
                        &u.path,
                        &ver,
                        files,
                        &mut changed,
                        if u.delete { existed } else { !existed },
                    )?;
                }
                if u.delete {
                    vol.discard_catalog_path(&u.path)?;
                    let tomb = tombstone_path(&u.path);
                    vol.append_file_with_xattrs(
                        &tomb,
                        &mut std::io::empty(),
                        &[
                            (XATTR_VERSION, &ver),
                            (XATTR_DELETED_PATH, &u.path),
                            (
                                "tapers.deletedKind",
                                if u.directory { "directory" } else { "file" },
                            ),
                        ],
                    )?;
                } else if let Some(target) = &u.symlink_target {
                    vol.discard_catalog_path(&u.path)?;
                    vol.remove_file(&tombstone_path(&u.path))?;
                    vol.add_symlink_with_metadata(&u.path, target, u.metadata.as_ref())?;
                    vol.set_catalog_version(&u.path, &ver)?;
                } else if u.directory {
                    vol.remove_file(&tombstone_path(&u.path))?;
                    if u.metadata.is_none() {
                        vol.discard_catalog_path(&u.path)?;
                    }
                    let metadata = u.metadata.clone().unwrap_or_else(|| {
                        crate::ltfs::volume::FileMetadata::replacement(Vec::new())
                    });
                    vol.put_catalog_directory(&u.path, &ver, &metadata)?;
                } else {
                    vol.discard_catalog_path(&u.path)?;
                    vol.remove_file(&tombstone_path(&u.path))?;
                    let mut f = std::io::BufReader::new(std::fs::File::open(&u.spool)?);
                    if let Some(metadata) = &u.metadata {
                        vol.append_relocated_file(&u.path, &mut f, &ver, metadata)?;
                    } else {
                        vol.append_file_with_xattrs(&u.path, &mut f, &[(XATTR_VERSION, &ver)])?;
                    }
                }
            }
            vol.sync_batch()?;
            let (all, bytes_used) = catalog_of(vol.index());
            let written: Vec<FileRec> = all
                .iter()
                .filter(|r| changed.contains(&r.path))
                .cloned()
                .collect();
            let session_epoch = dev.session_epoch();
            let barcode = files.tape().map(|t| t.barcode).unwrap_or_default();
            let capacity = management::refresh_capacity(dev, &vol, a.round, &barcode, tx)?;
            let mut index_entries = all.len() as u64 + 1;
            vol.index().walk_directories(|_, _| index_entries += 1);
            sampled_budget =
                super::scheduling::write_budget(&capacity, index_entries).map(|(_, free)| free);
            let event = ExecEvent::Committed {
                round: a.round,
                barcode,
                volume_uuid: vol.label().volume_uuid.to_string(),
                generation: vol.index().generation,
                files_total: all.iter().filter(|r| !is_directory(&r.metadata)).count() as u64,
                bytes_used,
                // 一次 MAM 读，不动磁带：可回收空间要靠它才算得准
                bytes_written: capacity["maximum"]
                    .as_u64()
                    .zip(capacity["remaining"].as_u64())
                    .map(|(m, r)| m - r)
                    .unwrap_or(0),
                files: written,
                full: false,
            };
            if dev.session_epoch() == session_epoch {
                a.write_session = vol.into_session();
            }
            Ok(event)
        })();
        a.seq = seq;
        batches += 1;
        match result {
            Ok(ev) => {
                if let ExecEvent::Committed {
                    generation,
                    files: written,
                    files_total,
                    ..
                } = &ev
                {
                    info!(
                        "执行线程: 已提交 {} 个文件，索引 gen={}",
                        uploads.len(),
                        generation
                    );
                    let hashes = written
                        .iter()
                        .map(|r| (r.path.clone(), r.clone()))
                        .collect();
                    files.batch_done_counted(
                        a.round,
                        &batch,
                        &uploads,
                        Some(*files_total),
                        Ok((*generation, hashes)),
                    );
                    files.calibrate_capacity(sampled_budget);
                }
                let _ = tx.send(ev);
            }
            Err(e) => {
                // 提交没有得到确认：这些文件结果未定。本轮到此为止，由下一次接管的恢复协议判定。
                files.batch_done(a.round, &batch, &uploads, Err(e.to_string()));
                return Err(e.to_string());
            }
        }
        if batches >= max_batches {
            break;
        }
    }
    Ok(())
}

fn read_file<W: Write>(dev: &dyn TapeTransport, path: &str, out: &mut W) -> Result<u64> {
    let vol = LtfsVolume::mount(dev)?;
    vol.read_file_to_writer(path.trim_start_matches('/'), out)
}

/// 读一个文件，无论它在哪盘带上。目录给出条码；不在驱动器里就装载。
/// 有第二个驱动器就用它（读带留在里面，空闲后卸回）；只有一个驱动器就临时换带，读完换回。
/// 读请求可借用其他池的空闲写驱动；借用前关闭准入、再次确认排空并生成检查点。
fn prepare_read(
    a: &mut Active,
    _opts: &ExecOptions,
    files: &Arc<FileService>,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
    path: &str,
) -> std::result::Result<(), ReadError> {
    let Some(record) = files
        .stat(path)
        .map_err(|e| ReadError::Failed(e.to_string()))?
    else {
        return Ok(());
    };
    let policy = super::management::policy_view(&status.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(_) = policy
        .pools
        .iter()
        .find(|p| p.tapes.contains(&record.barcode))
    else {
        return Ok(());
    };
    let eligible = |i: usize| {
        a.density_support
            .get(&i)
            .is_some_and(|caps| super::scheduling::compatible(caps, &record.barcode, false))
            && super::management::drive_allowed(&policy.management, &a.devices[i].serial, 'r')
    };
    let inv = inventory(&a.devices).map_err(|e| ReadError::device(e, "读取调度库存失败"))?;
    if inv.drives.iter().any(|d| {
        eligible(d.dev)
            && available_drive(a, d.dev)
            && (d.loaded.is_none()
                || d.loaded.as_ref().is_some_and(|(b, _)| b == &record.barcode)
                || a.drive == Some(d.dev) && files.write_side_idle(a.round))
    }) {
        return Ok(());
    }
    let victim = a
        .writers
        .iter()
        .find(|w| w.drive.is_some_and(&eligible) && w.files.write_side_idle(a.round))
        .map(|w| w.files.clone());
    if let Some(victim) = victim {
        victim.pause_admission();
        if victim.write_side_idle(a.round) {
            activate_writer(a, &victim);
            let result = management::quiesce(a, &victim, tx);
            activate_writer(a, files);
            result.map_err(|e| {
                ReadError::Lost(format!("借用读驱动前检查点失败，必须接管恢复: {e}"))
            })?;
        } else {
            victim.resume_admission(a.round);
        }
    }
    Ok(())
}

fn read_any<W: Write>(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
    path: &str,
    out: &mut W,
) -> std::result::Result<u64, ReadError> {
    let result = read_any_inner(a, opts, files, status, tx, path, out);
    if let Err(ReadError::Lost(reason)) = &result {
        a.serving = false;
        files.close(reason);
        let _ = tx.send(ExecEvent::Lost {
            round: a.round,
            reason: reason.clone(),
        });
        // HTTP 的读取先写私有 spool，尚未向客户端发送内容，可以安全换节点重读。
        return Err(ReadError::Busy(reason.clone()));
    }
    result
}

fn read_any_inner<W: Write>(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
    path: &str,
    out: &mut W,
) -> std::result::Result<u64, ReadError> {
    use ReadError::{Busy, Failed};
    let st = files
        .stat(path)
        .map_err(|e| Failed(e.to_string()))?
        .ok_or_else(|| Failed(format!("文件不存在: {}", path)))?;
    let barcode = st.barcode;
    let policy = super::management::policy_view(&status.lock().unwrap_or_else(|e| e.into_inner()));
    if !super::management::tape_allowed(&policy.management, &barcode) {
        return Err(Failed("磁带已离线或在黑名单中".into()));
    }
    policy
        .pools
        .iter()
        .find(|p| p.tapes.contains(&barcode))
        .ok_or_else(|| Failed("磁带尚未分配".into()))?;
    let serials: Vec<String> = a.devices.iter().map(|d| d.serial.clone()).collect();
    let blocked: Vec<_> = a
        .writers
        .iter()
        .filter_map(|w| w.drive)
        .chain(a.reclaim.as_ref().map(|r| r.drive))
        .collect();
    let caps = a.density_support.clone();
    let eligible = |i: usize| {
        !blocked.contains(&i)
            && caps
                .get(&i)
                .is_some_and(|caps| super::scheduling::compatible(caps, &barcode, false))
            && super::management::drive_allowed(&policy.management, &serials[i], 'r')
    };
    if a.drive.is_some_and(|i| !eligible(i)) && files.tape().is_some_and(|t| t.barcode == barcode) {
        return Err(Busy("当前驱动器没有读取资格".into()));
    }
    if a.read
        .as_ref()
        .is_some_and(|(i, b, ..)| b == &barcode && !eligible(*i))
    {
        return Err(Busy("读驱动器没有调度资格".into()));
    }
    // 1. 就在写入带上
    if files.tape().is_some_and(|t| t.barcode == barcode)
        && let Some(i) = a.drive
    {
        let dev = a.devices[i].dev.as_ref();
        let session = a.write_session.take();
        let result = (|| -> Result<u64> {
            let mut vol = match session {
                Some(session) => session.resume(dev, a.key)?,
                None => LtfsVolume::mount(dev)?,
            };
            vol.set_reservation_guard(Some(a.key));
            let count = vol.read_file_to_writer(path.trim_start_matches('/'), out)?;
            a.write_session = vol.into_session();
            Ok(count)
        })();
        return result.map_err(|e| ReadError::device(e, "读取文件失败"));
    }
    // 2. 就在读带上
    if let Some((i, b, last, view)) = &mut a.read
        && *b == barcode
    {
        let dev = a.devices[*i].dev.as_ref();
        // 只读卷未换带、未写入且仍持有预留时，复用首次装载验证的索引。
        // 失权不能继续使用旧视图；任何读取失败也会清除缓存。
        let result = reservation::verify_holder(dev, a.key).and_then(|_| match view {
            Some(view) => view.read_file_to_writer(dev, path.trim_start_matches('/'), out),
            None => read_file(dev, path, out),
        });
        if result.is_err() {
            *view = None;
        }
        *last = Instant::now();
        return result.map_err(|e| ReadError::device(e, "读取文件失败"));
    }
    // 3. 要装载。先找驱动器
    let inv = inventory(&a.devices).map_err(|e| ReadError::device(e, "读取库存失败"))?;
    if inv.cleaning.contains(&barcode) {
        return Err(Failed("清洗带不能执行 LTFS 数据操作".into()));
    }
    let write_dev = a.drive;
    // 接管后进程内读带状态为空，介质却可能仍在第二驱动器里。
    let already_loaded = inv
        .drives
        .iter()
        .find(|d| {
            eligible(d.dev)
                && Some(d.dev) != write_dev
                && d.loaded.as_ref().is_some_and(|(b, _)| b == &barcode)
        })
        .map(|d| d.dev);
    let from = inv.slots.get(&barcode).copied();
    if already_loaded.is_none() && from.is_none() {
        if inv
            .drives
            .iter()
            .any(|d| d.loaded.as_ref().is_some_and(|(b, _)| b == &barcode))
        {
            return Err(Busy("目标磁带所在驱动器当前不可借用".into()));
        }
        return Err(Failed(format!("{} 不在库里的存储槽位或驱动器中", barcode)));
    }
    let mut target = already_loaded;
    // 3a. 之前的读带占着一个驱动器：卸回去
    if let Some((i, b, ..)) = a.read.take()
        && let Some(d) = inv.drives.iter().find(|d| d.dev == i)
    {
        unload_drive(&a.devices, &inv, d)
            .map_err(|e| ReadError::device(e, &format!("卸下读带 {} 失败", b)))?;
        if eligible(i) {
            target.get_or_insert(i);
        }
    }
    let inv = inventory(&a.devices).map_err(|e| ReadError::device(e, "读取库存失败"))?;
    if target.is_none() {
        target = inv
            .drives
            .iter()
            .find(|d| eligible(d.dev) && d.loaded.is_none() && Some(d.dev) != write_dev)
            .map(|d| d.dev);
    }
    let mut swapped_write = false;
    if target.is_none() {
        // 3b. 没有第二个驱动器：把写入带暂时卸下（先落带），读完再换回
        let Some(w) = write_dev else {
            return Err(Failed("没有可用的驱动器".to_string()));
        };
        if !eligible(w) {
            return Err(Busy("没有具备读取资格的驱动器".into()));
        }
        // 写入侧还在忙（队列、在途上传、提交中、待换带）就不换：让读请求稍后重试，
        // 而不是让写入等读。执行线程若在这里原地等，队列就没人落带了。
        if !files.write_side_idle(a.round) {
            return Err(Busy(format!(
                "唯一的驱动器正在写入 {}，读 {} 上的文件要等写入侧空闲",
                files.tape().map(|t| t.barcode).unwrap_or_default(),
                barcode
            )));
        }
        if let Err(e) = checkpoint_write_tape(a, files, tx) {
            let reason = format!("写入带检查点失败: {}", e);
            a.serving = false;
            files.close(&reason);
            let _ = tx.send(ExecEvent::Lost {
                round: a.round,
                reason: reason.clone(),
            });
            // 还没有向 HTTP 客户端发布任何读数据。资格丢失可在新执行者安全重读，
            // 介质或其他检查点错误仍报告失败，不能用重试掩盖。
            return Err(if ownership_lost(&e) {
                Busy(reason)
            } else {
                Failed(reason)
            });
        }
        files.close("暂时换带读取");
        if let Some(d) = inv.drives.iter().find(|d| d.dev == w) {
            unload_drive(&a.devices, &inv, d)
                .map_err(|e| ReadError::device(e, "卸下写入带失败"))?;
        }
        a.write_session = None;
        a.drive = None;
        target = Some(w);
        swapped_write = true;
    }
    let i = target.expect("已确定驱动器");
    let inv = inventory(&a.devices).map_err(|e| ReadError::device(e, "读取库存失败"))?;
    let addr = inv
        .drives
        .iter()
        .find(|d| d.dev == i)
        .map(|d| d.addr)
        .ok_or_else(|| Failed("驱动器不在库存里".to_string()))?;
    info!("执行线程: 为读取装载 {} -> {}", barcode, a.devices[i].name);
    let moved = if already_loaded == Some(i) {
        Ok(())
    } else {
        let from = from.ok_or_else(|| Failed(format!("{} 不在存储槽位中", barcode)))?;
        move_medium(&a.devices, from, addr)
    };
    let loaded = moved
        .and_then(|_| wait_ready(a.devices[i].dev.as_ref()))
        .and_then(|_| LtfsVolume::mount(a.devices[i].dev.as_ref()));
    let mut read_view = None;
    let result = match loaded {
        Ok(vol) => {
            management::refresh_capacity(a.devices[i].dev.as_ref(), &vol, a.round, &barcode, tx)
                .map_err(|e| ReadError::device(e, "刷新读取卷容量失败"))?;
            // 装载了就对账：目录若落后于磁带，以磁带为准
            let known = status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tapes
                .get(&barcode)
                .map(|t| t.generation)
                .unwrap_or(0);
            if known != vol.index().generation {
                let (list, bytes_used) = catalog_of(vol.index());
                let _ = tx.send(ExecEvent::Committed {
                    round: a.round,
                    barcode: barcode.clone(),
                    volume_uuid: vol.label().volume_uuid.to_string(),
                    generation: vol.index().generation,
                    files_total: list.iter().filter(|r| !is_directory(&r.metadata)).count() as u64,
                    bytes_used,
                    bytes_written: bytes_written_on(a.devices[i].dev.as_ref()),
                    files: list,
                    full: true,
                });
            }
            let p = path.trim_start_matches('/');
            let result = vol
                .read_file_to_writer(p, out)
                .map_err(|e| ReadError::device(e, "读取文件失败"));
            if result.is_ok() && !swapped_write {
                read_view = Some(vol.read_view());
            }
            result
        }
        Err(e) => Err(ReadError::device(e, &format!("装载 {} 读取失败", barcode))),
    };
    if matches!(&result, Err(ReadError::Lost(_))) {
        return result;
    }
    if swapped_write {
        // 读完就换回：读带卸回槽位，重新选写入带
        let inv2 = inventory(&a.devices).map_err(|e| ReadError::device(e, "读取库存失败"))?;
        if let Some(d) = inv2.drives.iter().find(|d| d.dev == i) {
            unload_drive(&a.devices, &inv2, d)
                .map_err(|e| ReadError::device(e, "读取后卸带失败"))?;
        }
        match ensure_write_tape(a, opts, files, status, tx) {
            Ok(summary) => {
                let _ = tx.send(ExecEvent::Serving {
                    round: a.round,
                    summary,
                });
            }
            Err(e) => return Err(ReadError::device(e, "读取后恢复写入带失败")),
        }
    } else {
        a.read = Some((i, barcode, Instant::now(), read_view));
    }
    result
}

// ---------- 回收（reclaim） ----------
//
// 一盘带上被重写、被替换的旧副本，以及历次收尾放弃的块，都是再也不会被读到的字节。
// 回收把带上**还活着**的文件搬到同池的其他带上，然后重新格式化源带，把这些字节要回来。
//
// 三条纪律：
//
// 1. **搬迁走的是普通上传那条路**（暂存区 → 文件服务 → 合批落带 → CatalogPart/TapeCommitted）。
//    这样目录的更新与卷提交是同一件事，不需要为回收另写一条容易走偏的目录路径；
//    客户端同时在写同一个路径时，`VolumeState` 的路径占用就是天然的互锁。
// 2. **读源带时重算 sha256 与索引里的对照**。这是在销毁这一份副本之前、对它的端到端验证。
// 3. **格式化前必须证明源带上没有任何还活着的内容**：源带索引里的每个路径，目录给出的
//    当前位置都不在源带上；而且目录里没有任何一条记录还指向源带。任何一条对不上就不格式化。
//    这是整个流程里唯一一次销毁数据，闸门只有这一道。

/// 状态里有没有一盘等着回收的带。
fn pending_reclaim(status: &SharedStatus) -> Option<String> {
    let st = status.lock().unwrap_or_else(|e| e.into_inner());
    st.tapes
        .iter()
        .find(|(_, t)| {
            matches!(
                t.state.as_str(),
                tape_state::RECLAIMING | tape_state::REFORMATTING
            )
        })
        .map(|(b, _)| b.clone())
}

fn reformatting(status: &SharedStatus, barcode: &str) -> bool {
    status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tapes
        .get(barcode)
        .is_some_and(|t| t.state == tape_state::REFORMATTING)
}

fn pool_of(status: &SharedStatus, barcode: &str) -> Option<(String, String)> {
    let st = status.lock().unwrap_or_else(|e| e.into_inner());
    st.pools
        .iter()
        .find(|p| p.tapes.iter().any(|b| b == barcode))
        .map(|p| (p.uuid.clone(), p.name.clone()))
}

/// 推进回收。返回 `Ok(true)` 表示还有活要干、应当立刻再来一轮。
/// 返回 `Err` 只用于必须结束本轮的情况（失去资格、落带结果未定）。
fn drive_reclaim(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> std::result::Result<bool, String> {
    if let Some(reclaim) = &a.reclaim
        && reclaim.completed
    {
        if !reformatting(status, &reclaim.barcode) {
            a.reclaim = None;
        }
        return Ok(false);
    }
    if a.reclaim.is_none() {
        let Some(barcode) = pending_reclaim(status) else {
            a.reclaim_given_up = None;
            return Ok(false);
        };
        // 刚放弃过这盘带：等状态机把 TapeState 应用上来，别马上又拿它开工
        if let Some((b, n)) = &mut a.reclaim_given_up {
            if *b == barcode && *n < RECLAIM_GIVE_UP_GRACE {
                *n += 1;
                return Ok(false);
            }
            a.reclaim_given_up = None;
        }
        if pool_of(status, &barcode)
            .is_none_or(|(pool, _)| files.target_pool().as_deref() != Some(&pool))
        {
            return Ok(false);
        }
        match start_reclaim(a, opts, files, status, tx, &barcode) {
            Ok(()) => a.reclaim_failures = 0,
            Err(e) if ownership_lost(&e) || reformatting(status, &barcode) => {
                return Err(e.to_string());
            }
            Err(e) => {
                // 干不了。驱动器不够是确定的；装不上、没有空驱动器再试几个周期。
                // 之后都放弃并把带退回可写：留在 reclaiming 上既没有出口，又还会被继续写
                a.reclaim_failures += 1;
                let definite = a
                    .devices
                    .iter()
                    .filter(|d| d.kind == DeviceKind::Drive)
                    .count()
                    < 2;
                if definite || a.reclaim_failures >= RECLAIM_START_ATTEMPTS {
                    a.reclaim_failures = 0;
                    give_up_reclaim(a, tx, &barcode, &e.to_string(), tape_state::APPENDABLE);
                } else {
                    warn!(
                        "执行线程: 暂时无法回收 {}: {}（第 {} 次）",
                        barcode, e, a.reclaim_failures
                    );
                }
                return Ok(false);
            }
        }
    }
    reclaim_step(a, opts, files, status, tx)
}

/// 放弃对一盘带的回收：上报原因和它该回到的状态，并记住一段时间内不再拿它开工。
fn give_up_reclaim(
    a: &mut Active,
    tx: &Sender<ExecEvent>,
    barcode: &str,
    reason: &str,
    state: &str,
) {
    error!(
        "执行线程: 放弃回收 {}（状态改为 {}）：{}",
        barcode, state, reason
    );
    let _ = tx.send(ExecEvent::ReclaimAbandoned {
        round: a.round,
        barcode: barcode.to_string(),
        reason: reason.to_string(),
        state: state.to_string(),
    });
    a.reclaim_given_up = Some((barcode.to_string(), 0));
}

/// 准备工作现场：必要时先换掉写入带，再把源带装进另一台驱动器，读出它的工作单。
fn start_reclaim(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
    barcode: &str,
) -> Result<()> {
    if a.devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Drive)
        .count()
        < 2
    {
        return Err(TapeError::NotReady(
            "回收需要两台驱动器：一台放写入带，一台放源带".into(),
        ));
    }
    // 源带正好是当前写入带：先把队列落带，换一盘写入带，再来搬它
    if files.tape().is_some_and(|t| t.barcode == barcode) {
        let summary = switch_tape(a, opts, files, status, tx, tape_state::RECLAIMING)
            .map_err(TapeError::Ltfs)?;
        let _ = tx.send(ExecEvent::Serving {
            round: a.round,
            summary,
        });
    }
    let drive = load_aside(a, barcode, opts, status)?;
    let mut todo = Vec::new();
    if !reformatting(status, barcode) {
        let vol = LtfsVolume::mount(a.devices[drive].dev.as_ref())?;
        management::refresh_capacity(a.devices[drive].dev.as_ref(), &vol, a.round, barcode, tx)?;
        vol.index().walk_files(|p, _| todo.push(format!("/{}", p)));
        vol.index().walk_directories(|p, _| {
            if p != ".tapers" && !p.starts_with(".tapers/") {
                todo.push(format!("/{}", p));
            }
        });
        todo.sort();
        todo.reverse();
    }
    info!(
        "执行线程: 恢复回收 {}（待搬迁 {} 个路径）",
        barcode,
        todo.len()
    );
    a.reclaim = Some(Reclaim {
        barcode: barcode.to_string(),
        completed: false,
        drive,
        todo,
        retry: Vec::new(),
        passes: 0,
        waits: 0,
        copied: 0,
        bytes: 0,
        superseded: 0,
    });
    Ok(())
}

/// 把一盘带装进一台**不是写入带**的驱动器。必要时把读带卸回槽位腾地方。
fn load_aside(
    a: &mut Active,
    barcode: &str,
    _opts: &ExecOptions,
    status: &SharedStatus,
) -> Result<usize> {
    let policy = super::management::policy_view(&status.lock().unwrap_or_else(|e| e.into_inner()));
    if !super::management::tape_allowed(&policy.management, barcode) {
        return Err(TapeError::NotReady("回收源带离线或在黑名单中".into()));
    }
    policy
        .pools
        .iter()
        .find(|p| p.tapes.iter().any(|b| b == barcode))
        .ok_or_else(|| TapeError::NotReady("回收源带未分配".into()))?;
    let serials: Vec<String> = a.devices.iter().map(|d| d.serial.clone()).collect();
    let blocked: Vec<_> = a.writers.iter().filter_map(|w| w.drive).collect();
    let caps = a.density_support.clone();
    let eligible = |i: usize| {
        !blocked.contains(&i)
            && caps
                .get(&i)
                .is_some_and(|c| super::scheduling::compatible(c, barcode, false))
            && super::management::drive_allowed(&policy.management, &serials[i], 'g')
    };
    {
        let inv = inventory(&a.devices)?;
        if inv.cleaning.contains(barcode) {
            return Err(TapeError::NotReady("清洗带不能执行 LTFS 数据操作".into()));
        }
        if let Some(d) = inv
            .drives
            .iter()
            .find(|d| eligible(d.dev) && d.loaded.as_ref().is_some_and(|(b, _)| b == barcode))
        {
            return if Some(d.dev) == a.drive {
                Err(TapeError::NotReady(format!("{} 还在写入驱动器里", barcode)))
            } else {
                // 回收接管该驱动器，不能保留读取阶段的索引视图或空闲卸带计时。
                if a.read.as_ref().is_some_and(|(i, ..)| *i == d.dev) {
                    a.read = None;
                }
                Ok(d.dev)
            };
        }
        let free = inv
            .drives
            .iter()
            .any(|d| eligible(d.dev) && d.loaded.is_none() && Some(d.dev) != a.drive);
        if !free
            && let Some((i, b, ..)) = a.read.take()
            && let Some(d) = inv.drives.iter().find(|d| d.dev == i)
        {
            unload_drive(&a.devices, &inv, d)?;
            info!("执行线程: 为回收腾出驱动器，读带 {} 已卸回槽位", b);
        }
    }
    // 卸带改变了库存，重新读一遍再决定去哪台驱动器
    let inv = inventory(&a.devices)?;
    let from = *inv
        .slots
        .get(barcode)
        .ok_or_else(|| TapeError::NotReady(format!("{} 不在库里的存储槽位中", barcode)))?;
    let d = inv
        .drives
        .iter()
        .find(|d| eligible(d.dev) && d.loaded.is_none() && Some(d.dev) != a.drive)
        .ok_or_else(|| TapeError::NotReady("没有空闲的驱动器".into()))?;
    let (i, addr) = (d.dev, d.addr);
    info!("执行线程: 为回收装载 {} -> {}", barcode, a.devices[i].name);
    move_medium(&a.devices, from, addr)?;
    wait_ready(a.devices[i].dev.as_ref())?;
    Ok(i)
}

/// 搬一批、落一批；搬完之后核对并格式化源带。
fn reclaim_step(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> std::result::Result<bool, String> {
    let chunk = match copy_chunk(a, files) {
        Ok(c) => c,
        Err(e) if ownership_lost(&e) => return Err(e.to_string()),
        // NotReady 是"这次做不成"（路径一直被客户端占着），不是带有问题
        Err(e) => {
            let attention = !matches!(e, TapeError::NotReady(_));
            abort_reclaim(a, tx, &e.to_string(), attention);
            return Ok(false);
        }
    };
    // 落带失败意味着提交结果未定，本轮到此为止（与普通上传一样）
    process_uploads(a, files, tx, true)?;
    match chunk {
        Chunk::More => return Ok(true),
        // 只剩被客户端占着的路径了：按正常节奏回来，不要贴着它空转
        Chunk::Yield => return Ok(false),
        Chunk::Done => {}
    }
    match finish_reclaim(a, opts, files, status, tx) {
        // 干完了，或者还在等目录把搬迁记录应用上来。两种情况都按正常节奏回来
        Ok(_) => Ok(false),
        Err(e)
            if ownership_lost(&e)
                || a.reclaim
                    .as_ref()
                    .is_some_and(|r| reformatting(status, &r.barcode)) =>
        {
            Err(e.to_string())
        }
        Err(e) => {
            let attention = !matches!(e, TapeError::NotReady(_));
            abort_reclaim(a, tx, &e.to_string(), attention);
            Ok(false)
        }
    }
}

enum Chunk {
    /// 攒够一个批次了，落带之后马上接着搬
    More,
    /// 这一遍能搬的都搬了，只剩正被客户端重写的路径，下个周期再看
    Yield,
    /// 工作单空了
    Done,
}

/// 搬一个批次的量就返回，让主循环有机会处理读请求和客户端上传。
fn copy_chunk(a: &mut Active, files: &FileService) -> Result<Chunk> {
    let policy = files.policy();
    let round = a.round;
    let (di, source) = {
        let r = a.reclaim.as_ref().expect("回收进行中");
        (r.drive, r.barcode.clone())
    };
    let r = a.reclaim.as_ref().expect("回收进行中");
    if r.todo.is_empty() && r.retry.is_empty() {
        return Ok(Chunk::Done);
    }
    let vol = LtfsVolume::mount(a.devices[di].dev.as_ref())?;
    loop {
        // 攒够一个批次就回去落带：暂存区同时只放得下一批
        if files
            .queued(round)
            .is_some_and(|(n, b)| b >= policy.max_bytes || n >= policy.max_files)
        {
            return Ok(Chunk::More);
        }
        let Some(path) = a.reclaim.as_mut().expect("回收进行中").todo.pop() else {
            break;
        };
        let outcome = copy_one(&vol, &source, &path, files)?;
        let r = a.reclaim.as_mut().expect("回收进行中");
        match outcome {
            Copied::Moved(n) => {
                r.copied += 1;
                r.bytes += n;
            }
            Copied::Superseded => r.superseded += 1,
            Copied::Retry => r.retry.push(path),
            Copied::Halt(why) => {
                // 池里暂时没有能收下它的带。源带毫发无损，等运维加带之后接着搬；
                // 这不是源带的毛病，所以既不标 check，也不消耗"让路"的次数。
                warn!("执行线程: 回收 {} 暂停：{}", r.barcode, why);
                r.todo.push(path);
                return Ok(Chunk::Yield);
            }
        }
    }
    let r = a.reclaim.as_mut().expect("回收进行中");
    if r.retry.is_empty() {
        return Ok(Chunk::Done);
    }
    r.passes += 1;
    if r.passes > RECLAIM_MAX_PASSES {
        return Err(TapeError::NotReady(format!(
            "{} 上有 {} 个路径一直被客户端占用（例如 {}），放弃这次回收",
            r.barcode,
            r.retry.len(),
            r.retry[0]
        )));
    }
    r.todo = std::mem::take(&mut r.retry);
    Ok(Chunk::Yield)
}

enum Copied {
    Moved(u64),
    /// 这个路径的当前版本已经不在源带上了，不用搬
    Superseded,
    /// 这一遍先让开，下一遍再看
    Retry,
    /// 现在搬不了，但不是这盘带的错（池里没有可写的带）：整个搬迁暂停
    Halt(String),
}

/// 搬一个文件。读源带的同时重算 sha256 与索引里的对照——销毁源带之前，这是对这一份副本的
/// 端到端验证；对不上宁可整次回收作废，也不能把读坏的内容写到新带上再把源带格式化掉。
fn copy_one(vol: &LtfsVolume, source: &str, path: &str, files: &FileService) -> Result<Copied> {
    let p = path.trim_start_matches('/');
    if let Some(dir) = vol.index().find_directory(p) {
        if files
            .lookup(path)
            .map_err(|e| TapeError::Ltfs(e.to_string()))?
            .is_some_and(|st| st.barcode != source || st.deleted)
        {
            return Ok(Copied::Superseded);
        }
        return match files.relocate_directory(path, dir.into()) {
            Ok(_) => Ok(Copied::Moved(0)),
            Err(super::files::ServiceError::Exists(_)) => Ok(Copied::Superseded),
            Err(
                super::files::ServiceError::PathBusy(_)
                | super::files::ServiceError::SwitchingTape(_),
            ) => Ok(Copied::Retry),
            Err(
                e @ (super::files::ServiceError::NoTape(_)
                | super::files::ServiceError::NotServing(_)),
            ) => Ok(Copied::Halt(e.to_string())),
            Err(e) => Err(TapeError::Ltfs(format!("回收目录 {} 失败: {}", path, e))),
        };
    }
    let Some(node) = vol.index().find_file(p) else {
        return Ok(Copied::Superseded);
    };
    if is_tombstone_path(p) {
        // 墓碑目录下没有被删路径的文件不是我们写的，没有要保住的东西
        let Some(target) = node.xattr(XATTR_DELETED_PATH) else {
            return Ok(Copied::Superseded);
        };
        return copy_tombstone(
            source,
            target,
            node.xattr("tapers.deletedKind") == Some("directory"),
            files,
        );
    }
    let len = node.length;
    let want = node
        .xattr(crate::ltfs::index::XATTR_SHA256)
        .unwrap_or("")
        .to_string();
    // 目录说这个路径的当前记录在别的带上（被重写或被删除）：源带上这一份是旧副本，不用搬。
    // 查不到的（目录还没经 Raft 应用到本地）照搬不误：多一份总比留在要被格式化的带上强。
    if files
        .lookup(path)
        .map_err(|e| TapeError::Ltfs(e.to_string()))?
        .is_some_and(|st| st.barcode != source || st.deleted)
    {
        return Ok(Copied::Superseded);
    }
    if let Some(target) = &node.symlink {
        return match files.relocate_symlink(path, target, node.into()) {
            Ok(_) => Ok(Copied::Moved(0)),
            Err(super::files::ServiceError::Exists(_)) => Ok(Copied::Superseded),
            Err(
                super::files::ServiceError::PathBusy(_)
                | super::files::ServiceError::SwitchingTape(_),
            ) => Ok(Copied::Retry),
            Err(
                e @ (super::files::ServiceError::NoTape(_)
                | super::files::ServiceError::NotServing(_)),
            ) => Ok(Copied::Halt(e.to_string())),
            Err(e) => Err(TapeError::Ltfs(format!(
                "回收符号链接 {} 失败: {}",
                path, e
            ))),
        };
    }
    let h = match files.begin(path, len) {
        Ok(h) => h,
        // 客户端正在重写同一个路径：它写的是更新的版本，让它先走
        Err(super::files::ServiceError::PathBusy(_))
        | Err(super::files::ServiceError::SwitchingTape(_)) => {
            return Ok(Copied::Retry);
        }
        // 池里已经没有可写的带了：加带是运维动作，等它，别把源带标成有问题
        Err(
            e @ (super::files::ServiceError::NoTape(_) | super::files::ServiceError::NotServing(_)),
        ) => {
            return Ok(Copied::Halt(e.to_string()));
        }
        Err(e) => return Err(TapeError::Ltfs(format!("回收 {} 准入失败: {}", path, e))),
    };
    let read = (|| -> Result<String> {
        let mut w = HashingWriter {
            inner: std::io::BufWriter::new(std::fs::File::create(&h.spool)?),
            hash: Sha256::new(),
        };
        vol.read_file_to_writer(p, &mut w)?;
        w.inner.flush()?;
        Ok(w.hash
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect())
    })();
    match read {
        Ok(got) if want.is_empty() || got == want => {
            files
                .ingest(&h, len)
                .map_err(|e| TapeError::Ltfs(e.to_string()))?;
            files
                .finish_with_metadata(h, len, Some(node.into()))
                .map_err(|e| TapeError::Ltfs(e.to_string()))?;
            Ok(Copied::Moved(len))
        }
        Ok(got) => {
            files.abort(h);
            Err(TapeError::Ltfs(format!(
                "{} 上的 {} 读出来是 {}，索引里记的是 {}",
                source, path, got, want
            )))
        }
        Err(e) => {
            files.abort(h);
            Err(e)
        }
    }
}

/// 搬一块墓碑：在当前写入带上以新版本重新落一次。墓碑在带上是活的——源带一格式化，
/// 别的带上的旧副本就会在下次对账时复活——所以和文件一样要有着落才能格式化。
fn copy_tombstone(
    source: &str,
    target: &str,
    directory: bool,
    files: &FileService,
) -> Result<Copied> {
    // 这个路径已由别的带上的记录（新上传的文件，或另一块墓碑）决定：源带上这块作废了
    if files
        .lookup(target)
        .map_err(|e| TapeError::Ltfs(e.to_string()))?
        .is_some_and(|st| st.barcode != source)
    {
        return Ok(Copied::Superseded);
    }
    match files.relocate_tombstone_kind(target, directory) {
        Ok(_) => Ok(Copied::Moved(0)),
        Err(super::files::ServiceError::Exists(_)) => Ok(Copied::Superseded),
        // 客户端正在重新上传这个路径：它的版本更新，让它先走
        Err(super::files::ServiceError::PathBusy(_))
        | Err(super::files::ServiceError::SwitchingTape(_)) => Ok(Copied::Retry),
        Err(
            e @ (super::files::ServiceError::NoTape(_) | super::files::ServiceError::NotServing(_)),
        ) => Ok(Copied::Halt(e.to_string())),
        Err(e) => Err(TapeError::Ltfs(format!(
            "回收 {} 的墓碑失败: {}",
            target, e
        ))),
    }
}

struct HashingWriter<W: std::io::Write> {
    inner: W,
    hash: Sha256,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// 全部搬完了。格式化之前先证明源带上没有任何还活着的内容，然后才重新格式化并写回池标记。
/// 返回 `false` 表示还要等目录把搬迁记录应用上来。
fn finish_reclaim(
    a: &mut Active,
    opts: &ExecOptions,
    files: &FileService,
    status: &SharedStatus,
    tx: &Sender<ExecEvent>,
) -> Result<bool> {
    let (di, source) = {
        let r = a.reclaim.as_ref().expect("回收进行中");
        (r.drive, r.barcode.clone())
    };
    // 闸门一：目录里不能还有任何一条记录指向源带。目录经 Raft 应用有延迟，等它跟上来
    let (n, _) = files
        .live_on(&source)
        .ok_or_else(|| TapeError::NotReady(format!("无法核验 {} 的目录引用", source)))?;
    if n > 0 {
        let r = a.reclaim.as_mut().expect("回收进行中");
        r.waits += 1;
        if r.waits > RECLAIM_MAX_WAITS {
            return Err(TapeError::Ltfs(format!(
                "等了很久，目录里仍有 {} 条记录指向 {}",
                n, source
            )));
        }
        return Ok(false);
    }
    // 闸门二：源带索引里的每个路径，目录给出的当前位置都不在源带上。
    // 闸门一只看目录有什么，这一条还看带上有什么——带上有、目录压根不知道的文件也拦得住。
    let dev = a.devices[di].dev.as_ref();
    if !reformatting(status, &source) {
        let mut orphans = Vec::new();
        {
            let vol = LtfsVolume::mount(dev)?;
            // 墓碑按它记的被删路径核对：那个路径的当前记录（新文件或搬过去的墓碑）必须在别的带上
            let mut paths = Vec::new();
            vol.index().walk_files(|p, f| {
                if !is_tombstone_path(p) {
                    paths.push(format!("/{}", p));
                } else if let Some(target) = f.xattr(XATTR_DELETED_PATH) {
                    paths.push(target.to_string());
                }
            });
            vol.index().walk_directories(|p, _| {
                if p != ".tapers" && !p.starts_with(".tapers/") {
                    paths.push(format!("/{}", p));
                }
            });
            for path in paths {
                match files.lookup(&path) {
                    Ok(Some(st)) if st.barcode != source => {}
                    _ => orphans.push(path),
                }
            }
        }
        if let Some(first) = orphans.first() {
            return Err(TapeError::Ltfs(format!(
                "{} 上还有 {} 个路径没有着落（例如 {}）",
                source,
                orphans.len(),
                first
            )));
        }

        // 在销毁源带之前持久化核验结果；只观察已应用的阶段，不凭发出事件就 FORMAT。
        let _ = tx.send(ExecEvent::TapeState {
            round: a.round,
            barcode: source.clone(),
            state: tape_state::REFORMATTING.into(),
        });
        return Ok(false);
    }

    let (pool_uuid, pool_name) = pool_of(status, &source)
        .ok_or_else(|| TapeError::NotReady(format!("{} 已不在任何池里", source)))?;
    let (copied, bytes, superseded) = {
        let r = a.reclaim.as_ref().expect("回收进行中");
        (r.copied, r.bytes, r.superseded)
    };
    info!(
        "执行线程: {} 上的内容已全部有着落（搬走 {} 个 / {} MiB，跳过旧副本 {} 个），重新格式化",
        source,
        copied,
        bytes >> 20,
        superseded
    );
    let mk = MkltfsOptions {
        volume_id: source.chars().take(6).collect(),
        block_size: opts.block_size,
        ..Default::default()
    };
    mkltfs(dev, &mk)?;
    let volume_uuid = {
        let mut vol = LtfsVolume::mount(dev)?;
        vol.set_reservation_guard(Some(a.key));
        vol.set_root_xattr(XATTR_POOL_UUID, &pool_uuid)?;
        vol.set_root_xattr(XATTR_POOL_NAME, &pool_name)?;
        vol.commit()?;
        management::refresh_capacity(dev, &vol, a.round, &source, tx)?;
        vol.label().volume_uuid.to_string()
    };
    a.reclaim.as_mut().expect("回收进行中").completed = true;
    let _ = tx.send(ExecEvent::Reclaimed {
        round: a.round,
        barcode: source.clone(),
        volume_uuid,
        files: copied,
        bytes,
    });
    // 空出驱动器：这盘带现在是池里一盘干净的可写带，下次需要时再装
    unload_reclaim_drive(a, di, &source);
    Ok(true)
}

fn unload_reclaim_drive(a: &Active, di: usize, barcode: &str) {
    match inventory(&a.devices) {
        Ok(inv) => {
            if let Some(d) = inv.drives.iter().find(|d| d.dev == di)
                && let Err(e) = unload_drive(&a.devices, &inv, d)
            {
                warn!("执行线程: 卸下 {} 失败: {}", barcode, e);
            }
        }
        Err(e) => warn!("执行线程: 回收后读库存失败: {}", e),
    }
}

/// 放弃这次回收。`needs_attention` 为真时把带标成待核验：数据对不上、读不出来这类问题
/// 必须有人来看；否则退回可写。两种情况都不能让它继续留在回收队列里被反复重试。
fn abort_reclaim(a: &mut Active, tx: &Sender<ExecEvent>, reason: &str, needs_attention: bool) {
    let Some(r) = a.reclaim.take() else { return };
    let state = if needs_attention {
        tape_state::CHECK
    } else {
        tape_state::APPENDABLE
    };
    give_up_reclaim(a, tx, &r.barcode, reason, state);
    unload_reclaim_drive(a, r.drive, &r.barcode);
}

/// 读带空闲太久：卸回槽位，把驱动器腾出来。
fn unload_idle_read_tape(a: &mut Active, opts: &ExecOptions) {
    let Some((i, b, last, _)) = &a.read else {
        return;
    };
    if last.elapsed() < opts.read_idle {
        return;
    }
    let (i, b) = (*i, b.clone());
    if let Ok(inv) = inventory(&a.devices)
        && let Some(d) = inv.drives.iter().find(|d| d.dev == i)
    {
        match unload_drive(&a.devices, &inv, d) {
            Ok(()) => info!("执行线程: 读带 {} 空闲，已卸回槽位", b),
            Err(e) => warn!("执行线程: 卸下读带 {} 失败: {}", b, e),
        }
    }
    a.read = None;
}

/// 服务期间的周期工作。返回 `Err(原因)` 表示已失去执行资格。
fn periodic(
    a: &mut Active,
    opts: &ExecOptions,
    strict_fencing: bool,
    files: &FileService,
    tx: &Sender<ExecEvent>,
) -> std::result::Result<(), String> {
    unload_idle_read_tape(a, opts);
    if let (true, Some(i)) = (opts.demo_write, a.drive) {
        a.write_session = None;
        let ver = next_version(a);
        let dev = a.devices[i].dev.as_ref();
        let name = format!("/ltfsd-demo/round{:06}-{:04}.txt", a.round, a.seq);
        let body = format!("node={} round={} seq={}\n", opts.node_id, a.round, a.seq);
        let wrote = (|| -> Result<()> {
            let mut vol = LtfsVolume::mount(dev)?;
            vol.set_reservation_guard(Some(a.key));
            vol.append_file_with_xattrs(
                &name,
                &mut Cursor::new(body.into_bytes()),
                &[(XATTR_VERSION, &ver)],
            )?;
            vol.commit()?;
            if let Some(tape) = files.tape() {
                management::refresh_capacity(dev, &vol, a.round, &tape.barcode, tx)?;
            }
            Ok(())
        })();
        match wrote {
            Ok(()) => info!("执行线程: 已提交 {}", name),
            Err(e) if ownership_lost(&e) => return Err(e.to_string()),
            Err(e) => warn!("执行线程: 写入 {} 失败: {}", name, e),
        }
    }
    // 无论写入结果如何，都以设备回读的持有者为准
    for d in &a.devices {
        match reservation::verify_holder(d.dev.as_ref(), a.key) {
            Ok(()) => {}
            // 新协议要求持续确认整组设备。旧句柄失效时，即使发现线程能从
            // 另一条路径打开同一设备，也不能继续发布这轮失效的卷会话。
            Err(e) if strict_fencing || ownership_lost(&e) => {
                return Err(format!("{} 持有者自检无法确认: {}", d.name, e));
            }
            Err(TapeError::ScsiCommand {
                sense_key: 0x05, ..
            }) if d.kind == DeviceKind::Changer => {}
            Err(e) => warn!("执行线程: {} 持有者自检出错: {}", d.name, e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod read_error_tests {
    use super::*;

    #[test]
    fn ownership_errors_are_distinct_from_medium_errors() {
        for (key, asc, ascq, lost) in [(6, 0x2a, 3, true), (6, 0x29, 0, true), (3, 0x11, 0, false)]
        {
            let err = ReadError::device(
                TapeError::ScsiCommand {
                    status: 2,
                    sense_key: key,
                    asc,
                    ascq,
                    sense: None,
                },
                "读取测试",
            );
            assert_eq!(matches!(err, ReadError::Lost(_)), lost);
            assert!(err.to_string().contains("status=0x02"));
            assert!(err.to_string().contains("sense_key="));
        }
        assert!(matches!(
            ReadError::device(
                TapeError::ReservationConflict {
                    device: "drive0".into()
                },
                "读取测试"
            ),
            ReadError::Lost(_)
        ));
    }
}

#[cfg(test)]
#[path = "executor_scheduling_tests.rs"]
mod scheduling_tests;

#[cfg(test)]
mod sg_provider_tests {
    use super::*;

    #[test]
    #[ignore = "真实 FC 设备只读发现；须设置 TAPE_RS_FC_LIBRARY/DRIVE/PORT，不注册预留或操作介质"]
    fn hardware_changer_uses_configured_fc_port_without_fallback() {
        let serial = std::env::var("TAPE_RS_FC_LIBRARY").expect("TAPE_RS_FC_LIBRARY");
        let drive = std::env::var("TAPE_RS_FC_DRIVE").expect("TAPE_RS_FC_DRIVE");
        let port = std::env::var("TAPE_RS_FC_PORT").expect("TAPE_RS_FC_PORT");
        let provider = SgProvider {
            changer_serial: Some(serial.clone()),
            changer_target_port: Some(port.clone()),
            drive_serials: vec![drive.clone()],
        };
        let devices = provider.open_all().unwrap();
        let changer = devices
            .iter()
            .find(|d| d.kind == DeviceKind::Changer)
            .unwrap();
        assert_eq!(changer.serial, serial);
        assert_eq!(
            crate::scsi::inquiry::fc_target_port(std::path::Path::new(changer.dev.identity()))
                .unwrap(),
            Some(crate::scsi::inquiry::normalize_fc_target_port(&port).unwrap())
        );
        assert_eq!(
            devices
                .iter()
                .filter(|d| d.kind == DeviceKind::Drive)
                .count(),
            1
        );
        drop(devices);
        for wrong in [None, Some("0xffffffffffffffff".into())] {
            let provider = SgProvider {
                changer_serial: Some(serial.clone()),
                changer_target_port: wrong,
                drive_serials: vec![drive.clone()],
            };
            assert!(
                provider.open_all().is_err(),
                "禁止缺少端口或错误端口时退回其它 sg 路径"
            );
        }
    }
}

#[cfg(test)]
#[path = "executor_reclaim_physical_tests.rs"]
mod reclaim_physical_tests;
